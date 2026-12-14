//! Trae products share native records, but never share a local session namespace.

use super::native_message::{self as message, Call, Output};
use super::native_snapshot::{self as native, Limits, Snapshot, Source};
use super::{
    Adapter, Capability, Event, EventKind, Installed, Next, OpenCall, Session, SessionRef,
    ToolDetails,
};
use crate::Result;
use anyhow::{Context, ensure};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

mod crypto;
mod media;
mod restore;
mod storage;

pub struct Trae;
pub struct TraeCn;

fn valid_id(id: &str) -> Result<()> {
    ensure!(
        id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "Trae session ID must be a full hexadecimal native ID"
    );
    Ok(())
}

fn decode(value: &Value) -> Result<Value> {
    match value {
        Value::String(text) => serde_json::from_str(text).context("invalid Trae JSON field"),
        Value::Null => Ok(Value::Null),
        other => Ok(other.clone()),
    }
}

fn text(value: &Value) -> String {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                (item["type"] == "text")
                    .then(|| {
                        item["text_content"]
                            .as_str()
                            .or_else(|| item["text"].as_str())
                    })
                    .flatten()
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::String(text) => text.clone(),
        _ => String::new(),
    }
}

fn timestamp(row: &Value) -> Option<String> {
    chrono::DateTime::from_timestamp(row["created_at"].as_i64()?, 0).map(|time| time.to_rfc3339())
}

fn live(row: &Value) -> bool {
    row["deleted_at"].as_i64().unwrap_or(0) == 0 && row["is_archived"].as_i64().unwrap_or(0) == 0
}

struct Parsed {
    session: Session,
    calls: Vec<Call>,
    outputs: Vec<Output>,
}

// A completion owns its model history and native relationship definitions, not just visible text.
fn record_orders(records: &[&Value]) -> Result<Vec<Option<i64>>> {
    let mut messages = HashMap::new();
    for record in records.iter().filter(|r| r["table"] == "chat_message") {
        let row = &record["data"];
        let id = row["message_id"]
            .as_str()
            .context("Trae message has no identity")?;
        let index = row["message_index"]
            .as_i64()
            .context("Trae message has no native order")?;
        messages.insert(id, index);
    }
    let direct = |row: &Value| {
        ["message_id", "response_message_id"]
            .into_iter()
            .find_map(|key| row[key].as_str().and_then(|id| messages.get(id)).copied())
    };
    let mut entities = HashMap::<(&str, String), i64>::new();
    let mut assign = |kind: &'static str, value: &Value, index: i64| {
        if let Some(id) = value.as_str().filter(|s| !s.is_empty()) {
            // Shared definitions precede their earliest message so every later prefix retains them.
            entities
                .entry((kind, id.into()))
                .and_modify(|order| *order = (*order).min(index))
                .or_insert(index);
        }
    };
    for record in records {
        let row = &record["data"];
        let Some(index) = direct(row) else { continue };
        match record["table"].as_str() {
            Some("chat_message_task" | "task") => assign("task_id", &row["task_id"], index),
            Some("chat_turn") => {
                assign("turn_id", &row["turn_id"], index);
                assign("requirement_id", &row["requirement_id"], index);
            }
            _ => {}
        }
        if record["table"] == "history_v2" {
            assign("agent_run_id", &row["agent_run_id"], index);
        }
        if record["table"] == "chat_message_task" {
            let content = decode(&row["content"])?;
            for item in content["messages"].as_array().into_iter().flatten() {
                assign("agent_run_id", &item["plan_item"]["agent_run_id"], index);
            }
        }
    }
    Ok(records
        .iter()
        .map(|record| {
            let row = &record["data"];
            direct(row).or_else(|| {
                let field = match record["table"].as_str()? {
                    "task" => "task_id",
                    "agent_run" => "agent_run_id",
                    "chat_requirement" => "requirement_id",
                    _ => return None,
                };
                row[field]
                    .as_str()
                    .and_then(|id| entities.get(&(field, id.to_owned())))
                    .copied()
            })
        })
        .collect())
}

fn parse(raw: &str, product: &str) -> Result<Parsed> {
    let mut coordinates = Vec::new();
    let records: Vec<Value> = raw
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(line, text)| {
            coordinates.push(line);
            serde_json::from_str(text)
        })
        .collect::<std::result::Result<_, _>>()?;
    let mut parsed = Parsed {
        session: Session {
            id: String::new(),
            runtime: product.into(),
            cwd: None,
            events: vec![],
        },
        calls: vec![],
        outputs: vec![],
    };
    let mut headers = 0;
    let mut session_visible = true;
    let mut messages = HashMap::new();
    let mut turns = HashMap::new();
    for (record_line, record) in records.iter().enumerate() {
        ensure!(record.is_object(), "Trae record must be an object");
        let row = &record["data"];
        let id = if record["type"] == "trae_session" {
            headers += 1;
            ensure!(
                headers == 1 && record["version"] == 1,
                "unsupported or duplicate Trae header"
            );
            parsed.session.cwd = record["cwd"].as_str().map(str::to_owned);
            session_visible = live(row);
            row["session_id"].as_str()
        } else {
            record["session_id"]
                .as_str()
                .or_else(|| row["session_id"].as_str())
        };
        if let (Some(outer), Some(inner)) =
            (record["session_id"].as_str(), row["session_id"].as_str())
        {
            ensure!(outer == inner, "Trae row contradicts its session owner");
        }
        if let Some(id) = id {
            valid_id(id)?;
            ensure!(
                parsed.session.id.is_empty() || parsed.session.id == id,
                "Trae records mix native sessions"
            );
            parsed.session.id = id.into();
        }
        if record["table"] == "chat_message" {
            let id = row["message_id"]
                .as_str()
                .context("Trae message has no identity")?;
            ensure!(
                messages.insert(id.to_owned(), row.clone()).is_none(),
                "duplicate Trae message identity"
            );
        }
        if record["table"] == "chat_turn" {
            let id = row["response_message_id"]
                .as_str()
                .context("Trae turn has no response identity")?;
            ensure!(
                turns
                    .insert(id.to_owned(), (row.clone(), coordinates[record_line]))
                    .is_none(),
                "duplicate Trae response turn"
            );
        }
    }
    ensure!(
        !parsed.session.id.is_empty(),
        "Trae history has no session identity"
    );
    let orders = record_orders(&records.iter().collect::<Vec<_>>())?;
    let mut completion_lines = HashMap::<i64, usize>::new();
    for (index, order) in orders.into_iter().enumerate() {
        if let Some(order) = order {
            completion_lines
                .entry(order)
                .and_modify(|line| *line = (*line).max(coordinates[index]))
                .or_insert(coordinates[index]);
        }
    }
    let mut entries = Vec::new();
    for (line, record) in records.iter().enumerate() {
        let row = &record["data"];
        if let Some("chat_message_general" | "chat_message_task") = record["table"].as_str() {
            let id = row["message_id"]
                .as_str()
                .context("Trae content has no message identity")?;
            let owner = messages
                .get(id)
                .context("Trae content has no owning message")?;
            if !session_visible || record["visible"] == false || !live(row) || !live(owner) {
                continue;
            }
            entries.push((
                owner["message_index"]
                    .as_i64()
                    .context("Trae message has no native order")?,
                coordinates[line],
                record,
                owner,
            ));
        }
    }
    entries.sort_by_key(|(order, line, _, _)| (*order, *line));
    let mut visible = HashSet::new();
    for (order, line, record, owner) in entries {
        ensure!(
            visible.insert(order),
            "ambiguous Trae visible message order"
        );
        let row = &record["data"];
        let ts = timestamp(owner);
        let id = row["message_id"].as_str().unwrap();
        if record["table"] == "chat_message_general" {
            ensure!(
                owner["message_role"] == "user",
                "unsupported Trae general message role"
            );
            let content = decode(&row["content"])?;
            let body = text(&content);
            let has_images = content
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "image"));
            for block in content
                .as_array()
                .into_iter()
                .flatten()
                .filter(|b| b["type"] == "image")
            {
                media::image(block)?;
            }
            if !body.is_empty() || has_images {
                parsed
                    .session
                    .events
                    .push(Event::text(EventKind::UserPrompt, body, ts.clone()).at_line(line));
            }
            for block in content
                .as_array()
                .into_iter()
                .flatten()
                .filter(|b| b["type"] != "text" && b["type"] != "image")
            {
                parsed.session.events.push(
                    Event::text(EventKind::Other, block.to_string(), ts.clone()).at_line(line),
                );
            }
        } else {
            ensure!(
                owner["message_role"] == "assistant",
                "unsupported Trae task message role"
            );
            let content = decode(&row["content"])?;
            let items = content["messages"]
                .as_array()
                .context("Trae task messages unavailable")?;
            let mut had_text = false;
            for item in items {
                if item["type"] != "plan_item" {
                    parsed
                        .session
                        .events
                        .push(Event::text(EventKind::Other, "", ts.clone()).at_line(line));
                    continue;
                }
                let plan = &item["plan_item"];
                if plan["hide"] == true {
                    continue;
                }
                if let Some(reasoning) =
                    plan["reasoning_content"].as_str().filter(|s| !s.is_empty())
                {
                    parsed
                        .session
                        .events
                        .push(Event::text(EventKind::Other, reasoning, ts.clone()).at_line(line));
                }
                if let Some(thought) = plan["thought"].as_str().filter(|s| !s.is_empty()) {
                    had_text = true;
                    parsed.session.events.push(
                        Event::text(EventKind::AssistantReply, thought, ts.clone()).at_line(line),
                    );
                }
                let tool = &plan["tool_call_info"];
                if tool["name"] == "finish" {
                    let params = message::input(&tool["params"]);
                    let reply = params["summary"]
                        .as_str()
                        .context("Trae finish record has no reply text")?;
                    if !reply.is_empty() {
                        had_text = true;
                        parsed.session.events.push(
                            Event::text(EventKind::AssistantReply, reply, ts.clone()).at_line(line),
                        );
                    }
                    continue;
                }
                if let Some(name) = tool["name"].as_str().filter(|name| !name.is_empty()) {
                    let call_id = tool["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .context("Trae tool has no call identity")?;
                    let call = Call {
                        line,
                        id: call_id.into(),
                        name: name.into(),
                        input: message::input(&tool["params"]),
                    };
                    parsed
                        .session
                        .events
                        .push(message::tool_event(&call, ts.clone()));
                    parsed.calls.push(call);
                    if tool.get("result").is_some_and(|v| {
                        !v.is_null() && v.as_object().is_none_or(|map| !map.is_empty())
                    }) {
                        let result = &tool["result"];
                        let output = restore::output_text(result);
                        parsed.session.events.push(
                            Event::text(EventKind::ToolResult, &output, ts.clone()).at_line(line),
                        );
                        parsed.outputs.push(Output {
                            id: call_id.into(),
                            text: output,
                            error: restore::failed(result),
                        });
                    }
                }
            }
            if !had_text && let Some(summary) = row["summary"].as_str().filter(|s| !s.is_empty()) {
                parsed.session.events.push(
                    Event::text(EventKind::AssistantReply, summary, ts.clone()).at_line(line),
                );
            }
            if let Some((turn, turn_line)) = turns.get(id).filter(|(turn, _)| live(turn))
                && matches!(
                    turn["turn_status"].as_str(),
                    Some("completed" | "failed" | "canceled")
                )
            {
                parsed.session.events.push(
                    Event::text(EventKind::TurnEnd, "", ts).at_line(
                        completion_lines
                            .get(&order)
                            .copied()
                            .unwrap_or(line)
                            .max(*turn_line),
                    ),
                );
            }
        }
    }
    Ok(parsed)
}

pub(super) fn captured_image(block: &Value) -> Result<super::UserImage> {
    media::image(block)
}

fn image_details(raw: &str, session: &Session, mut details: ToolDetails) -> ToolDetails {
    let lines: Vec<_> = raw.lines().collect();
    for (index, event) in session
        .events
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == EventKind::UserPrompt)
    {
        let Some(content) = event
            .line
            .and_then(|n| lines.get(n))
            .and_then(|line| serde_json::from_str::<Value>(line).ok())
            .and_then(|v| decode(&v["data"]["content"]).ok())
        else {
            continue;
        };
        let Some(blocks) = content.as_array() else {
            continue;
        };
        if !blocks.iter().any(|b| b["type"] == "image") {
            continue;
        }
        let content = blocks
            .iter()
            .filter_map(|block| {
                if block["type"] == "image" {
                    media::image(block).ok().map(super::UserContent::Image)
                } else if block["type"] == "text" {
                    block["text_content"]
                        .as_str()
                        .or_else(|| block["text"].as_str())
                        .map(|s| super::UserContent::Text(s.into()))
                } else {
                    None
                }
            })
            .collect();
        details.insert_images(index, content);
    }
    details
}

fn line_details(value: &Value) -> super::detail::LineDetails {
    use super::detail::{EventDetail, LineDetails, plaintext};
    let mut details = LineDetails::default();
    if value["table"] != "chat_message_task" {
        return details;
    }
    let Ok(content) = decode(&value["data"]["content"]) else {
        return details;
    };
    for item in content["messages"].as_array().into_iter().flatten() {
        if item["type"] != "plan_item" || item["plan_item"]["hide"] == true {
            continue;
        }
        let plan = &item["plan_item"];
        if let Some(body) = plan["reasoning_content"]
            .as_str()
            .filter(|body| !body.is_empty())
        {
            details.opaque.push(plaintext(body));
        }
        let tool = &plan["tool_call_info"];
        if tool["name"] != "finish" && tool["name"].as_str().is_some_and(|name| !name.is_empty()) {
            details.tools.push(EventDetail {
                input: Some(message::input(&tool["params"])),
                ..Default::default()
            });
        }
    }
    details
}

/// Publish only typed visible content; request context and model connection fields stay private.
pub(crate) fn published(value: &Value) -> Option<Value> {
    if value["type"] != "trae_record" || value["visible"] != true {
        return None;
    }
    let row = &value["data"];
    if !live(row) {
        return None;
    }
    let table = value["table"].as_str()?;
    let mut data = serde_json::Map::new();
    for key in ["id", "message_id", "session_id", "created_at", "deleted_at"] {
        if let Some(v) = row.get(key) {
            data.insert(key.into(), v.clone());
        }
    }
    match table {
        "chat_message" => {
            for key in [
                "message_type",
                "message_role",
                "message_index",
                "is_archived",
                "reply_to_message_id",
            ] {
                if let Some(v) = row.get(key) {
                    data.insert(key.into(), v.clone());
                }
            }
        }
        "chat_message_general" => {
            let content = decode(&row["content"]).ok()?;
            let blocks: Vec<_> = content
                .as_array()?
                .iter()
                .filter_map(|block| {
                    if block["type"] == "image" {
                        return Some(json!({"type":"image","source":block["source"]}));
                    }
                    if block["type"] != "text" {
                        return None;
                    }
                    block["text_content"]
                        .as_str()
                        .or_else(|| block["text"].as_str())
                        .map(|body| json!({"type":"text","text_content":body}))
                })
                .collect();
            if blocks.is_empty() {
                return None;
            }
            data.insert("content".into(), json!(blocks));
        }
        "chat_message_task" => {
            let content = decode(&row["content"]).ok()?;
            let items: Vec<_> = content["messages"].as_array()?.iter().filter(|item| item["type"] == "plan_item" && item["plan_item"]["hide"] != true)
                .map(|item| {
                    let plan = &item["plan_item"];
                    let tool = &plan["tool_call_info"];
                    if tool["name"] == "finish" {
                        let params = message::input(&tool["params"]);
                        return json!({"type":"plan_item","plan_item":{
                            "thought":params["summary"].as_str(),
                            "reasoning_content":plan["reasoning_content"].as_str(),
                            "tool_call_info":{}
                        }});
                    }
                    json!({"type":"plan_item","plan_item":{
                        "thought":plan["thought"].as_str(),"reasoning_content":plan["reasoning_content"].as_str(),
                        "tool_call_info":{"id":tool["id"],"name":tool["name"],"params":tool["params"],"result":tool["result"]}
                    }})
                }).collect();
            data.insert("content".into(), json!({"messages":items}));
            data.insert("summary".into(), row["summary"].clone());
        }
        "chat_turn" => {
            for key in ["response_message_id", "reply_to_message_id", "turn_status"] {
                data.insert(key.into(), row[key].clone());
            }
        }
        _ => return None,
    }
    Some(
        json!({"type":"trae_record","table":table,"session_id":value["session_id"],"visible":true,"data":data}),
    )
}

/// Shared publication projection into the existing typed block protocol.
#[cfg(any(feature = "secret-vault", test))]
pub(crate) fn publication_message(value: &Value) -> Option<(String, Vec<Value>)> {
    let row = &value["data"];
    match value["table"].as_str()? {
        "chat_message_general" => {
            let content = decode(&row["content"]).ok()?;
            let blocks = content
                .as_array()?
                .iter()
                .filter_map(|b| {
                    if b["type"] == "image" {
                        Some(json!({"type":"image","source":b["source"]}))
                    } else {
                        b["text_content"]
                            .as_str()
                            .or_else(|| b["text"].as_str())
                            .map(|text| json!({"type":"text","text":text}))
                    }
                })
                .collect();
            Some(("user".into(), blocks))
        }
        "chat_message_task" => {
            let content = decode(&row["content"]).ok()?;
            let mut blocks = Vec::new();
            for item in content["messages"].as_array()? {
                let plan = &item["plan_item"];
                for (field, kind) in [("reasoning_content", "thinking"), ("thought", "text")] {
                    if let Some(body) = plan[field].as_str().filter(|s| !s.is_empty()) {
                        blocks.push(if kind == "thinking" {
                            json!({"type":kind,"thinking":body})
                        } else {
                            json!({"type":kind,"text":body})
                        });
                    }
                }
                let tool = &plan["tool_call_info"];
                if tool["name"] == "finish" {
                    let params = message::input(&tool["params"]);
                    if let Some(reply) = params["summary"].as_str().filter(|s| !s.is_empty()) {
                        blocks.push(json!({"type":"text","text":reply}));
                    }
                    continue;
                }
                if tool["name"].as_str().is_some_and(|s| !s.is_empty()) {
                    blocks.push(json!({"type":"tool_use","id":tool["id"],"name":tool["name"],"input":message::input(&tool["params"])}));
                    if let Some(result) = tool
                        .get("result")
                        .filter(|v| !v.is_null() && v.as_object().is_none_or(|o| !o.is_empty()))
                    {
                        blocks.push(
                            json!({"type":"tool_result","tool_use_id":tool["id"],"content":result}),
                        );
                    }
                }
            }
            if blocks.is_empty()
                && let Some(summary) = row["summary"].as_str()
            {
                blocks.push(json!({"type":"text","text":summary}));
            }
            Some(("assistant".into(), blocks))
        }
        _ => None,
    }
}

/// Validate the portable image before native resource registration.
pub fn validate_user_image(image: &super::UserImage) -> Result<String> {
    media::validate_user(image)
}

/// Render images only after the caller registers their content in the selected native account.
pub fn render_registered_images(
    session: &Session,
    id: &str,
    cwd: &Path,
    product: &str,
    details: &ToolDetails,
    registrations: &std::collections::BTreeMap<String, String>,
) -> Result<String> {
    ensure!(
        matches!(product, "trae" | "trae-cn"),
        "invalid Trae product"
    );
    restore::render_registered(session, id, cwd, product, details, registrations)
}

/// Check the stopped destination and its project before an online image upload.
pub fn check_image_restore_target(product: &str, cwd: &Path) -> Result<()> {
    storage::image_target(product, cwd)
}
/// Validate all proposed records against a private copy before registration creates resources.
pub fn check_registered_image_rows(product: &str, raw: &str, cwd: &Path) -> Result<()> {
    storage::image_rows(product, raw, cwd)
}

/// Install only an explicitly registered image history; ordinary installation refuses images.
pub fn install_registered_images(
    raw: &str,
    id: &str,
    cwd: &Path,
    product: &str,
) -> Result<Installed> {
    ensure!(
        matches!(product, "trae" | "trae-cn"),
        "invalid Trae product"
    );
    install_history(raw, id, cwd, product, true)
}
fn install_history(
    raw: &str,
    id: &str,
    cwd: &Path,
    product: &str,
    registered: bool,
) -> Result<Installed> {
    valid_id(id)?;
    let session = parse(raw, product)?.session;
    if !registered {
        image_details(raw, &session, ToolDetails::default()).ensure_image_target("trae")?;
    }
    storage::install(product, raw, id, cwd)?;
    let path = super::sqlite_native::cache(storage::snapshot(product, id, Limits::capture())?)?;
    Ok(Installed {
        path,
        session_id: id.into(),
        next: Next::HandOff {
            trigger: format!(
                "Open {} in {} and select the imported session {id} in its history.",
                cwd.display(),
                product
            ),
            fallback: format!(
                "The conversation is installed. Open {product} manually; do not replace its database while the application is running."
            ),
        },
    })
}

fn remint(id: &str, old: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(format!("{}:{id}:{old}", id.len()))[..12])
}

macro_rules! adapter {
    ($name:ident, $id:literal, $cli:literal) => {
        impl Adapter for $name {
            fn id(&self) -> &'static str {
                $id
            }
            fn cli(&self) -> &'static str {
                $cli
            }
            fn format(&self) -> &'static str {
                "trae"
            }
            fn capability(&self) -> Capability {
                Capability::ExportOnly
            }
            fn available(&self) -> bool {
                cfg!(target_os = "macos") && super::which($cli).is_some()
            }
            fn requires_turn_end(&self) -> bool {
                true
            }
            fn tail_is_complete(&self, events: &[&Event]) -> bool {
                events.last().is_some_and(|e| e.kind == EventKind::TurnEnd)
            }
            fn sessions_for(&self, cwd: &Path) -> Result<Vec<SessionRef>> {
                storage::list($id, Some(cwd))
            }
            fn all_sessions(&self) -> Result<Vec<SessionRef>> {
                storage::list($id, None)
            }
            fn unreadable_store(&self) -> Option<String> {
                storage::list($id, None).err().map(|e| e.to_string())
            }
            fn resolve(&self, id: &str, _cwd: Option<&Path>) -> Option<PathBuf> {
                let snapshot = storage::snapshot($id, id, Limits::capture()).ok()?;
                super::sqlite_native::cache(snapshot).ok()
            }
            fn lookup_native_readonly(&self, id: &str, limits: Limits) -> native::Result<Source> {
                storage::source($id, id, limits)
            }
            fn snapshot_native_readonly(
                &self,
                source: &Source,
                limits: Limits,
            ) -> native::Result<Snapshot> {
                if source.runtime != $id {
                    return Err(native::Unavailable::Unsupported);
                }
                let actual = storage::source($id, &source.session_id, limits)?;
                if actual.path != source.path {
                    return Err(native::Unavailable::Ambiguous);
                }
                storage::snapshot($id, &source.session_id, limits)
            }
            fn read_native_bytes_at(&self, id: &str, _path: &Path) -> Result<Vec<u8>> {
                Ok(storage::snapshot($id, id, Limits::capture())?.bytes)
            }
            fn parse(&self, raw: &str) -> Result<Session> {
                Ok(parse(raw, $id)?.session)
            }
            fn parse_at(&self, path: &Path) -> Result<Session> {
                let id = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .context("Trae cache path has no native ID")?;
                let cache = super::sqlite_native::cache_path($id, id)?;
                if path != cache && path.is_file() {
                    return self.parse(&std::fs::read_to_string(path)?);
                }
                let bytes = storage::snapshot($id, id, Limits::capture())?.bytes;
                self.parse(std::str::from_utf8(&bytes)?)
            }
            fn line_details(&self, value: &Value) -> super::detail::LineDetails {
                line_details(value)
            }
            fn tool_details(
                &self,
                raw: &str,
                session: &Session,
                include_output: bool,
            ) -> ToolDetails {
                image_details(
                    raw,
                    session,
                    parse(raw, $id)
                        .map(|p| message::details(session, &p.calls, &p.outputs, include_output))
                        .unwrap_or_default(),
                )
            }
            fn open_tool_calls(&self, raw: &str) -> Vec<OpenCall> {
                parse(raw, $id)
                    .map(|p| message::open_calls(&p.calls, &p.outputs, "Trae tool call"))
                    .unwrap_or_default()
            }
            fn record_identity(&self, v: &Value) -> Option<(String, Option<String>)> {
                let id = v["session_id"]
                    .as_str()
                    .or_else(|| v["data"]["session_id"].as_str())?;
                valid_id(id).ok()?;
                Some((id.into(), v["cwd"].as_str().map(str::to_owned)))
            }
            fn record_group(&self, v: &Value) -> Option<String> {
                self.record_identity(v).map(|(id, _)| id)
            }
            fn record_class(&self, v: &Value) -> super::RecordClass {
                if v["type"] == "trae_session" || v["type"] == "trae_record" {
                    super::RecordClass::Content
                } else {
                    super::RecordClass::Unknown
                }
            }
            fn render(&self, s: &Session, id: &str, cwd: &Path) -> Result<String> {
                restore::render(s, id, cwd, $id, &ToolDetails::default())
            }
            fn render_with(
                &self,
                s: &Session,
                id: &str,
                cwd: &Path,
                details: &ToolDetails,
            ) -> Result<String> {
                restore::render(s, id, cwd, $id, details)
            }
            fn localize(&self, raw: &str, id: &str, cwd: &Path) -> Result<String> {
                valid_id(id)?;
                parse(raw, $id)?;
                let localized = storage::localize(raw, id, cwd)?;
                let mut lines = Vec::new();
                for line in localized.lines() {
                    let mut value: Value = serde_json::from_str(line)?;
                    if value["type"] == "trae_session" {
                        value["runtime"] = json!($id);
                    }
                    lines.push(format!("{value}\n"));
                }
                Ok(lines.concat())
            }
            fn mint_id(&self) -> String {
                hex::encode(&uuid::Uuid::now_v7().as_bytes()[..12])
            }
            fn install(&self, raw: &str, id: &str, cwd: &Path) -> Result<Installed> {
                install_history(raw, id, cwd, $id, false)
            }
        }
    };
}
adapter!(Trae, "trae", "trae");
adapter!(TraeCn, "trae-cn", "trae-cn");

#[cfg(test)]
mod tests {
    use super::*;
    fn conversation() -> Session {
        Session {
            id: "origin".into(),
            runtime: "claude-code".into(),
            cwd: None,
            events: vec![
                Event::text(EventKind::UserPrompt, "Remember ORCHID", None),
                Event::text(EventKind::AssistantReply, "Remembered", None),
            ],
        }
    }
    const ID: &str = "0123456789abcdef01234567";
    #[test]
    fn text_restore_preserves_order_and_terminal_boundary_for_both_products() {
        for adapter in [&Trae as &dyn Adapter, &TraeCn as &dyn Adapter] {
            let raw = adapter
                .render(&conversation(), ID, Path::new("/workspace"))
                .unwrap();
            let parsed = adapter.parse(&raw).unwrap();
            assert_eq!(parsed.id, ID);
            assert_eq!(parsed.runtime, adapter.id());
            assert_eq!(
                parsed.events.iter().map(|e| e.kind).collect::<Vec<_>>(),
                vec![
                    EventKind::UserPrompt,
                    EventKind::AssistantReply,
                    EventKind::TurnEnd
                ]
            );
            assert_eq!(parsed.events[0].text.as_deref(), Some("Remember ORCHID"));
            assert_eq!(adapter.capability(), Capability::ExportOnly);
            assert!(
                adapter
                    .resume_command(ID, Path::new("/workspace"), None, None)
                    .is_none()
            );
        }
    }
    #[test]
    fn unknown_tool_output_is_not_successful_empty_output() {
        let raw = Trae
            .render(&conversation(), ID, Path::new("/workspace"))
            .unwrap();
        let raw = raw
            .lines()
            .map(|line| {
                let mut v: Value = serde_json::from_str(line).unwrap();
                if v["table"] == "chat_message_task" {
                    let mut c = decode(&v["data"]["content"]).unwrap();
                    c["messages"][0]["plan_item"]["tool_call_info"] =
                        json!({"id":"call","name":"Read","params":{"path":"file"},"result":{}});
                    v["data"]["content"] = json!(c.to_string());
                }
                format!("{v}\n")
            })
            .collect::<String>();
        let s = Trae.parse(&raw).unwrap();
        let i = s
            .events
            .iter()
            .position(|e| e.kind == EventKind::ToolUse)
            .unwrap();
        assert_eq!(Trae.open_tool_calls(&raw).len(), 1);
        assert!(
            Trae.tool_details(&raw, &s, true)
                .get(i)
                .unwrap()
                .output
                .is_none()
        );
    }
    #[test]
    fn mixed_identity_or_missing_message_owner_is_rejected() {
        let raw = Trae
            .render(&conversation(), ID, Path::new("/workspace"))
            .unwrap();
        let bad = raw
            + &format!(
                "{}\n",
                json!({"type":"trae_record","table":"history_v2","session_id":"fedcba9876543210fedcba98","data":{}})
            );
        assert!(Trae.parse(&bad).is_err());
    }
    #[test]
    fn publication_omits_connection_context_and_keeps_only_typed_user_content() {
        let value = json!({"type":"trae_record","table":"chat_message_general","session_id":ID,"visible":true,"data":{"message_id":"message","content":[{"type":"text","text_content":"hello","connection":"private"},{"type":"file","path":"private"}],"model_config":{"credential":"private"}}});
        let public = published(&value).unwrap();
        assert!(!public.to_string().contains("private"));
        assert_eq!(publication_message(&public).unwrap().1[0]["text"], "hello");
        assert!(
            published(
                &json!({"type":"trae_record","table":"history_v2","data":{"messages":"private"}})
            )
            .is_none()
        );
    }
    #[test]
    fn unsupported_content_or_missing_tool_details_fails_before_native_write() {
        let mut s = conversation();
        s.events.push(Event::text(EventKind::ToolUse, "tool", None));
        assert!(Trae.render(&s, ID, Path::new("/workspace")).is_err());
        for kind in [
            EventKind::Other,
            EventKind::UserInterjection,
            EventKind::CompactSummary,
        ] {
            let mut session = conversation();
            session
                .events
                .push(Event::text(kind, "not disposable", None));
            assert!(Trae.render(&session, ID, Path::new("/workspace")).is_err());
        }
    }
    #[test]
    fn each_restored_turn_retains_its_own_prompt_without_timestamp_ordering() {
        let mut s = conversation();
        s.events.extend([
            Event::text(EventKind::UserPrompt, "Second question", None),
            Event::text(EventKind::AssistantReply, "Second answer", None),
            Event::text(EventKind::UserPrompt, "Third pending question", None),
            Event::text(EventKind::UserPrompt, "Fourth pending question", None),
        ]);
        let raw = Trae.render(&s, ID, Path::new("/workspace")).unwrap();
        let users: Vec<String>=raw.lines().filter_map(|line| {
            let v:Value=serde_json::from_str(line).unwrap();
            if v["table"]!="history_v2" || v["data"]["content_source"]!="user_input" {return None;}
            Some(decode(&v["data"]["messages"]).unwrap()["raw_messages"][0]["content"][0]["text"].as_str().unwrap().to_owned())
        }).collect();
        assert_eq!(
            users,
            vec![
                "Remember ORCHID",
                "Second question",
                "Third pending question",
                "Fourth pending question"
            ]
        );
        let parsed = Trae.parse(&raw).unwrap();
        for (index, end) in parsed
            .events
            .iter()
            .filter(|e| e.kind == EventKind::TurnEnd)
            .enumerate()
        {
            let prefix = raw
                .lines()
                .take(end.line.unwrap() + 1)
                .map(|line| format!("{line}\n"))
                .collect::<String>();
            assert_eq!(
                crate::domain::turn::completed_count(&Trae.parse(&prefix).unwrap()),
                index + 1
            );
        }
        let spaced = raw.replace('\n', "\n\n");
        let parsed = Trae.parse(&spaced).unwrap();
        for event in &parsed.events {
            let v: Value =
                serde_json::from_str(spaced.lines().nth(event.line.unwrap()).unwrap()).unwrap();
            assert!(matches!(
                v["table"].as_str(),
                Some(
                    "chat_message_general"
                        | "chat_message_task"
                        | "chat_turn"
                        | "history_v2"
                        | "task"
                        | "agent_run"
                        | "chat_requirement"
                )
            ));
        }
    }
    #[test]
    fn archived_messages_and_duplicate_history_do_not_create_visible_turns() {
        let raw = Trae
            .render(&conversation(), ID, Path::new("/workspace"))
            .unwrap();
        let edited = raw
            .lines()
            .map(|line| {
                let mut v: Value = serde_json::from_str(line).unwrap();
                if v["table"] == "chat_message" {
                    v["data"]["is_archived"] = json!(1);
                }
                format!("{v}\n")
            })
            .collect::<String>();
        assert!(Trae.parse(&edited).unwrap().events.is_empty());
        let deleted = raw
            .lines()
            .map(|line| {
                let mut value: Value = serde_json::from_str(line).unwrap();
                if value["type"] == "trae_session" {
                    value["data"]["deleted_at"] = json!(1);
                }
                format!("{value}\n")
            })
            .collect::<String>();
        assert!(Trae.parse(&deleted).unwrap().events.is_empty());
        assert_eq!(Trae.parse(&raw).unwrap().counts().prompts, 1);
        assert!(published(&json!({"type":"trae_record","table":"chat_message_general","visible":false,"data":{"content":"secret"}})).is_none());
    }
    #[test]
    fn finish_summary_is_a_reply_in_native_and_published_transcripts() {
        let raw = Trae
            .render(&conversation(), ID, Path::new("/workspace"))
            .unwrap();
        let raw=raw.lines().map(|line| {
            let mut record:Value=serde_json::from_str(line).unwrap();
            if record["table"]=="chat_message_task" {
                let mut body=decode(&record["data"]["content"]).unwrap();
                body["messages"][0]["plan_item"]["thought"]=json!("");
                body["messages"][0]["plan_item"]["tool_call_info"]=json!({"id":"final-call","name":"finish","params":{"summary":"Final answer"},"result":{"success":true}});
                record["data"]["content"]=json!(body.to_string());
            }
            format!("{record}\n")
        }).collect::<String>();
        let session = Trae.parse(&raw).unwrap();
        assert_eq!(session.counts().replies, 1);
        assert_eq!(session.counts().tools, 0);
        assert!(
            session
                .events
                .iter()
                .any(|event| event.text.as_deref() == Some("Final answer"))
        );
        assert!(Trae.open_tool_calls(&raw).is_empty());
        let task: Value = raw
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|record| record["table"] == "chat_message_task")
            .unwrap();
        let public = published(&task).unwrap();
        let (_, blocks) = publication_message(&public).unwrap();
        assert!(blocks.iter().any(|block| block["text"] == "Final answer"));
        assert!(!blocks.iter().any(|block| block["type"] == "tool_use"));
        let pi = crate::adapter::pi::Pi
            .render(&session, "pi-finish-test", Path::new("/workspace"))
            .unwrap();
        let parsed = crate::adapter::pi::Pi.parse(&pi).unwrap();
        assert!(
            parsed
                .events
                .iter()
                .any(|event| event.kind == EventKind::AssistantReply
                    && event.text.as_deref() == Some("Final answer"))
        );
    }
}
