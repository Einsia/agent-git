//! Shared transcript parsing, validation, and discovery for Antigravity runtimes.

use super::{Event, EventKind, Session, SessionRef, ToolDetail, ToolDetails};
use crate::Result;
use anyhow::{Context, ensure};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Maximum bytes read from the head of an unindexed brain transcript when extracting a gist.
const GIST_SCAN_BYTES: usize = 64 * 1024;
/// Maximum brain directories visited during fallback discovery when no summary index covers them.
const MAX_BRAIN_ENTRIES: usize = 4096;

pub(crate) fn canonical_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok_and(|parsed| parsed.to_string() == id)
}

pub(crate) fn transcript_path_in(root: &Path, id: &str) -> Option<PathBuf> {
    canonical_id(id).then_some(())?;
    Some(
        root.join("brain")
            .join(id)
            .join(".system_generated/logs/transcript.jsonl"),
    )
}

/// Only a regular file whose canonical path stays under the canonicalized runtime root is trusted.
/// Symlinks pointing outside the runtime root are rejected so transcript paths cannot escape.
pub(crate) fn checked_file_in(root: &Path, path: &Path) -> bool {
    path.is_file()
        && root
            .canonicalize()
            .ok()
            .zip(path.strip_prefix(root).ok())
            .is_some_and(|(canon_root, relative)| {
                path.canonicalize().ok().as_ref() == Some(&canon_root.join(relative))
            })
}

pub(crate) fn path_id_in<'a>(root: &Path, path: &'a Path) -> Option<&'a str> {
    let id = path.ancestors().nth(3)?.file_name()?.to_str()?;
    let expected = transcript_path_in(root, id)?;
    (path == expected
        || (checked_file_in(root, &expected)
            && expected.canonicalize().ok().as_deref() == Some(path)))
    .then_some(id)
}

#[cfg(any(feature = "cli", feature = "rc"))]
pub(crate) fn hook_transcript_in(
    root: &Path,
    id: &str,
    reported: &Path,
    stop: bool,
) -> Option<PathBuf> {
    let filtered = transcript_path_in(root, id)?;
    if reported != filtered && reported != filtered.with_file_name("transcript_full.jsonl") {
        return None;
    }
    if stop && !(checked_file_in(root, reported) && checked_file_in(root, &filtered)) {
        return None;
    }
    Some(filtered)
}

pub(crate) fn index_in(root: &Path) -> Result<Option<Connection>> {
    let path = root.join("conversation_summaries.db");
    if !path.try_exists()? {
        return Ok(None);
    }
    ensure!(
        checked_file_in(root, &path),
        "invalid Antigravity summary index path"
    );
    Ok(Some(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?))
}

/// Result of looking up a session's workspace membership in `conversation_summaries.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkspaceLookup {
    /// Top-level session row present; empty means the index entry carries no valid workspace URI.
    Indexed(Vec<PathBuf>),
    /// Row belongs to a child subagent conversation and must not be captured as a top-level turn.
    ChildSession,
    /// No summary database exists, or it holds no row for this conversation yet.
    Unindexed,
}

pub(crate) fn workspaces(uris: &str) -> Option<Vec<PathBuf>> {
    let uris: Vec<String> = serde_json::from_str(uris).ok()?;
    let mut paths = Vec::with_capacity(uris.len());
    for uri in uris {
        paths.push(url::Url::parse(&uri).ok()?.to_file_path().ok()?);
    }
    (!paths.is_empty()).then_some(paths)
}

pub(crate) fn workspace(uris: &str) -> Option<PathBuf> {
    let paths = workspaces(uris)?;
    let [single] = paths.as_slice() else {
        return None;
    };
    Some(single.clone())
}

pub(crate) fn workspace_lookup_in(root: &Path, id: &str) -> WorkspaceLookup {
    let db = match index_in(root) {
        Ok(Some(db)) => db,
        Ok(None) => return WorkspaceLookup::Unindexed,
        Err(_) => return WorkspaceLookup::Indexed(Vec::new()),
    };
    let row: std::result::Result<(String, String), rusqlite::Error> = db.query_row(
        "SELECT workspace_uris, parent_conversation_id FROM conversation_summaries WHERE conversation_id=?",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    );
    match row {
        Ok((uris, parent)) if parent.is_empty() => {
            WorkspaceLookup::Indexed(workspaces(&uris).unwrap_or_default())
        }
        Ok(_) => WorkspaceLookup::ChildSession,
        Err(rusqlite::Error::QueryReturnedNoRows) => WorkspaceLookup::Unindexed,
        Err(_) => WorkspaceLookup::Indexed(Vec::new()),
    }
}

pub(crate) fn recorded_workspace_in(root: &Path, id: &str) -> Option<String> {
    let WorkspaceLookup::Indexed(paths) = workspace_lookup_in(root, id) else {
        return None;
    };
    let [single] = paths.as_slice() else {
        return None;
    };
    single.to_str().map(str::to_owned)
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

/// An Antigravity step projected into privacy-publication message blocks.
///
/// Only finished conversation steps enter publication; user prompts are stripped to their
/// `<USER_REQUEST>` body so runtime metadata cannot bypass publication filtering.
#[cfg(feature = "cli")]
pub(crate) fn publication_message(value: &Value) -> Option<(String, Vec<Value>)> {
    if !native_step(value) || value["status"] != "DONE" {
        return None;
    }
    let content = value["content"].as_str();
    match (value["source"].as_str()?, value["type"].as_str()?) {
        ("USER_EXPLICIT", "USER_INPUT") => {
            let prompt = user_request(content?)?;
            (!prompt.is_empty()).then(|| {
                (
                    "user".into(),
                    vec![serde_json::json!({"type": "text", "text": prompt})],
                )
            })
        }
        ("MODEL", "PLANNER_RESPONSE") => {
            let mut blocks = Vec::new();
            if let Some(body) = content.filter(|body| !body.is_empty()) {
                blocks.push(serde_json::json!({"type": "text", "text": body}));
            }
            if let Some(calls) = value["tool_calls"].as_array() {
                for call in calls {
                    let Some(name) = call["name"].as_str() else {
                        continue;
                    };
                    let Some(args) = call.get("args") else {
                        continue;
                    };
                    let input = args
                        .as_str()
                        .and_then(|text| serde_json::from_str(text).ok())
                        .unwrap_or_else(|| args.clone());
                    blocks.push(serde_json::json!({
                        "type": "tool_use",
                        "id": "",
                        "name": name,
                        "input": input,
                    }));
                }
            }
            (!blocks.is_empty()).then(|| ("assistant".into(), blocks))
        }
        ("MODEL", "GENERIC") => {
            let output = content?;
            Some((
                "user".into(),
                vec![serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": "",
                    "content": output,
                    "is_error": false,
                })],
            ))
        }
        _ => None,
    }
}

pub(crate) fn parse_steps(text: &str, runtime: &str) -> Result<Session> {
    let mut events = Vec::new();
    let mut awaiting_reply = false;
    for (line, raw) in text.lines().enumerate() {
        let step: Value = serde_json::from_str(raw)?;
        ensure!(native_step(&step), "invalid Antigravity step");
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
                        .context("missing Antigravity tool name")?;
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
        runtime: runtime.into(),
        cwd: None,
        events,
    })
}

pub(crate) fn tool_details(session: &Session) -> ToolDetails {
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

pub(crate) fn parse_for_replay(mut session: Session, label: &str) -> Session {
    for event in &mut session.events {
        if event.kind == EventKind::ToolResult
            && let Some(body) = event.text.take()
        {
            event.kind = EventKind::AssistantReply;
            event.text = Some(format!("[{label} tool output without a call ID]\n{body}"));
        }
    }
    session
}

/// Extract the opening user request from a native transcript without reading the whole file.
/// Returns `None` for empty or non-top-level transcripts that contain no explicit user request.
fn first_user_gist(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = super::transcript_cwd::opening_file(path)?;
    let mut bytes = Vec::new();
    file.take(GIST_SCAN_BYTES as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = String::from_utf8_lossy(&bytes);
    for raw in text.lines() {
        let Ok(step) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if !native_step(&step) {
            continue;
        }
        if step["source"] == "USER_EXPLICIT"
            && step["type"] == "USER_INPUT"
            && let Some(request) = step["content"].as_str().and_then(user_request)
        {
            let trimmed = request.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.chars().take(200).collect());
            }
        }
    }
    None
}

/// Discover sessions under `root`.
///
/// Top-level rows from `conversation_summaries.db` are preferred because they carry workspace URIs
/// and exclude child subagent conversations. When `include_unindexed_brain` is true, brain
/// transcripts absent from the summary index (or when no summary index exists) are also discovered
/// so IDE and desktop conversations remain visible without requiring a CLI index.
pub(crate) fn list_sessions_in(
    root: &Path,
    runtime: &'static str,
    include_unindexed_brain: bool,
) -> Result<Vec<SessionRef>> {
    let mut sessions = Vec::new();
    let mut seen = HashSet::new();

    if let Some(db) = index_in(root)? {
        if let Ok(mut children) = db.prepare(
            "SELECT conversation_id FROM conversation_summaries WHERE parent_conversation_id != ''",
        ) && let Ok(mut rows) = children.query([])
        {
            while let Ok(Some(row)) = rows.next() {
                if let Ok(child_id) = row.get::<_, String>(0) {
                    seen.insert(child_id);
                }
            }
        }
        let mut statement = db.prepare(
            "SELECT conversation_id, workspace_uris, title FROM conversation_summaries WHERE parent_conversation_id='' ORDER BY last_modified_time DESC",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            seen.insert(id.clone());
            let Some(path) =
                transcript_path_in(root, &id).filter(|path| checked_file_in(root, path))
            else {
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
                runtime,
                gist: None,
                title: (!title.is_empty()).then_some(title),
            });
        }
    }

    if include_unindexed_brain {
        let brain = root.join("brain");
        if brain.is_dir() {
            let Ok(entries) = std::fs::read_dir(&brain) else {
                return Ok(sessions);
            };
            for entry in entries.take(MAX_BRAIN_ENTRIES).flatten() {
                let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if seen.contains(&id) || !canonical_id(&id) {
                    continue;
                }
                let Some(path) =
                    transcript_path_in(root, &id).filter(|path| checked_file_in(root, path))
                else {
                    continue;
                };
                let Some(gist) = first_user_gist(&path) else {
                    continue;
                };
                let Ok(meta) = path.metadata() else {
                    continue;
                };
                let Ok(mtime) = meta.modified() else {
                    continue;
                };
                seen.insert(id.clone());
                sessions.push(SessionRef {
                    id,
                    mtime,
                    path,
                    cwd: None,
                    runtime,
                    gist: Some(gist),
                    title: None,
                });
            }
        }
    }

    Ok(sessions)
}
