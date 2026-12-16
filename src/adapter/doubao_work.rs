//! Offline Doubao Work observations are source evidence, never a native restore format.

mod bundle;
#[cfg(test)]
pub(crate) mod tests;

use super::native_message::{self as message, Call, Output};
use super::{
    Adapter, Capability, Event, EventKind, Installed, RecordClass, Session, SessionRef,
    ToolDetails, detail,
};
use crate::Result;
use anyhow::{Context, ensure};
pub use bundle::{Observation, load_bundle};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub struct DoubaoWork;
const RUNTIME: &str = "doubao-work";

fn native_role(value: &Value) -> Option<&'static str> {
    match value["user_type"].as_u64()? {
        1 => Some("user"),
        2 => Some("assistant"),
        _ => None,
    }
}

fn record_body(value: &Value) -> &Value {
    &value["raw"]
}

fn call(value: &Value, line: usize) -> Option<Call> {
    (value["kind"] == "doubao.tool_call").then_some(())?;
    let raw = record_body(value);
    Some(Call {
        line,
        id: raw["call_id"].as_str()?.into(),
        name: raw["name"].as_str()?.into(),
        input: raw.get("input")?.clone(),
    })
}

fn output(value: &Value) -> Option<Output> {
    (value["kind"] == "doubao.tool_result").then_some(())?;
    let raw = record_body(value);
    Some(Output {
        id: raw["call_id"].as_str()?.into(),
        text: raw["output"].as_str()?.into(),
        error: raw["error"].as_bool().unwrap_or(false),
    })
}

fn text_blocks(value: &Value) -> Vec<Value> {
    value["content_block"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| {
            // Unknown blocks remain private evidence instead of being interpreted as conversation.
            let text = block["content"]["text_block"]["text"].as_str()?;
            Some(json!({"type":"text", "text":text}))
        })
        .collect()
}

fn api_block_text(block: &Value) -> Option<&str> {
    if block
        .get("type")
        .is_none_or(|kind| matches!(kind.as_str(), Some("text" | "input_text" | "output_text")))
    {
        block["text"].as_str()
    } else {
        None
    }
}

fn api_text_blocks(raw: &Value) -> Vec<Value> {
    raw["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(api_block_text)
        .map(|text| json!({"type":"text", "text":text}))
        .collect()
}

fn api_notice(raw: &Value) -> Option<&'static str> {
    match raw["reason"].as_str()? {
        "api_projection" => Some(
            "API projection: native pagination, lazy bodies, attachments and execution environment are unverified or not captured",
        ),
        "unassociated_trajectory" => Some(
            "Unassociated trajectory remains private evidence; no tool calls are attached to conversation messages",
        ),
        "partial_api_window" => {
            Some("API history window is partial: the last response reports more turns")
        }
        "truncated_api_text" => {
            Some("API message text is truncated according to the source response")
        }
        "unverified_api_truncation" => Some("API message truncation status is not available"),
        _ => None,
    }
}

/// Publication constructs new objects; native extensions and wrapper extras cannot escape.
pub(crate) fn published_record(value: &Value) -> Option<Value> {
    let kind = value["kind"].as_str()?;
    let raw = record_body(value);
    let public = match kind {
        "doubao.api_message" => {
            if !matches!(raw["role"].as_str(), Some("user" | "assistant")) {
                return None;
            }
            let blocks: Vec<_> = api_text_blocks(raw)
                .into_iter()
                .map(|block| json!({"type":"text", "text":block["text"]}))
                .collect();
            json!({"role":raw["role"], "content":blocks})
        }
        "doubao.api_notice" => {
            api_notice(raw)?;
            json!({"reason":raw["reason"]})
        }
        "doubao.message" => {
            native_role(raw)?;
            let blocks: Vec<_> = text_blocks(raw)
                .into_iter()
                .map(|block| json!({"content":{"text_block":{"text":block["text"]}}}))
                .collect();
            json!({"user_type":raw["user_type"], "content_block":blocks})
        }
        "doubao.tool_call" => {
            call(value, 0)?;
            json!({"call_id":raw["call_id"], "name":raw["name"], "input":raw["input"]})
        }
        "doubao.tool_result" => {
            output(value)?;
            json!({"call_id":raw["call_id"], "output":raw["output"], "error":raw["error"].as_bool().unwrap_or(false)})
        }
        _ => return None,
    };
    let mut public = public;
    for key in ["conversation_id", "message_id", "create_time"] {
        if let Some(field) = raw.get(key).filter(|field| field.is_string()) {
            public[key] = field.clone();
        }
    }
    Some(json!({"kind":kind, "session_id":value["session_id"].as_str()?, "raw":public}))
}

#[cfg(feature = "secret-vault")]
pub(crate) fn native_message(value: &Value) -> Option<(String, Vec<Value>)> {
    let public = published_record(value)?;
    let raw = record_body(&public);
    match public["kind"].as_str()? {
        "doubao.api_message" => Some((raw["role"].as_str()?.into(), api_text_blocks(raw))),
        "doubao.message" => Some((native_role(raw)?.into(), text_blocks(raw))),
        "doubao.tool_call" => Some((
            "assistant".into(),
            vec![json!({
                "type":"tool_use", "id":raw["call_id"], "name":raw["name"], "input":raw["input"]
            })],
        )),
        "doubao.tool_result" => Some((
            "user".into(),
            vec![json!({
                "type":"tool_result", "tool_use_id":raw["call_id"], "content":raw["output"], "is_error":raw["error"]
            })],
        )),
        _ => None,
    }
}

fn records(text: &str) -> Result<Vec<Value>> {
    ensure!(
        text.len() <= super::native_snapshot::MAX_NATIVE_BYTES,
        "Doubao carrier exceeds the byte budget"
    );
    let mut values = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        ensure!(
            values.len() < super::native_snapshot::MAX_NATIVE_RECORDS,
            "Doubao carrier exceeds the record budget"
        );
        values.push(serde_json::from_str(line).context("invalid Doubao carrier record")?);
    }
    Ok(values)
}

fn project(value: &Value, line: usize, events: &mut Vec<Event>) {
    let raw = record_body(value);
    let timestamp = message::timestamp(&raw["create_time"]);
    match value["kind"].as_str() {
        Some("doubao.api_message") => {
            if let Some(role @ ("user" | "assistant")) = raw["role"].as_str() {
                let text = api_text_blocks(raw)
                    .iter()
                    .filter_map(|block| block["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                events.push(
                    Event::text(
                        if role == "user" {
                            EventKind::UserPrompt
                        } else {
                            EventKind::AssistantReply
                        },
                        text,
                        timestamp.clone(),
                    )
                    .at_line(line),
                );
            }
            for block in raw["content"].as_array().into_iter().flatten() {
                if api_block_text(block).is_none() {
                    events.push(
                        Event::text(
                            EventKind::Other,
                            "Unsupported Doubao API content block",
                            timestamp.clone(),
                        )
                        .at_line(line),
                    );
                }
            }
        }
        Some("doubao.api_notice") => {
            if let Some(reason) = api_notice(raw) {
                events.push(Event::text(EventKind::Other, reason, timestamp).at_line(line));
            }
        }
        Some("doubao.message") => {
            if let Some(role) = native_role(raw) {
                let text = text_blocks(raw)
                    .iter()
                    .filter_map(|block| block["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                events.push(
                    Event::text(
                        if role == "user" {
                            EventKind::UserPrompt
                        } else {
                            EventKind::AssistantReply
                        },
                        text,
                        timestamp.clone(),
                    )
                    .at_line(line),
                );
            } else {
                events.push(
                    Event::text(
                        EventKind::Other,
                        "Unsupported Doubao message role",
                        timestamp.clone(),
                    )
                    .at_line(line),
                );
            }
            for block in raw["content_block"].as_array().into_iter().flatten() {
                if !block["content"]["text_block"]["text"].is_string() {
                    events.push(
                        Event::text(
                            EventKind::Other,
                            "Unsupported Doubao content block",
                            timestamp.clone(),
                        )
                        .at_line(line),
                    );
                }
            }
        }
        Some("doubao.tool_call") => {
            if let Some(call) = call(value, line) {
                events.push(message::tool_event(&call, timestamp));
            }
        }
        Some("doubao.tool_result") => {
            if let Some(output) = output(value) {
                events
                    .push(Event::text(EventKind::ToolResult, output.text, timestamp).at_line(line));
            }
        }
        Some("doubao.turn_end") => events.push(Event {
            kind: EventKind::TurnEnd,
            text: None,
            timestamp,
            paths: vec![],
            tool: None,
            line: Some(line),
        }),
        Some("doubao.header" | "doubao.evidence") => {}
        _ => events.push(
            Event::text(EventKind::Other, "Unsupported Doubao evidence", timestamp).at_line(line),
        ),
    }
}

impl Adapter for DoubaoWork {
    fn id(&self) -> &'static str {
        RUNTIME
    }
    fn cli(&self) -> &'static str {
        "doubao"
    }
    fn capability(&self) -> Capability {
        Capability::ImportOnly
    }
    fn format(&self) -> &'static str {
        RUNTIME
    }
    fn requires_turn_end(&self) -> bool {
        true
    }
    fn tail_is_complete(&self, events: &[&Event]) -> bool {
        events
            .iter()
            .rev()
            .find(|event| event.kind != EventKind::Other)
            .is_some_and(|event| event.kind == EventKind::TurnEnd)
    }
    fn sessions_for(&self, _repo: &Path) -> Result<Vec<SessionRef>> {
        Ok(vec![])
    }
    fn all_sessions(&self) -> Result<Vec<SessionRef>> {
        Ok(vec![])
    }
    fn resolve(&self, id: &str, _cwd: Option<&Path>) -> Option<PathBuf> {
        let path = bundle::carrier_path(id).ok()?;
        std::fs::symlink_metadata(&path)
            .ok()?
            .is_file()
            .then_some(path)
    }
    fn record_identity(&self, value: &Value) -> Option<(String, Option<String>)> {
        Some((value["session_id"].as_str()?.to_owned(), None))
    }
    fn record_group(&self, value: &Value) -> Option<String> {
        Some(value["session_id"].as_str()?.to_owned())
    }
    fn record_class(&self, value: &Value) -> RecordClass {
        match value["kind"].as_str() {
            Some("doubao.turn_end") => RecordClass::Metadata,
            Some(
                "doubao.message" | "doubao.tool_call" | "doubao.tool_result" | "doubao.header"
                | "doubao.evidence" | "doubao.api_message" | "doubao.api_notice",
            ) => RecordClass::Content,
            _ => RecordClass::Unknown,
        }
    }
    fn parse(&self, text: &str) -> Result<Session> {
        let values = records(text)?;
        let mut id = None;
        let mut events = Vec::new();
        for (line, value) in values.iter().enumerate() {
            let identity = value["session_id"]
                .as_str()
                .context("Doubao carrier has no identity")?;
            ensure!(
                id.is_none_or(|id| id == identity),
                "Doubao carrier mixes source identities"
            );
            id = Some(identity);
            project(value, line, &mut events);
        }
        Ok(Session {
            id: id.unwrap_or_default().into(),
            runtime: RUNTIME.into(),
            cwd: None,
            events,
        })
    }
    fn parse_at(&self, path: &Path) -> Result<Session> {
        if path.is_dir() {
            return self.parse(&load_bundle(path)?.raw);
        }
        let text = String::from_utf8(super::native_snapshot::read_file_bytes(
            path,
            super::native_snapshot::Limits::default(),
        )?)?;
        let session = self.parse(&text)?;
        bundle::verify_carrier(&text, &session.id)?;
        Ok(session)
    }
    fn read_native_bytes_at(&self, id: &str, path: &Path) -> Result<Vec<u8>> {
        let bytes = super::native_snapshot::read_file_bytes(
            path,
            super::native_snapshot::Limits::default(),
        )?;
        bundle::verify_carrier(std::str::from_utf8(&bytes)?, id)?;
        Ok(bytes)
    }
    fn tool_details(&self, raw: &str, session: &Session, include_output: bool) -> ToolDetails {
        let Ok(values) = records(raw) else {
            return ToolDetails::default();
        };
        let calls: Vec<_> = values
            .iter()
            .enumerate()
            .filter_map(|(line, value)| call(value, line))
            .collect();
        let outputs: Vec<_> = values.iter().filter_map(output).collect();
        message::details(session, &calls, &outputs, include_output)
    }
    fn line_details(&self, value: &Value) -> detail::LineDetails {
        let mut details = detail::LineDetails::default();
        if let Some(call) = call(value, 0) {
            details.tools.push(detail::EventDetail {
                input: Some(call.input),
                ..Default::default()
            });
        }
        if value["kind"] == "doubao.message" {
            for block in value["raw"]["content_block"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if !block["content"]["text_block"]["text"].is_string() {
                    details.opaque.push(detail::EventDetail {
                        reason: Some("unsupported_doubao_block"),
                        ..Default::default()
                    });
                }
            }
        }
        if value["kind"] == "doubao.api_notice" && api_notice(&value["raw"]).is_some() {
            details.opaque.push(detail::EventDetail {
                reason: Some("doubao_api_projection_loss"),
                ..Default::default()
            });
        }
        if value["kind"] == "doubao.api_message" {
            for block in value["raw"]["content"].as_array().into_iter().flatten() {
                if api_block_text(block).is_none() {
                    details.opaque.push(detail::EventDetail {
                        reason: Some("unsupported_doubao_api_block"),
                        ..Default::default()
                    });
                }
            }
        }
        details
    }
    fn render(&self, _session: &Session, _id: &str, _cwd: &Path) -> Result<String> {
        anyhow::bail!("Doubao Work is a source only; native restore is unsupported")
    }
    fn mint_id(&self) -> String {
        uuid::Uuid::now_v7().to_string()
    }
    fn install(&self, _content: &str, _id: &str, _cwd: &Path) -> Result<Installed> {
        anyhow::bail!("Doubao Work is a source only; native restore is unsupported")
    }
    fn available(&self) -> bool {
        false
    }
}
