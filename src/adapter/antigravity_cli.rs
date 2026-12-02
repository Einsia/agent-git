use super::{
    Adapter, Capability, Event, EventKind, Installed, RecordClass, Session, SessionRef, ToolDetail,
    ToolDetails, native_snapshot,
};
use crate::Result;
use anyhow::{Context, bail, ensure};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub struct AntigravityCli;

const FORMAT: &str = "antigravity-cli-text-turn-v1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TextTurn {
    format: String,
    conversation_id: String,
    turn: u64,
    prompt: String,
    reply: String,
}

fn canonical_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok_and(|parsed| parsed.to_string() == id)
}

pub(crate) fn home() -> Result<PathBuf> {
    Ok(crate::infra::config::user_home()
        .context("the user home is not set")?
        .join(".gemini/antigravity-cli"))
}

pub(crate) fn transcript_path(id: &str) -> Option<PathBuf> {
    canonical_id(id).then_some(())?;
    Some(
        home()
            .ok()?
            .join("brain")
            .join(id)
            .join(".system_generated/logs/transcript.jsonl"),
    )
}

fn checked_file(path: &Path) -> bool {
    path.is_file()
        && home().is_ok_and(|root| {
            root.canonicalize()
                .ok()
                .zip(path.strip_prefix(&root).ok())
                .is_some_and(|(root, relative)| {
                    path.canonicalize().ok().as_ref() == Some(&root.join(relative))
                })
        })
}

pub(crate) fn path_id(path: &Path) -> Option<&str> {
    let id = path.ancestors().nth(3)?.file_name()?.to_str()?;
    let expected = transcript_path(id)?;
    (path == expected
        || (checked_file(&expected) && expected.canonicalize().ok().as_deref() == Some(path)))
    .then_some(id)
}

#[cfg(any(feature = "cli", feature = "rc"))]
pub(crate) fn hook_transcript(id: &str, reported: &Path, stop: bool) -> Option<PathBuf> {
    let filtered = transcript_path(id)?;
    if reported != filtered && reported != filtered.with_file_name("transcript_full.jsonl") {
        return None;
    }
    if stop && !(checked_file(reported) && checked_file(&filtered)) {
        return None;
    }
    Some(filtered)
}

#[cfg(feature = "cli")]
pub(crate) fn fresh_handoff(id: &str) -> Result<bool> {
    let path = transcript_path(id).context("invalid agy conversation id")?;
    if !path.try_exists()? {
        return Ok(true);
    }
    ensure!(checked_file(&path), "invalid agy transcript location");
    let bytes =
        crate::domain::storage::read_bytes_capped(&path, native_snapshot::Limits::default().bytes)?;
    let mut lines = std::str::from_utf8(&bytes)?.lines();
    let Some(line) = lines.next() else {
        return Ok(true);
    };
    if lines.next().is_some() {
        return Ok(false);
    }
    let step: Value = serde_json::from_str(line)?;
    Ok(
        step["step_index"] == 0
            && step["source"] == "USER_EXPLICIT"
            && step["type"] == "USER_INPUT",
    )
}

fn index() -> Result<Option<Connection>> {
    let path = home()?.join("conversation_summaries.db");
    if !path.try_exists()? {
        return Ok(None);
    }
    ensure!(
        checked_file(&path),
        "invalid Antigravity CLI summary index path"
    );
    Ok(Some(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?))
}

fn workspace(uris: &str) -> Option<PathBuf> {
    let uris: Vec<String> = serde_json::from_str(uris).ok()?;
    let [uri] = uris.as_slice() else { return None };
    url::Url::parse(uri).ok()?.to_file_path().ok()
}

pub(crate) fn recorded_workspace(id: &str) -> Option<String> {
    let db = index().ok()??;
    let uris: String = db.query_row("SELECT workspace_uris FROM conversation_summaries WHERE conversation_id=? AND parent_conversation_id=''", [id], |row| row.get(0)).ok()?;
    workspace(&uris)?.to_str().map(str::to_owned)
}

pub(crate) fn native_step(record: &Value) -> bool {
    record["step_index"].is_u64()
        && record["source"].is_string()
        && record["type"].is_string()
        && record["status"].is_string()
}

pub(crate) fn user_request(content: &str) -> Option<&str> {
    content
        .strip_prefix("<USER_REQUEST>\n")?
        .split_once("\n</USER_REQUEST>")
        .map(|(text, _)| text)
}

fn parse_steps(text: &str) -> Result<Session> {
    let mut events = Vec::new();
    let mut awaiting_reply = false;
    for (line, raw) in text.lines().enumerate() {
        let step: Value = serde_json::from_str(raw)?;
        ensure!(native_step(&step), "invalid Antigravity CLI step");
        if step["status"] != "DONE" {
            continue;
        }
        let stamp = step["created_at"].as_str().map(str::to_owned);
        let content = step["content"].as_str();
        let message = match (step["source"].as_str(), step["type"].as_str()) {
            (Some("USER_EXPLICIT"), Some("USER_INPUT")) => {
                content.and_then(user_request).map(|text| {
                    let kind = if awaiting_reply {
                        EventKind::UserInterjection
                    } else {
                        EventKind::UserPrompt
                    };
                    awaiting_reply = true;
                    (kind, text)
                })
            }
            (Some("MODEL"), Some("PLANNER_RESPONSE")) => {
                content.map(|text| (EventKind::AssistantReply, text))
            }
            (Some("MODEL"), Some("GENERIC")) => content.map(|text| (EventKind::ToolResult, text)),
            _ => None,
        };
        if let Some((kind, text)) = message {
            events.push(Event::text(kind, text, stamp.clone()).at_line(line));
        }
        if step["type"] == "PLANNER_RESPONSE" && step["source"] == "MODEL" {
            if let Some(calls) = step["tool_calls"]
                .as_array()
                .filter(|calls| !calls.is_empty())
            {
                for call in calls {
                    let name = call["name"]
                        .as_str()
                        .context("missing Antigravity CLI tool name")?;
                    let mut event =
                        Event::text(EventKind::ToolUse, call["args"].to_string(), stamp.clone())
                            .at_line(line);
                    event.tool = Some(name.to_owned());
                    events.push(event);
                }
            } else if content.is_some_and(|body| !body.is_empty()) {
                awaiting_reply = false;
                events.push(Event::text(EventKind::TurnEnd, "", stamp).at_line(line));
            }
        }
    }
    Ok(Session {
        id: String::new(),
        runtime: "antigravity-cli".into(),
        cwd: None,
        events,
    })
}

impl Adapter for AntigravityCli {
    fn id(&self) -> &'static str {
        "antigravity-cli"
    }

    fn cli(&self) -> &'static str {
        "agy"
    }

    fn capability(&self) -> Capability {
        Capability::LocalResume
    }

    fn format(&self) -> &'static str {
        self.id()
    }

    fn start_command(&self, _cwd: &Path) -> Option<String> {
        self.available().then(|| self.cli().to_owned())
    }

    fn resume_command(
        &self,
        id: &str,
        _cwd: &Path,
        prompt: Option<&str>,
        system: Option<&str>,
    ) -> Option<String> {
        if system.is_some() || !canonical_id(id) {
            return None;
        }
        let root = home().ok()?.join("conversations");
        if !["db", "pb"]
            .iter()
            .any(|ext| checked_file(&root.join(format!("{id}.{ext}"))))
        {
            return None;
        }
        let mut command = format!("agy --conversation {id}");
        if let Some(prompt) = prompt {
            command.push_str(&format!(" -i {}", super::shell_arg(prompt)));
        }
        Some(command)
    }

    fn requires_turn_end(&self) -> bool {
        true
    }

    fn sessions_for(&self, repo: &Path) -> Result<Vec<SessionRef>> {
        let repo = repo.canonicalize()?;
        Ok(self
            .all_sessions()?
            .into_iter()
            .filter(|session| {
                session
                    .cwd
                    .as_ref()
                    .and_then(|cwd| Path::new(cwd).canonicalize().ok())
                    .as_ref()
                    == Some(&repo)
            })
            .collect())
    }

    fn all_sessions(&self) -> Result<Vec<SessionRef>> {
        let Some(db) = index()? else {
            return Ok(Vec::new());
        };
        let mut statement = db.prepare("SELECT conversation_id, workspace_uris, title FROM conversation_summaries WHERE parent_conversation_id='' ORDER BY last_modified_time DESC")?;
        let mut rows = statement.query([])?;
        let mut sessions = Vec::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let Some(path) = transcript_path(&id).filter(|path| checked_file(path)) else {
                continue;
            };
            let cwd = workspace(row.get_ref(1)?.as_str()?)
                .and_then(|path| path.into_os_string().into_string().ok());
            let title = row
                .get_ref(2)?
                .as_str()?
                .chars()
                .take(200)
                .collect::<String>();
            sessions.push(SessionRef {
                id,
                mtime: path.metadata()?.modified()?,
                path,
                cwd,
                runtime: self.id(),
                gist: None,
                title: (!title.is_empty()).then_some(title),
            });
        }
        Ok(sessions)
    }

    fn resolve(&self, id: &str, _cwd: Option<&Path>) -> Option<PathBuf> {
        self.lookup_native_readonly(id, native_snapshot::Limits::default())
            .ok()
            .map(|source| source.path)
    }

    fn lookup_native_readonly(
        &self,
        id: &str,
        limits: native_snapshot::Limits,
    ) -> native_snapshot::Result<native_snapshot::Source> {
        native_snapshot::validate_id(id, limits)?;
        if !canonical_id(id) {
            return Err(native_snapshot::Unavailable::NotFound);
        }
        if let Some(path) = transcript_path(id).filter(|path| checked_file(path)) {
            return native_snapshot::source_at(self.id(), id, path);
        }
        let home =
            crate::infra::config::agit_home().map_err(|_| native_snapshot::Unavailable::Read)?;
        let path = home
            .join("captures")
            .join(self.id())
            .join(format!("{id}.jsonl"));
        native_snapshot::source_at(self.id(), id, path)
    }

    fn snapshot_native_readonly(
        &self,
        source: &native_snapshot::Source,
        limits: native_snapshot::Limits,
    ) -> native_snapshot::Result<native_snapshot::Snapshot> {
        if *source != self.lookup_native_readonly(&source.session_id, limits)? {
            return Err(native_snapshot::Unavailable::Read);
        }
        let snapshot = native_snapshot::read_file(source, limits)?;
        let text = std::str::from_utf8(&snapshot.bytes)
            .map_err(|_| native_snapshot::Unavailable::Incomplete)?;
        if path_id(&source.path) == Some(source.session_id.as_str()) {
            if !text.ends_with('\n') || text.is_empty() {
                return Err(native_snapshot::Unavailable::Incomplete);
            }
            parse_steps(text).map_err(|_| native_snapshot::Unavailable::Incomplete)?;
            return Ok(snapshot);
        }
        let first = text
            .lines()
            .next()
            .and_then(|line| serde_json::from_str::<TextTurn>(line).ok());
        if !first.is_some_and(|turn| turn.turn == 1) {
            return Err(native_snapshot::Unavailable::Incomplete);
        }
        let session = self
            .parse(text)
            .map_err(|_| native_snapshot::Unavailable::Incomplete)?;
        if session.id != source.session_id {
            return Err(native_snapshot::Unavailable::Read);
        }
        Ok(snapshot)
    }

    fn read_native_bytes_at(&self, id: &str, path: &Path) -> Result<Vec<u8>> {
        let limits = native_snapshot::Limits::default();
        let source = self.lookup_native_readonly(id, limits)?;
        ensure!(source.path == path, "selected capture path does not match");
        Ok(self.snapshot_native_readonly(&source, limits)?.bytes)
    }

    fn record_class(&self, record: &serde_json::Value) -> RecordClass {
        if record["format"] == FORMAT || native_step(record) {
            RecordClass::Content
        } else {
            RecordClass::Unknown
        }
    }

    fn parse(&self, text: &str) -> Result<Session> {
        if text
            .lines()
            .next()
            .and_then(|row| serde_json::from_str(row).ok())
            .as_ref()
            .is_some_and(native_step)
        {
            return parse_steps(text);
        }
        let mut events = Vec::new();
        let mut identity = None;
        let mut last = None;
        for (line, raw) in text.lines().enumerate() {
            let turn: TextTurn = serde_json::from_str(raw)
                .map_err(|_| anyhow::anyhow!("invalid Antigravity CLI text turn"))?;
            ensure!(
                turn.format == FORMAT
                    && canonical_id(&turn.conversation_id)
                    && turn.turn > 0
                    && !turn.prompt.trim().is_empty()
                    && !turn.reply.trim().is_empty(),
                "incomplete Antigravity CLI text turn"
            );
            ensure!(
                identity.get_or_insert_with(|| turn.conversation_id.clone())
                    == &turn.conversation_id
                    && last.is_none_or(|ordinal: u64| ordinal.checked_add(1) == Some(turn.turn)),
                "Antigravity CLI text turns do not form one ordered conversation"
            );
            last = Some(turn.turn);
            events.push(Event::text(EventKind::UserPrompt, turn.prompt, None).at_line(line));
            events.push(Event::text(EventKind::AssistantReply, turn.reply, None).at_line(line));
            events.push(Event::text(EventKind::TurnEnd, "", None).at_line(line));
        }
        Ok(Session {
            id: identity.context("empty Antigravity CLI capture")?,
            runtime: self.id().into(),
            cwd: None,
            events,
        })
    }

    fn tool_details(&self, _raw: &str, session: &Session, _include_output: bool) -> ToolDetails {
        let mut details = ToolDetails::default();
        for (index, event) in session.events.iter().enumerate() {
            if event.kind == EventKind::ToolUse
                && let Some(input) = event
                    .text
                    .as_deref()
                    .and_then(|args| serde_json::from_str::<Value>(args).ok())
                && !input.is_null()
            {
                details.insert(
                    index,
                    ToolDetail {
                        input: Some(input),
                        ..Default::default()
                    },
                );
            }
        }
        details
    }

    fn parse_for_replay(&self, text: &str) -> Result<Session> {
        let mut session = self.parse(text)?;
        for event in &mut session.events {
            if event.kind == EventKind::ToolResult
                && let Some(body) = event.text.take()
            {
                event.kind = EventKind::AssistantReply;
                event.text = Some(format!(
                    "[Antigravity CLI tool output without a call ID]\n{body}"
                ));
            }
        }
        Ok(session)
    }

    fn parse_observed_at(&self, path: &Path, text: &str) -> Result<Session> {
        let mut session = self.parse(text)?;
        if let Some(id) = path_id(path) {
            session.id = id.to_owned();
            session.cwd = recorded_workspace(id);
        }
        Ok(session)
    }

    fn render(&self, _session: &Session, _id: &str, _cwd: &Path) -> Result<String> {
        bail!("Antigravity CLI text captures are import-only")
    }

    fn mint_id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }

    fn install(&self, _content: &str, _id: &str, _cwd: &Path) -> Result<Installed> {
        bail!("Antigravity CLI text captures are import-only")
    }
}
