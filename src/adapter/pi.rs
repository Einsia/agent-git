//! Pi (pi-coding-agent) and OMP (oh-my-pi) transcripts.
//!
//! Pi writes one append-only JSONL per session under its agent directory
//! (`PI_CODING_AGENT_DIR`, or `~/.pi/agent` otherwise), in
//! `sessions/--<cwd-slug>--/<timestamp>_<sessionId>.jsonl`. The header is a `session` record of
//! version 3, and every later record is a tree node with its own `id` and `parentId`; the leaf is
//! the last record in file order and is never written down. Compaction, branches and labels are
//! records of their own types, so the conversation itself is only the `message` records on the
//! path from the root to the leaf.
//!
//! Pi rewrites a file only to migrate one it wrote before version 3 or to repair an empty one, so
//! a file that is only appended to is read as it stands. A file Pi rewrote is read whole again,
//! which the capture already does for any file whose bytes moved.

use super::native_message::{self as message, Call, Output};
use super::{
    Adapter, Capability, Event, EventKind, Installed, Next, OpenCall, Session, SessionRef,
    ToolDetails,
};
use crate::Result;
use anyhow::{Context, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The session format this build reads. Pi migrates anything older on load, so a file at another
/// version was not written by a Pi this build knows.
const VERSION: u64 = 3;

/// What Pi names a tool when a call's name did not survive the conversion.
const UNKNOWN_TOOL: &str = "unknown";

fn configured_home() -> Option<PathBuf> {
    std::env::var_os("PI_CODING_AGENT_DIR")
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
}

/// Writes and setup target Pi unless the user explicitly selects another agent directory.
pub fn home() -> Result<PathBuf> {
    configured_home()
        .or_else(|| crate::infra::config::user_home().map(|root| root.join(".pi/agent")))
        .context("the user home is not set")
}

pub(super) fn omp_sessions_dir() -> Option<PathBuf> {
    if configured_home().is_some() {
        return None;
    }
    Some(crate::infra::config::user_home()?.join(".omp/agent/sessions"))
}

/// Where a Pi this build knows keeps its session files.
pub fn sessions_dir() -> Result<PathBuf> {
    Ok(home()?.join("sessions"))
}

/// The folder `PI_CODING_AGENT_SESSION_DIR` moves Pi's sessions to, when it names one. Pi keeps
/// them there flat, one file per session. The `sessionDir` setting can move them too; agit does
/// not read Pi's settings, so a session kept only there is not found by listing.
fn moved_sessions_dir() -> Option<PathBuf> {
    std::env::var_os("PI_CODING_AGENT_SESSION_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
}

#[derive(Clone, Copy)]
enum Layout {
    Pi,
    // OMP and explicit agent directories can use either project naming convention.
    Project,
    Flat,
}

struct Root {
    dir: PathBuf,
    layout: Layout,
}

fn roots() -> Result<Vec<Root>> {
    let mut roots = vec![Root {
        dir: sessions_dir()?,
        layout: if configured_home().is_some() {
            Layout::Project
        } else {
            Layout::Pi
        },
    }];
    if let Some(dir) = omp_sessions_dir() {
        roots.push(Root {
            dir,
            layout: Layout::Project,
        });
    }
    if let Some(dir) = moved_sessions_dir() {
        roots.push(Root {
            dir,
            layout: Layout::Flat,
        });
    }
    Ok(roots)
}

pub(super) fn named_id(path: &Path) -> Option<&str> {
    let (stamp, id) = path
        .file_name()?
        .to_str()?
        .strip_suffix(".jsonl")?
        .split_once('_')?;
    (!stamp.is_empty() && valid_id(id)).then_some(id)
}

impl Root {
    fn depth(&self) -> usize {
        match self.layout {
            Layout::Flat => 1,
            Layout::Pi | Layout::Project => 2,
        }
    }

    fn contains(&self, real: &Path) -> bool {
        let Ok(root) = self.dir.canonicalize() else {
            return false;
        };
        let Ok(relative) = real.strip_prefix(root) else {
            return false;
        };
        relative.components().count() == self.depth()
            && (!matches!(self.layout, Layout::Pi)
                || relative
                    .parent()
                    .and_then(Path::to_str)
                    .is_some_and(|folder| {
                        folder.len() > 4 && folder.starts_with("--") && folder.ends_with("--")
                    }))
    }
}

/// Hook paths must resolve to session files inside the configured roots, not through a link out.
pub fn is_session_file(path: &Path) -> bool {
    roots().is_ok_and(|roots| is_session_file_in(&roots, path))
}

fn is_session_file_in(roots: &[Root], path: &Path) -> bool {
    let Ok(real) = path.canonicalize() else {
        return false;
    };
    named_id(&real).is_some()
        && real.is_file()
        && roots.iter().any(|root| root.contains(&real))
        && header_of(&real).is_some()
}

/// Project history must fail closed: an omitted session would count as new when readable again.
pub fn every_session_in_full() -> Result<Vec<SessionRef>> {
    list_in(&roots()?, true, None)
}

/// Restrict discovery to direct project files. OMP stores artifacts and child logs deeper down.
fn list_in(roots: &[Root], strict: bool, id: Option<&str>) -> Result<Vec<SessionRef>> {
    let mut found = vec![];
    let mut seen = BTreeSet::new();
    for root in roots {
        if strict
            && !root
                .dir
                .try_exists()
                .with_context(|| format!("cannot look for Pi sessions in {}", root.dir.display()))?
        {
            continue;
        }
        for entry in walkdir::WalkDir::new(&root.dir)
            .min_depth(root.depth())
            .max_depth(root.depth())
        {
            let entry = match entry {
                Err(_) if !strict => continue,
                other => other.with_context(|| {
                    format!("cannot read Pi sessions in {}", root.dir.display())
                })?,
            };
            let path = entry.path();
            let Some(named) = named_id(path) else {
                continue;
            };
            if id.is_some_and(|wanted| wanted != named) {
                continue;
            }
            let session = if entry.file_type().is_file()
                && let Ok(real) = path.canonicalize()
                && roots.iter().any(|configured| configured.contains(&real))
            {
                // A flat override can also be a project folder. Distinct files may share an id.
                if !seen.insert(real) {
                    continue;
                }
                session_of(path)?
            } else {
                None
            };
            match session {
                Some(session) if id.is_none_or(|wanted| session.id == wanted) => {
                    found.push(session)
                }
                None if strict => anyhow::bail!("cannot read the Pi session {}", path.display()),
                _ => {}
            }
        }
    }
    Ok(found)
}

/// Import must distinguish an ambiguous full id from a miss before trying a prefix.
pub(crate) fn exact_matches(id: &str) -> Result<Vec<SessionRef>> {
    if !valid_id(id) {
        return Ok(vec![]);
    }
    list_in(&roots()?, false, Some(id))
}

/// OMP can prefix the header with title metadata. Never search conversation content for an identity.
fn header_of(path: &Path) -> Option<Value> {
    use std::io::{BufRead as _, Read as _};
    let file = std::fs::File::open(path).ok()?;
    let prefix = std::io::BufReader::new(file).take(64 * 1024);
    for line in prefix.lines().take(4) {
        let value: Value = serde_json::from_str(&line.ok()?).ok()?;
        match value["type"].as_str()? {
            "title" => continue,
            "session" if value["version"] == VERSION => return Some(value),
            _ => return None,
        }
    }
    None
}

/// The session directory Pi uses for `cwd`: `sessions/--<slug>--`, where every `/`, `\` and `:`
/// of the path, and its leading slash, becomes `-`.
pub fn project_dir(cwd: &Path) -> Result<PathBuf> {
    Ok(sessions_dir()?.join(format!("--{}--", slug(cwd))))
}

fn slug(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .trim_start_matches(['/', '\\'])
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' => '-',
            other => other,
        })
        .collect()
}

/// Whether `id` is a session id Pi accepts: non-empty, only letters, digits, `-`, `_` and `.`,
/// and starting and ending with a letter or digit. Pi refuses anything else, so a session installed
/// under another id would never open.
pub fn valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    match (chars.next(), chars.next_back()) {
        (Some(first), Some(last)) => {
            alphanumeric(first) && alphanumeric(last) && chars.all(id_char)
        }
        (Some(only), None) => alphanumeric(only),
        (None, _) => false,
    }
}

fn alphanumeric(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
}

fn id_char(ch: char) -> bool {
    alphanumeric(ch) || matches!(ch, '-' | '_' | '.')
}

/// A fresh session id in the form Pi mints its own: a hyphenated uuid v7. A file name stays
/// unambiguous, since its timestamp part holds no `_`.
fn fresh_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

pub struct Pi;

impl Adapter for Pi {
    fn id(&self) -> &'static str {
        "pi"
    }

    fn cli(&self) -> &'static str {
        "pi"
    }

    fn capability(&self) -> Capability {
        Capability::Resumable
    }

    fn format(&self) -> &'static str {
        "pi"
    }

    fn requires_turn_end(&self) -> bool {
        true
    }

    fn start_command(&self, cwd: &Path) -> Option<String> {
        Some(launch(None, cwd, None, None))
    }

    fn resume_command(
        &self,
        id: &str,
        cwd: &Path,
        prompt: Option<&str>,
        system: Option<&str>,
    ) -> Option<String> {
        Some(launch(Some(id), cwd, prompt, system))
    }

    fn native_files_root(&self) -> Result<PathBuf> {
        sessions_dir()
    }

    /// The sessions whose header names `repo`. Pi keeps a project's sessions in a folder named
    /// after it, or flat in a moved folder, and decides by the header either way.
    fn sessions_for(&self, repo: &Path) -> Result<Vec<SessionRef>> {
        let same = |cwd: &str| {
            Path::new(cwd) == repo
                || Path::new(cwd)
                    .canonicalize()
                    .is_ok_and(|cwd| repo.canonicalize().is_ok_and(|repo| cwd == repo))
        };
        Ok(self
            .all_sessions()?
            .into_iter()
            .filter(|session| session.cwd.as_deref().is_some_and(same))
            .collect())
    }

    fn all_sessions(&self) -> Result<Vec<SessionRef>> {
        list_in(&roots()?, false, None)
    }

    fn resolve(&self, id: &str, cwd: Option<&Path>) -> Option<PathBuf> {
        let mut matches = exact_matches(id).ok()?;
        if matches.len() > 1
            && let Some(cwd) = cwd
        {
            matches.retain(|session| session.cwd.as_deref().map(Path::new) == Some(cwd));
        }
        (matches.len() == 1).then(|| matches.remove(0).path)
    }

    fn parse(&self, raw: &str) -> Result<Session> {
        Ok(parse(raw)?.session)
    }

    /// A file Pi wrote opens with its session header, so a file without one is not a Pi session
    /// and is not read as one. Only a published copy, which never comes from Pi's folders, has
    /// no header.
    fn parse_at(&self, path: &Path) -> Result<Session> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let session = self.parse(&text)?;
        ensure!(
            !session.id.is_empty(),
            "Pi transcript has no session header"
        );
        Ok(session)
    }

    fn record_identity(&self, value: &Value) -> Option<(String, Option<String>)> {
        (value["type"] == "session").then(|| {
            Some((
                value["id"].as_str()?.into(),
                value["cwd"].as_str().map(str::to_owned),
            ))
        })?
    }

    fn record_class(&self, record: &Value) -> super::RecordClass {
        use super::RecordClass::{Content, Metadata, Unknown};
        match record["type"].as_str() {
            // Bookkeeping that carries no text, path, file body or copy of a prompt.
            Some(
                "thinking_level_change"
                | "model_change"
                | "usage"
                | "label"
                | "session_info"
                | "leaf"
                | "context_edit",
            ) => Metadata,
            // The conversation and everything that can hold the person's words, a tool's input or
            // output, a file body, or a summary of them.
            Some(
                "session" | "message" | "compaction" | "branch_summary" | "custom"
                | "custom_message",
            ) => Content,
            _ => Unknown,
        }
    }

    fn line_details(&self, value: &Value) -> super::detail::LineDetails {
        use super::detail::{EventDetail, LineDetails, plaintext, summary};
        let mut details = LineDetails::default();
        if matches!(
            value["type"].as_str(),
            Some("compaction" | "branch_summary")
        ) {
            details.compact = Some(summary(value["summary"].as_str().unwrap_or_default()));
        }
        let body = if value["type"] == "message" {
            &value["message"]
        } else if value["type"] == "custom_message" {
            value
        } else {
            return details;
        };
        if matches!(body["role"].as_str(), Some("user" | "assistant"))
            && let Some(blocks) = body["content"].as_array()
        {
            for block in blocks {
                match block["type"].as_str() {
                    Some("toolCall") => details.tools.push(EventDetail {
                        input: Some(message::input(&block["arguments"])),
                        ..Default::default()
                    }),
                    Some("text") => {}
                    Some("thinking") => details
                        .opaque
                        .push(plaintext(block["thinking"].as_str().unwrap_or_default())),
                    _ => details.opaque.push(EventDetail::default()),
                }
            }
        }
        details
    }

    fn event_details(
        &self,
        raw: &str,
        session: &Session,
    ) -> Vec<Option<super::detail::EventDetail>> {
        let rows = rows_of(raw).ok();
        let selected = rows.as_ref().and_then(|rows| active_lines(rows).ok());
        super::detail::project(self, raw, session, |line| {
            selected.as_ref().is_some_and(|lines| lines.contains(&line))
        })
    }

    fn tool_details(&self, raw: &str, session: &Session, output: bool) -> ToolDetails {
        let mut details = parse(raw)
            .map(|parsed| message::details(session, &parsed.calls, &parsed.outputs, output))
            .unwrap_or_default();
        let lines: Vec<_> = raw.lines().collect();
        for (index, event) in session
            .events
            .iter()
            .enumerate()
            .filter(|(_, e)| e.kind == EventKind::UserPrompt)
        {
            let Some(row) = event
                .line
                .and_then(|n| lines.get(n))
                .and_then(|l| serde_json::from_str::<Value>(l).ok())
            else {
                continue;
            };
            let Some(blocks) = row["message"]["content"].as_array() else {
                continue;
            };
            if !blocks.iter().any(|b| b["type"] == "image") {
                continue;
            }
            let mut content = Vec::new();
            for block in blocks {
                if block["type"] == "text" {
                    if let Some(text) = block["text"].as_str() {
                        content.push(super::UserContent::Text(text.into()));
                    }
                } else if block["type"] == "image" {
                    let image = super::UserImage {
                        mime_type: block["mimeType"].as_str().unwrap_or("").into(),
                        data: block["data"].as_str().unwrap_or("").into(),
                    };
                    if super::trae::validate_user_image(&image).is_ok() {
                        content.push(super::UserContent::Image(image));
                    } else {
                        details.reject_invalid_image();
                    }
                }
            }
            details.insert_images(index, content);
        }
        details
    }

    fn open_tool_calls(&self, raw: &str) -> Vec<OpenCall> {
        parse(raw)
            .map(|parsed| message::open_calls(&parsed.calls, &parsed.outputs, "toolCall"))
            .unwrap_or_default()
    }

    fn mint_id(&self) -> String {
        fresh_id()
    }

    fn render(&self, session: &Session, id: &str, cwd: &Path) -> Result<String> {
        self.render_with(session, id, cwd, &ToolDetails::default())
    }

    fn render_with(
        &self,
        session: &Session,
        id: &str,
        cwd: &Path,
        details: &ToolDetails,
    ) -> Result<String> {
        ensure!(valid_id(id), "Pi refuses session id `{id}`");
        details.ensure_image_target("pi")?;
        let mut out = format!(
            "{}\n",
            json!({"type":"session","version":VERSION,"id":id,"cwd":cwd.to_string_lossy(),"timestamp":stamp(None)})
        );
        let mut parent = Value::Null;
        for (index, event) in session.events.iter().enumerate() {
            let key = message::remint(id, &index.to_string());
            let ts = event
                .timestamp
                .as_deref()
                .unwrap_or("2026-01-01T00:00:00.000Z");
            let mut value = json!({"type":"message","id":key,"parentId":parent,"timestamp":ts,"message":{"timestamp":message::millis(Some(ts))}});
            match event.kind {
                EventKind::UserPrompt
                | EventKind::UserInterjection
                | EventKind::AssistantReply
                | EventKind::CompactSummary
                | EventKind::CompactFiltered => {
                    value["message"]["role"] = json!(if event.kind == EventKind::AssistantReply {
                        "assistant"
                    } else {
                        "user"
                    });
                    value["message"]["content"] =
                        json!([{"type":"text","text":event.text.as_deref().unwrap_or("")}]);
                    if event.kind == EventKind::UserPrompt && !details.images(index).is_empty() {
                        value["message"]["content"] = json!(details.images(index).iter().map(|block| match block {
                            super::UserContent::Text(text) => json!({"type":"text","text":text}),
                            super::UserContent::Image(image) => json!({"type":"image","mimeType":image.mime_type,"data":image.data}),
                        }).collect::<Vec<_>>());
                    }
                    if event.kind == EventKind::AssistantReply {
                        value["message"]["stopReason"] = json!("stop");
                        value["message"]["usage"] = json!({"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}});
                    }
                }
                EventKind::ToolUse | EventKind::FileEdit if !details.is_receipt(index) => {
                    let detail = details.get(index).cloned().unwrap_or_default();
                    value["message"]["role"] = json!("assistant");
                    value["message"]["stopReason"] = json!("toolUse");
                    value["message"]["usage"] = json!({"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}});
                    value["message"]["content"] = json!([{
                        "type":"toolCall",
                        "id":key,
                        "name":event.tool.as_deref().unwrap_or(UNKNOWN_TOOL),
                        "arguments":detail.input.unwrap_or(json!({}))
                    }]);
                    out.push_str(&format!("{value}\n"));
                    value["id"] = json!(message::remint(id, &format!("result:{index}")));
                    value["parentId"] = json!(key);
                    value["message"] = json!({
                        "role":"toolResult",
                        "toolCallId":key,
                        "toolName":event.tool.as_deref().unwrap_or(UNKNOWN_TOOL),
                        "content":[{"type":"text","text":detail.output.as_deref().unwrap_or(crate::domain::install::OPEN_CALL_PLACEHOLDER_OUTPUT)}],
                        "isError":detail.error,
                        "timestamp":message::millis(Some(ts))
                    });
                }
                _ => continue,
            }
            parent = value["id"].clone();
            out.push_str(&format!("{value}\n"));
        }
        Ok(out)
    }

    fn localize(&self, raw: &str, id: &str, cwd: &Path) -> Result<String> {
        ensure!(valid_id(id), "Pi refuses session id `{id}`");
        let raw = crate::domain::install::repair_protocol_ids(raw)?;
        let parsed = parse(&raw)?;
        let mut rows = records(&raw)?;
        // Pi needs the session header first, without OMP's mutable title slot.
        rows.retain(|value| value["type"] != "title");
        if rows.first().is_none_or(|value| value["type"] != "session") {
            rows.insert(
                0,
                json!({"type":"session","version":VERSION,"id":id,"cwd":cwd.to_string_lossy(),"timestamp":stamp(None)}),
            );
        }
        for value in &mut rows {
            if value["type"] == "session" {
                value["id"] = json!(id);
                value["cwd"] = json!(cwd.to_string_lossy());
                value
                    .as_object_mut()
                    .context("session header")?
                    .remove("parentSession");
            }
        }
        let indexed: Vec<_> = rows.iter().cloned().enumerate().collect();
        let active = active_lines(&indexed)?;
        let mut parent = active
            .last()
            .and_then(|line| rows.get(*line))
            .map(|row| row["id"].clone())
            .unwrap_or(Value::Null);
        for call in message::open_calls(&parsed.calls, &parsed.outputs, "toolCall") {
            let key = message::remint(id, &format!("missing:{}", call.call_id));
            rows.push(json!({
                "type":"message",
                "id":key,
                "parentId":parent,
                "timestamp":stamp(None),
                "message":{
                    "role":"toolResult",
                    "toolCallId":call.call_id,
                    "toolName":call.name,
                    "content":[{"type":"text","text":crate::domain::install::OPEN_CALL_PLACEHOLDER_OUTPUT}],
                    "isError":true,
                    "timestamp":0
                }
            }));
            parent = json!(key);
        }
        Ok(rows.into_iter().map(|row| format!("{row}\n")).collect())
    }

    fn install(&self, raw: &str, id: &str, cwd: &Path) -> Result<Installed> {
        install_at(&sessions_dir()?, raw, id, cwd)
    }
}

/// Installs `raw` as session `id` of `cwd` in Pi's sessions folder `sessions`: a file of its own in
/// the folder Pi keeps `cwd`'s sessions in, named for the moment it is created as Pi names its
/// own, and opened by its path. A header agit gave a copy that brought none (a published copy)
/// holds the fixed time of [`stamp`]; that session is created now, so its header says so too, as
/// Pi shows and orders sessions by that time.
fn install_at(sessions: &Path, raw: &str, id: &str, cwd: &Path) -> Result<Installed> {
    let now = chrono::Utc::now();
    let mut content = Pi.localize(raw, id, cwd)?;
    let (header, rest) = content
        .split_once('\n')
        .context("a localized Pi session opens with its header")?;
    let mut header: Value = serde_json::from_str(header)?;
    if header["timestamp"] == stamp(None).as_str() {
        header["timestamp"] = json!(now.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
        content = format!("{header}\n{rest}");
    }
    let dir = sessions.join(format!("--{}--", slug(cwd)));
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let path = dir.join(format!(
        "{}_{id}.jsonl",
        now.format("%Y-%m-%dT%H-%M-%S-%3fZ")
    ));
    ensure!(
        !path.exists(),
        "Pi already has a session file at {}",
        path.display()
    );
    std::fs::write(&path, content.as_bytes())
        .with_context(|| format!("cannot write {}", path.display()))?;
    // By its path: an id would make Pi search every project's sessions for it.
    let session = path.to_string_lossy().into_owned();
    Ok(Installed {
        next: Next::Resume(launch(Some(&session), cwd, None, None)),
        path,
        session_id: id.to_owned(),
    })
}

/// The shell command that starts Pi in `cwd`, resuming `id` when there is one. A prompt is a
/// positional argument after `--`, which is what stops Pi reading a leading `-` as its own flag;
/// an extra system prompt is a file, since Pi reads `--append-system-prompt` as a path when the
/// text holds a newline and the text here is the runtime's own.
fn launch(id: Option<&str>, cwd: &Path, prompt: Option<&str>, system: Option<&str>) -> String {
    let mut command = format!("cd {} && pi", super::shell_arg(&cwd.to_string_lossy()));
    if let Some(session) = id {
        command.push_str(&format!(" --session {}", super::shell_id(session)));
    }
    if let Some(system) = system {
        command.push_str(&format!(
            " --append-system-prompt {}",
            super::shell_arg(system)
        ));
    }
    if let Some(prompt) = prompt {
        command.push_str(&format!(" -- {}", super::shell_arg(prompt)));
    }
    command
}

/// The session `path` holds, when it is a Pi session file whose header names a directory. A file
/// that is not one, or whose header names no directory, is left out rather than shown as belonging
/// nowhere.
fn session_of(path: &Path) -> Result<Option<SessionRef>> {
    if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") || !path.is_file() {
        return Ok(None);
    }
    let Some(header) = header_of(path) else {
        return Ok(None);
    };
    let Some(cwd) = header["cwd"]
        .as_str()
        .filter(|cwd| Path::new(cwd).is_absolute())
    else {
        return Ok(None);
    };
    let id = header["id"]
        .as_str()
        .context("Pi session header has no id")?;
    Ok(Some(SessionRef {
        id: id.to_owned(),
        path: path.to_owned(),
        runtime: "pi",
        cwd: Some(cwd.to_owned()),
        mtime: path.metadata()?.modified()?,
        gist: None,
        title: None,
    }))
}

struct Parsed {
    session: Session,
    calls: Vec<Call>,
    outputs: Vec<Output>,
}

/// The conversation in `raw`: a session file Pi wrote, or a published copy of one. Publication
/// leaves the header out, so a copy parses with no id or folder, and showing or resuming it on
/// another computer starts from that copy; requiring a header here would refuse every published
/// session. A file read from disk must still open with one ([`Adapter::parse_at`]).
fn parse(raw: &str) -> Result<Parsed> {
    let rows = rows_of(raw)?;
    let selected = active_lines(&rows)?;
    let mut parsed = Parsed {
        session: Session {
            id: String::new(),
            runtime: "pi".into(),
            cwd: None,
            events: vec![],
        },
        calls: vec![],
        outputs: vec![],
    };
    for (line, value) in &rows {
        let ts = message::timestamp(&value["timestamp"]);
        let mut events = vec![];
        let kind = value["type"].as_str().unwrap_or("");
        if kind == "session" {
            ensure!(
                parsed.session.id.is_empty() && value["version"] == VERSION,
                "unsupported or repeated Pi session header"
            );
            parsed.session.id = value["id"].as_str().context("Pi header has no id")?.into();
            parsed.session.cwd = value["cwd"].as_str().map(str::to_owned);
        } else if !selected.contains(line) {
            events.push(Event::text(EventKind::Other, "", ts.clone()));
        } else if kind == "message" || kind == "custom_message" {
            let body = if kind == "message" {
                &value["message"]
            } else {
                value
            };
            match body["role"].as_str() {
                Some("user" | "assistant") => {
                    let text = message::text(&body["content"]);
                    let user_image = body["role"] == "user"
                        && body["content"]
                            .as_array()
                            .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "image"));
                    if !text.is_empty() || user_image {
                        events.push(Event::text(
                            if body["role"] == "user" {
                                EventKind::UserPrompt
                            } else {
                                EventKind::AssistantReply
                            },
                            text,
                            ts.clone(),
                        ));
                    }
                    if let Some(blocks) = body["content"].as_array() {
                        for block in blocks {
                            match block["type"].as_str() {
                                Some("toolCall") => {
                                    let call = Call {
                                        line: *line,
                                        id: block["id"]
                                            .as_str()
                                            .context("Pi tool call has no id")?
                                            .into(),
                                        name: block["name"]
                                            .as_str()
                                            .context("Pi tool call has no name")?
                                            .into(),
                                        input: message::input(&block["arguments"]),
                                    };
                                    events.push(message::tool_event(&call, ts.clone()));
                                    parsed.calls.push(call);
                                }
                                Some("text") => {}
                                Some("image") if body["role"] == "user" => {}
                                _ => events.push(Event::text(EventKind::Other, "", ts.clone())),
                            }
                        }
                    }
                    if body["role"] == "assistant" && body["stopReason"] == "stop" {
                        events.push(Event::text(EventKind::TurnEnd, "", ts.clone()));
                    }
                }
                Some("toolResult") => {
                    if body["content"]
                        .as_array()
                        .is_some_and(|blocks| blocks.iter().any(|b| b["type"] != "text"))
                    {
                        events.push(Event::text(
                            EventKind::Other,
                            "unsupported non-text tool output",
                            ts.clone(),
                        ));
                    }
                    let output = Output {
                        id: body["toolCallId"]
                            .as_str()
                            .context("Pi tool result has no call id")?
                            .into(),
                        text: message::text(&body["content"]),
                        error: body["isError"] == true,
                    };
                    events.push(Event::text(EventKind::ToolResult, &output.text, ts.clone()));
                    parsed.outputs.push(output);
                }
                _ => events.push(Event::text(EventKind::Other, "", ts.clone())),
            }
        } else if matches!(kind, "compaction" | "branch_summary") {
            events.push(Event::text(
                EventKind::CompactSummary,
                value["summary"].as_str().unwrap_or(""),
                ts.clone(),
            ));
        } else {
            events.push(Event::text(EventKind::Other, "", ts.clone()));
        }
        parsed
            .session
            .events
            .extend(events.into_iter().map(|event| event.at_line(*line)));
    }
    Ok(parsed)
}

/// The records of `raw`, each with the line it stands on. A line that is not JSON is a transcript
/// this build cannot read, not a line to skip: skipping it would move every later line and pair a
/// tool call with another call's result.
fn rows_of(raw: &str) -> Result<Vec<(usize, Value)>> {
    raw.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(line, raw)| {
            let value = serde_json::from_str(raw)
                .with_context(|| format!("Pi transcript line {line} is not JSON"))?;
            Ok((line, value))
        })
        .collect()
}

fn records(raw: &str) -> Result<Vec<Value>> {
    Ok(rows_of(raw)?.into_iter().map(|(_, value)| value).collect())
}

/// The lines that hold the conversation Pi would resume: the records on the path from the root to
/// the leaf, which is the last record in file order. A record Pi wrote off that path (a branch
/// that was left, a label, a compaction of another branch) is not part of it.
fn active_lines(rows: &[(usize, Value)]) -> Result<BTreeSet<usize>> {
    let mut nodes = BTreeMap::<String, (Option<String>, usize)>::new();
    let mut leaf: Option<String> = None;
    for (line, value) in rows {
        if value["type"] == "session" {
            continue;
        }
        let Some(id) = value["id"].as_str() else {
            continue;
        };
        ensure!(
            !nodes.contains_key(id),
            "Pi transcript has duplicate event ids"
        );
        let parent = value["parentId"].as_str().map(str::to_owned);
        nodes.insert(id.to_owned(), (parent, *line));
        leaf = Some(id.to_owned());
    }
    let mut selected = BTreeSet::new();
    let mut cursor = leaf;
    let mut seen = BTreeSet::new();
    while let Some(id) = cursor {
        ensure!(seen.insert(id.clone()), "Pi transcript has a cycle");
        let Some((parent, line)) = nodes.get(&id) else {
            break;
        };
        selected.insert(*line);
        cursor = parent.clone();
    }
    Ok(selected)
}

/// A timestamp Pi accepts, taken from `at` when it is one and otherwise a fixed one. Pi stores
/// whatever string it is given, so the only requirement is that it be stable.
fn stamp(at: Option<&str>) -> String {
    at.unwrap_or("2026-01-01T00:00:00.000Z").to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(id: &str, cwd: &str) -> Value {
        json!({"type":"session","version":3,"id":id,"cwd":cwd,"timestamp":"2026-01-01T00:00:00.000Z"})
    }

    #[test]
    fn a_session_parses_its_leaf_path_and_keeps_a_left_branch_out() {
        let raw = format!(
            "{}\n{}\n{}\n{}\n",
            header("s1", "/workspace"),
            json!({"type":"message","id":"u","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"Remember the marker"}]}}),
            json!({"type":"message","id":"a","parentId":"u","timestamp":"2026-01-01T00:00:02.000Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"call-1","name":"read","arguments":{"path":"probe.txt"}},{"type":"thinking","thinking":"Opaque native reasoning"}],"stopReason":"toolUse"}}),
            json!({"type":"message","id":"r","parentId":"a","timestamp":"2026-01-01T00:00:03.000Z","message":{"role":"toolResult","toolCallId":"call-1","toolName":"read","content":[{"type":"text","text":"TOOL_MARKER"}],"isError":false}})
        );
        let session = Pi.parse(&raw).unwrap();
        assert_eq!(session.id, "s1");
        assert_eq!(session.cwd.as_deref(), Some("/workspace"));
        assert!(
            session
                .events
                .iter()
                .any(|event| event.text.as_deref() == Some("Remember the marker"))
        );
        assert!(
            session
                .events
                .iter()
                .any(|event| event.kind == EventKind::ToolUse)
        );
        assert!(
            session
                .events
                .iter()
                .any(|event| event.text.as_deref() == Some("TOOL_MARKER"))
        );
        assert!(Pi.open_tool_calls(&raw).is_empty());
        // A branch that was left is not on the path to the leaf, so it is not part of the session.
        let branched = format!(
            "{raw}{}\n",
            json!({"type":"message","id":"side","parentId":"u","timestamp":"2026-01-01T00:00:04.000Z","message":{"role":"assistant","content":[{"type":"text","text":"LEFT_BRANCH"}],"stopReason":"stop"}})
        );
        let session = Pi.parse(&branched).unwrap();
        assert!(
            session
                .events
                .iter()
                .any(|event| event.text.as_deref() == Some("LEFT_BRANCH"))
        );
        let resumed = format!(
            "{branched}{}\n",
            json!({"type":"message","id":"next","parentId":"r","timestamp":"2026-01-01T00:00:05.000Z","message":{"role":"assistant","content":[{"type":"text","text":"Done"}],"stopReason":"stop"}})
        );
        let session = Pi.parse(&resumed).unwrap();
        assert!(
            !session
                .events
                .iter()
                .any(|event| event.text.as_deref() == Some("LEFT_BRANCH"))
        );
        assert!(
            session
                .events
                .iter()
                .any(|event| event.kind == EventKind::TurnEnd)
        );
    }

    #[test]
    fn an_open_call_is_closed_on_install_and_the_header_is_rewritten() {
        let raw = format!(
            "{}\n{}\n",
            header("s1", "/workspace"),
            json!({"type":"message","id":"a","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"call-1","name":"read","arguments":{"path":"probe.txt"}}],"stopReason":"toolUse"}})
        );
        assert_eq!(Pi.open_tool_calls(&raw).len(), 1);
        let localized = Pi.localize(&raw, "newid1", Path::new("/new")).unwrap();
        assert!(localized.contains("\"cwd\":\"/new\""));
        assert!(localized.contains("newid1"));
        assert!(Pi.open_tool_calls(&localized).is_empty());
        assert_eq!(Pi.parse(&localized).unwrap().id, "newid1");
    }

    #[test]
    fn a_session_id_pi_would_refuse_is_refused() {
        assert!(valid_id("abc123"));
        assert!(valid_id("019a1b2c-3d4e-7f80-9abc-def012345678"));
        assert!(!valid_id(""));
        assert!(!valid_id("-abc"));
        assert!(!valid_id("abc-"));
        assert!(!valid_id("has space"));
        assert!(Pi.localize("{}", "-bad", Path::new("/new")).is_err());
    }

    /// A session installed for a folder lands where Pi keeps that folder's sessions, under the new
    /// id and with the folder in its header, is listed for that folder, is a session file agit
    /// reads, and is resumed by its path. A path outside Pi's sessions folder, one that only names
    /// a session through a link leading out of it, a file not named as a session, and a file
    /// without a Pi header are not session files; a session in the folder
    /// `PI_CODING_AGENT_SESSION_DIR` names is, kept there flat. A check by name alone would read
    /// any file a caller names.
    #[test]
    fn an_installed_session_is_found_where_pi_keeps_it_and_nothing_else_is_read() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let sessions = root.join("agent/sessions");
        let moved = root.join("moved");
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&moved).unwrap();
        let raw = format!(
            "{}\n{}\n{}\n",
            header("old", "/elsewhere"),
            json!({"type":"message","id":"u","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"Rename the flag"}]}}),
            json!({"type":"message","id":"a","parentId":"u","timestamp":"2026-01-01T00:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"Renamed."}],"stopReason":"stop"}})
        );
        let id = Pi.mint_id();
        assert!(
            uuid::Uuid::try_parse(&id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id),
            "{id}"
        );
        let installed = install_at(&sessions, &raw, &id, &work).unwrap();
        assert_eq!(installed.session_id, id);
        assert_eq!(
            installed.path.parent().unwrap(),
            sessions.join(format!("--{}--", slug(&work)))
        );
        let header = header_of(&installed.path).unwrap();
        assert_eq!(header["id"], id.as_str());
        assert_eq!(header["cwd"], work.to_string_lossy().as_ref());
        let Next::Resume(command) = &installed.next else {
            panic!("an installed session is resumed");
        };
        assert!(
            command.contains(&format!(
                "--session {}",
                crate::adapter::shell_arg(&installed.path.to_string_lossy())
            )),
            "{command}"
        );
        let pi = |dir| Root {
            dir,
            layout: Layout::Pi,
        };
        let roots = [
            pi(sessions.clone()),
            Root {
                dir: moved.clone(),
                layout: Layout::Flat,
            },
        ];
        let listed = list_in(&roots, false, None).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        assert_eq!(
            listed[0].cwd.as_deref(),
            Some(work.to_string_lossy().as_ref())
        );
        // A complete reading reads the same sessions, finds none where Pi's folder isn't, and
        // fails where it can't tell whether the folder is there.
        assert_eq!(list_in(&roots, true, None).unwrap().len(), 1);
        assert!(
            list_in(&[pi(root.join("absent"))], true, None)
                .unwrap()
                .is_empty()
        );
        #[cfg(unix)]
        {
            let file = root.join("file");
            std::fs::write(&file, "").unwrap();
            assert!(list_in(&[pi(file.join("sessions"))], true, None).is_err());
        }
        let texts: Vec<_> = Pi
            .parse(&std::fs::read_to_string(&installed.path).unwrap())
            .unwrap()
            .events
            .into_iter()
            .filter_map(|event| event.text)
            .filter(|text| !text.is_empty())
            .collect();
        assert_eq!(texts, ["Rename the flag", "Renamed."]);

        let is = |path: &Path| is_session_file_in(&roots, path);
        assert!(is(&installed.path));
        let flat = moved.join(format!("2026-01-01T00-00-00-000Z_{id}.jsonl"));
        std::fs::copy(&installed.path, &flat).unwrap();
        assert!(is(&flat));
        let outside = root.join(format!("2026-01-01T00-00-00-000Z_{id}.jsonl"));
        std::fs::copy(&installed.path, &outside).unwrap();
        assert!(!is(&outside));
        let unnamed = installed.path.with_file_name("notes.jsonl");
        std::fs::copy(&installed.path, &unnamed).unwrap();
        assert!(!is(&unnamed));
        let headless = installed
            .path
            .with_file_name(format!("2026-01-01T00-00-00-000Z_x{id}.jsonl"));
        std::fs::write(&headless, "{\"type\":\"message\"}\n").unwrap();
        assert!(!is(&headless));
        #[cfg(unix)]
        {
            let link = installed
                .path
                .with_file_name(format!("2026-01-01T00-00-00-000Z_y{id}.jsonl"));
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(!is(&link));
        }
    }

    #[test]
    fn the_project_directory_follows_pi_slug() {
        assert_eq!(
            slug(Path::new("/Users/me/my project")),
            "Users-me-my project"
        );
        assert_eq!(slug(Path::new("C:\\work\\repo")), "C--work-repo");
    }
}
