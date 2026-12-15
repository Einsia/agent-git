use super::antigravity;
use super::{
    Adapter, Capability, Event, EventKind, Installed, RecordClass, Session, SessionRef,
    ToolDetails, native_snapshot,
};
use crate::Result;
use anyhow::{Context, bail, ensure};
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

pub(crate) fn home() -> Result<PathBuf> {
    Ok(crate::infra::config::user_home()
        .context("the user home is not set")?
        .join(".gemini/antigravity-cli"))
}

pub(crate) fn transcript_path(id: &str) -> Option<PathBuf> {
    antigravity::transcript_path_in(&home().ok()?, id)
}

fn checked_file(path: &Path) -> bool {
    home().is_ok_and(|root| antigravity::checked_file_in(&root, path))
}

pub(crate) fn path_id(path: &Path) -> Option<&str> {
    antigravity::path_id_in(&home().ok()?, path)
}

#[cfg(any(feature = "cli", feature = "rc"))]
pub(crate) fn hook_transcript(id: &str, reported: &Path, stop: bool) -> Option<PathBuf> {
    antigravity::hook_transcript_in(&home().ok()?, id, reported, stop)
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

pub(crate) fn recorded_workspace(id: &str) -> Option<String> {
    antigravity::recorded_workspace_in(&home().ok()?, id)
}

pub(crate) fn native_step(record: &Value) -> bool {
    antigravity::native_step(record)
}

pub(crate) fn user_request(content: &str) -> Option<&str> {
    antigravity::user_request(content)
}

pub(crate) fn lookup_file_without_database(
    id: &str,
    limits: native_snapshot::Limits,
) -> native_snapshot::Result<native_snapshot::Source> {
    native_snapshot::validate_id(id, limits)?;
    if !antigravity::canonical_id(id) {
        return Err(native_snapshot::Unavailable::NotFound);
    }
    if let Some(path) = transcript_path(id).filter(|path| checked_file(path)) {
        return native_snapshot::source_at("antigravity-cli", id, path);
    }
    Err(native_snapshot::Unavailable::NotFound)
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
        if system.is_some() || !antigravity::canonical_id(id) {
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
        antigravity::list_sessions_in(&home()?, self.id(), false)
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
        if !antigravity::canonical_id(id) {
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
            antigravity::parse_steps(text, self.id())
                .map_err(|_| native_snapshot::Unavailable::Incomplete)?;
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
            return antigravity::parse_steps(text, self.id());
        }
        let mut events = Vec::new();
        let mut identity = None;
        let mut last = None;
        for (line, raw) in text.lines().enumerate() {
            let turn: TextTurn = serde_json::from_str(raw)
                .map_err(|_| anyhow::anyhow!("invalid Antigravity CLI text turn"))?;
            ensure!(
                turn.format == FORMAT
                    && antigravity::canonical_id(&turn.conversation_id)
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
        antigravity::tool_details(session)
    }

    fn parse_for_replay(&self, text: &str) -> Result<Session> {
        Ok(antigravity::parse_for_replay(
            self.parse(text)?,
            "Antigravity CLI",
        ))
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
        bail!(
            "a transcript cannot render an agy trajectory; use `agit resume --as agy` for a context handoff"
        )
    }

    fn mint_id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }

    fn install(&self, _content: &str, _id: &str, _cwd: &Path) -> Result<Installed> {
        bail!("agy creates its own trajectories; use `agit resume --as agy` for a context handoff")
    }
}
