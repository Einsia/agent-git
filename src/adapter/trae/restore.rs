//! Reconstruct completed conversation turns without replaying tool execution.

use super::{decode, remint, valid_id};
use crate::adapter::{EventKind, Session, ToolDetails};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::path::Path;

pub(super) fn render(
    session: &Session,
    id: &str,
    cwd: &Path,
    product: &str,
    details: &ToolDetails,
) -> Result<String> {
    details.ensure_image_target("trae")?;
    render_registered(
        session,
        id,
        cwd,
        product,
        details,
        &std::collections::BTreeMap::new(),
    )
}

pub(super) fn render_registered(
    session: &Session,
    id: &str,
    cwd: &Path,
    product: &str,
    details: &ToolDetails,
    registrations: &std::collections::BTreeMap<String, String>,
) -> Result<String> {
    details.validate_images()?;
    valid_id(id)?;
    ensure!(
        session.events.iter().all(|event| matches!(
            event.kind,
            EventKind::UserPrompt
                | EventKind::AssistantReply
                | EventKind::ToolUse
                | EventKind::FileEdit
                | EventKind::ToolResult
                | EventKind::TurnEnd
        )),
        "Trae restoration cannot discard interjections, media, reasoning or compaction records"
    );
    let mut records = vec![json!({"type":"trae_session","version":1,"runtime":product,
        "cwd":cwd.to_string_lossy(),"data":{"session_id":id,"session_title":"Imported AgentGit conversation",
        "session_type":"side_chat","agent_process_support":"v3","context":"{}","extra":"{}"}})];
    let starts: Vec<_> = session
        .events
        .iter()
        .enumerate()
        .filter(|(_, event)| event.kind == EventKind::UserPrompt)
        .map(|(n, _)| n)
        .collect();
    ensure!(
        starts.first() == Some(&0),
        "Trae restoration requires an initial user prompt"
    );
    for (turn_index, &start) in starts.iter().enumerate() {
        let end = starts
            .get(turn_index + 1)
            .copied()
            .unwrap_or(session.events.len());
        let user = &session.events[start];
        let prompt = user.text.as_deref().unwrap_or("");
        let ordered = details.images(start);
        ensure!(
            !prompt.is_empty() || !ordered.is_empty(),
            "Trae restoration requires user text or registered images"
        );
        let mut visible = Vec::new();
        let mut model = Vec::new();
        if ordered.is_empty() {
            visible.push(json!({"type":"text","text_content":prompt}));
            model.push(json!({"type":"text","text":prompt}));
        } else {
            for block in ordered {
                match block {
                    crate::adapter::UserContent::Text(text) => {
                        visible.push(json!({"type":"text","text_content":text}));
                        model.push(json!({"type":"text","text":text}));
                    }
                    crate::adapter::UserContent::Image(image) => {
                        let digest = super::media::validate_user(image)?;
                        let resource = registrations
                            .get(&digest)
                            .context("user image has not been registered in Trae")?;
                        super::media::registered_resource(resource)?;
                        visible.push(json!({"type":"image","image_id":resource,"source":super::media::source(image)?}));
                        model.push(json!({"type":"image_url","image_url":{"url":resource}}));
                    }
                }
            }
        }
        let ts = user
            .timestamp
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|time| time.timestamp())
            .unwrap_or(0);
        let user_id = remint(id, &format!("user:{turn_index}"));
        let assistant_id = remint(id, &format!("assistant:{turn_index}"));
        let task = remint(id, &format!("task:{turn_index}"));
        let run = remint(id, &format!("run:{turn_index}"));
        let turn = remint(id, &format!("turn:{turn_index}"));
        let mut push = |table: &str, data: Value| {
            records.push(json!({"type":"trae_record","table":table,"session_id":id,"visible":true,"data":data}));
        };
        push(
            "chat_message",
            json!({"session_id":id,"message_id":user_id,"message_index":turn_index*2,
            "message_type":"general","message_role":"user","reply_to_message_id":"",
            "user_message_context":"{}","created_at":ts,"updated_at":ts,"deleted_at":0,"is_archived":0}),
        );
        push(
            "chat_message_general",
            json!({"message_id":user_id,
            "content":serde_json::to_string(&visible)?,"created_at":ts,"deleted_at":0}),
        );
        let mut items = Vec::new();
        let mut history = vec![(
            "user_input".to_owned(),
            json!({"role":"user","content":model}),
        )];
        let mut supplied_outputs = std::collections::HashMap::<&str, usize>::new();
        for index in start + 1..end {
            if matches!(
                session.events[index].kind,
                EventKind::ToolUse | EventKind::FileEdit
            ) && !details.is_receipt(index)
                && let Some(output) = details.get(index).and_then(|d| d.output.as_deref())
            {
                *supplied_outputs.entry(output).or_default() += 1;
            }
        }
        for event in &session.events[start + 1..end] {
            if event.kind == EventKind::ToolResult {
                let count = event
                    .text
                    .as_deref()
                    .and_then(|text| supplied_outputs.get_mut(text))
                    .context("Trae restoration cannot discard an unpaired tool result")?;
                ensure!(
                    *count > 0,
                    "Trae restoration cannot discard duplicate tool results"
                );
                *count -= 1;
            }
        }
        let mut summary = String::new();
        for index in start + 1..end {
            let event = &session.events[index];
            let plan_id = remint(id, &format!("plan:{index}"));
            let mut plan = json!({"id":plan_id,"thought":"","reasoning_content":"",
                "agent_status":{"status":"completed","run_mode":"foreground"},"agent_run_id":run,
                "agent_id":"solo_agent","agent_display_name":"Builder","parent_agent_run_ids":[],
                "tool_call_info":{"id":"","name":"","params":{},"result":{},"meta":{}}});
            match event.kind {
                EventKind::AssistantReply => {
                    let text = event.text.as_deref().unwrap_or("");
                    if text.is_empty() {
                        continue;
                    }
                    summary = text.to_owned();
                    plan["thought"] = json!(text);
                    history.push((
                        "llm_default".into(),
                        json!({"role":"assistant","content":[{"type":"text","text":text}]}),
                    ));
                }
                EventKind::ToolUse | EventKind::FileEdit if !details.is_receipt(index) => {
                    let name = event
                        .tool
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .context("Trae tool restoration requires a tool name")?;
                    ensure!(
                        name != "finish",
                        "Trae reserves finish for its terminal assistant reply"
                    );
                    let detail = details
                        .get(index)
                        .context("Trae tool restoration requires source arguments")?;
                    let input = detail
                        .input
                        .as_ref()
                        .context("Trae tool restoration requires source arguments")?;
                    let call_id = remint(id, &format!("call:{index}"));
                    let output = detail
                        .output
                        .as_deref()
                        .unwrap_or(crate::domain::install::OPEN_CALL_PLACEHOLDER_OUTPUT);
                    let failed = detail.error || detail.output.is_none();
                    plan["tool_call_info"] = json!({"id":call_id,"name":name,"params":input,
                        "result":{"status":if failed {"failed"}else{"success"},
                            "error_message":if failed {output}else{""},"data":{"stdout":output}},
                        "meta":{"llm_toolcall_id":call_id},
                        "already_emitted_generating_event":true,"already_emitted_run_event":true});
                    history.push((
                        "llm_default".into(),
                        json!({"role":"assistant","content":[],
                        "tool_calls":[{"index":0,"id":call_id,"type":"function",
                            "function_call":{"name":name,"arguments":input.to_string()}}]}),
                    ));
                    history.push((
                        name.into(),
                        json!({"role":"tool","name":name,"tool_call_id":call_id,
                        "content":[{"type":"text","text":output}]}),
                    ));
                }
                EventKind::ToolResult
                | EventKind::TurnEnd
                | EventKind::FileEdit
                | EventKind::ToolUse => continue,
                _ => unreachable!("validated restore event"),
            }
            items.push(json!({"id":plan_id,"type":"plan_item","plan_item":plan}));
        }
        if items.is_empty() {
            push(
                "agent_run",
                json!({"session_id":id,"agent_run_id":run,"agent_id":"solo_agent","created_at":ts}),
            );
            push(
                "history_v2",
                json!({"session_id":id,"history_v2_id":remint(id,&format!("history:{turn_index}:0")),
                "message_id":user_id,"agent_run_id":run,"messages":json!({"raw_messages":[history[0].1],"mode":null,
                    "important_user_message_prompt_section":null}).to_string(),"token_usage":0,"created_at":ts,
                "deleted_at":0,"agent_type":"solo_agent","content_source":"user_input"}),
            );
            continue;
        }
        push(
            "chat_message",
            json!({"session_id":id,"message_id":assistant_id,"message_index":turn_index*2+1,
            "message_type":"task","message_role":"assistant","reply_to_message_id":user_id,
            "user_message_context":"{}","created_at":ts,"updated_at":ts,"deleted_at":0,"is_archived":0}),
        );
        push(
            "chat_message_task",
            json!({"message_id":assistant_id,"task_id":task,"summary":summary,
            "content":json!({"task_id":task,"messages":items}).to_string(),"created_at":ts,"deleted_at":0}),
        );
        push(
            "task",
            json!({"session_id":id,"task_id":task,"message_id":assistant_id,
            "status":"completed","summary":summary,"messages":serde_json::to_string(&items)?,"created_at":ts}),
        );
        push(
            "agent_run",
            json!({"session_id":id,"agent_run_id":run,"agent_id":"solo_agent","created_at":ts}),
        );
        push(
            "chat_requirement",
            json!({"requirement_id":turn,"content":prompt,"created_at":ts,"deleted_at":0}),
        );
        let context = json!({"references":[],"render_context":{},"render_variables":{},
            "chat_start_time":ts.saturating_mul(1000),"chat_end_time":ts.saturating_mul(1000),
            "persist_user_message_context":{"query":prompt}});
        push(
            "chat_turn",
            json!({"session_id":id,"turn_id":turn,"reply_to_message_id":user_id,
            "response_message_id":assistant_id,"requirement_id":turn,"rewritten_user_message":prompt,
            "turn_status":"completed","context":context.to_string(),"additional_context":"{}",
            "error_message":"","agent_type":"solo_agent","created_at":ts,"deleted_at":0}),
        );
        for (n, (source, message)) in history.into_iter().enumerate() {
            push(
                "history_v2",
                json!({"session_id":id,"history_v2_id":remint(id,&format!("history:{turn_index}:{n}")),
                "message_id":assistant_id,"agent_run_id":run,"messages":json!({"raw_messages":[message],"mode":null,
                    "important_user_message_prompt_section":null}).to_string(),"token_usage":0,"created_at":ts,
                "deleted_at":0,"agent_type":"solo_agent","content_source":source}),
            );
        }
    }
    Ok(records
        .into_iter()
        .map(|value| format!("{value}\n"))
        .collect())
}

pub(super) fn output_text(result: &Value) -> String {
    if let Some(text) = result.as_str() {
        return text.into();
    }
    if let Some(output) = result["data"]["stdout"].as_str()
        && result.as_object().is_some_and(|m| {
            m.keys()
                .all(|k| matches!(k.as_str(), "status" | "error_message" | "data"))
        })
        && result["data"].as_object().is_some_and(|m| m.len() == 1)
        && result["error_message"]
            .as_str()
            .is_none_or(|error| error.is_empty() || error == output)
    {
        return output.into();
    }
    result.to_string()
}

pub(super) fn failed(result: &Value) -> bool {
    result["success"] == false || result["is_error"] == true || result["status"] == "failed"
}

pub(super) fn validate_model_call(value: &Value) -> Result<()> {
    let map = value
        .as_object()
        .context("invalid Trae model function call")?;
    ensure!(
        map.keys()
            .all(|key| matches!(key.as_str(), "name" | "arguments")),
        "unsupported Trae model function call fields"
    );
    ensure!(
        value["name"].as_str().is_some_and(|s| !s.is_empty()),
        "missing Trae model function name"
    );
    let arguments = value
        .get("arguments")
        .context("missing Trae model function arguments")?;
    let _ = decode(arguments)?;
    Ok(())
}

pub(super) fn validate_tool_history(records: &[Value]) -> Result<()> {
    let mut calls = std::collections::HashMap::new();
    let mut outputs = std::collections::HashMap::new();
    for record in records.iter().filter(|r| r["table"] == "history_v2") {
        let body = decode(&record["data"]["messages"])?;
        for message in body["raw_messages"].as_array().into_iter().flatten() {
            let owner = || -> Result<(String, String)> {
                Ok((
                    record["data"]["message_id"]
                        .as_str()
                        .context("missing model message owner")?
                        .into(),
                    record["data"]["agent_run_id"]
                        .as_str()
                        .context("missing model run owner")?
                        .into(),
                ))
            };
            for call in message["tool_calls"].as_array().into_iter().flatten() {
                let id = call["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("missing model tool call ID")?;
                ensure!(
                    message["role"] == "assistant" && call["type"] == "function",
                    "unsupported model tool call"
                );
                validate_model_call(&call["function_call"])?;
                let name = call["function_call"]["name"].as_str().unwrap();
                ensure!(
                    calls
                        .insert(id.to_owned(), (name.to_owned(), owner()?))
                        .is_none(),
                    "duplicate model tool call ID"
                );
            }
            if message["role"] == "tool" {
                let id = message["tool_call_id"]
                    .as_str()
                    .context("missing model tool result ID")?;
                ensure!(
                    outputs.insert(id.to_owned(), owner()?).is_none(),
                    "duplicate model tool result ID"
                );
            }
        }
    }
    ensure!(
        calls.len() == outputs.len()
            && outputs.iter().all(|(id, owner)| calls
                .get(id)
                .is_some_and(|(_, call_owner)| call_owner == owner)),
        "Trae restoration requires paired model tool results"
    );
    if !calls.is_empty() {
        for record in records {
            let status = match record["table"].as_str() {
                Some("task") => Some(&record["data"]["status"]),
                Some("chat_turn") => Some(&record["data"]["turn_status"]),
                _ => None,
            };
            if let Some(status) = status {
                ensure!(
                    matches!(status.as_str(), Some("completed" | "failed" | "canceled")),
                    "Trae restoration cannot resume an in-progress tool task"
                );
            }
        }
    }
    for record in records.iter().filter(|r| r["table"] == "chat_message_task") {
        let body = decode(&record["data"]["content"])?;
        for item in body["messages"].as_array().into_iter().flatten() {
            let tool = &item["plan_item"]["tool_call_info"];
            if let Some(name) = tool["name"]
                .as_str()
                .filter(|s| !s.is_empty() && *s != "finish")
            {
                let id = tool["meta"]["llm_toolcall_id"]
                    .as_str()
                    .or_else(|| tool["id"].as_str())
                    .context("missing tool history ID")?;
                ensure!(
                    calls
                        .get(id)
                        .is_some_and(|(n, (message, _))| n == name
                            && record["data"]["message_id"] == *message),
                    "Trae visible tool has no matching model history"
                );
            }
        }
    }
    Ok(())
}

pub(super) fn validate_image_history(records: &[Value]) -> Result<()> {
    let mut visible = std::collections::BTreeMap::<String, Vec<String>>::new();
    let turns: std::collections::BTreeMap<String, String> = records
        .iter()
        .filter(|r| r["table"] == "chat_turn")
        .filter_map(|r| {
            Some((
                r["data"]["response_message_id"].as_str()?.into(),
                r["data"]["reply_to_message_id"].as_str()?.into(),
            ))
        })
        .collect();
    for row in records
        .iter()
        .filter(|r| r["table"] == "chat_message_general")
    {
        let body = decode(&row["data"]["content"])?;
        for image in body
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "image")
        {
            super::media::image(image)?;
            let id = image["image_id"]
                .as_str()
                .context("missing native image resource")?;
            super::media::registered_resource(id)?;
            visible
                .entry(
                    row["data"]["message_id"]
                        .as_str()
                        .context("missing image owner")?
                        .into(),
                )
                .or_default()
                .push(id.into());
        }
    }
    let mut model = std::collections::BTreeMap::<String, Vec<String>>::new();
    for row in records.iter().filter(|r| r["table"] == "history_v2") {
        let body = decode(&row["data"]["messages"])?;
        for message in body["raw_messages"].as_array().into_iter().flatten() {
            for image in message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|b| b["type"] == "image_url")
            {
                ensure!(
                    message["role"] == "user" && row["data"]["content_source"] == "user_input",
                    "model image must belong to user history"
                );
                let message_id = row["data"]["message_id"]
                    .as_str()
                    .context("missing model image owner")?;
                let user = turns
                    .get(message_id)
                    .map(String::as_str)
                    .unwrap_or(message_id);
                let id = image["image_url"]["url"]
                    .as_str()
                    .context("missing model image resource")?;
                super::media::registered_resource(id)?;
                model.entry(user.into()).or_default().push(id.into());
            }
        }
    }
    ensure!(
        visible == model,
        "native user images and model image history differ"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{Adapter, Event, ToolDetail};
    const ID: &str = "0123456789abcdef01234567";

    #[test]
    fn tool_results_keep_pairing_arguments_and_failure_boundaries_across_runtimes() {
        let mut events = vec![Event::text(
            EventKind::UserPrompt,
            "Inspect the test outputs",
            None,
        )];
        let mut details = ToolDetails::default();
        for (name, output, failed) in [
            ("Shell", Some("OK"), false),
            ("Read", Some(""), false),
            ("Search", Some("not found"), true),
            ("Wait", None, false),
        ] {
            let index = events.len();
            let mut call = Event::text(EventKind::ToolUse, "", None);
            call.tool = Some(name.into());
            events.push(call);
            if let Some(output) = output {
                events.push(Event::text(EventKind::ToolResult, output, None));
            }
            details.insert(
                index,
                ToolDetail {
                    input: Some(json!({"file_path":"/fixture/file","session_id":ID})),
                    output: output.map(str::to_owned),
                    error: failed,
                },
            );
        }
        events.push(Event::text(EventKind::AssistantReply, "Done", None));
        let session = Session {
            id: "source".into(),
            runtime: "pi".into(),
            cwd: None,
            events,
        };
        for adapter in [
            &super::super::Trae as &dyn Adapter,
            &super::super::TraeCn as &dyn Adapter,
        ] {
            let raw = adapter
                .render_with(&session, ID, Path::new("/fixture"), &details)
                .unwrap();
            let records: Vec<Value> = raw
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            validate_tool_history(&records).unwrap();
            let mut wrong_owner = records.clone();
            let result = wrong_owner
                .iter_mut()
                .find(|r| {
                    r["table"] == "history_v2"
                        && decode(&r["data"]["messages"]).unwrap()["raw_messages"][0]["role"]
                            == "tool"
                })
                .unwrap();
            result["data"]["agent_run_id"] = json!("ffffffffffffffffffffffff");
            assert!(validate_tool_history(&wrong_owner).is_err());
            let mut running = records.clone();
            running.iter_mut().find(|r| r["table"] == "task").unwrap()["data"]["status"] =
                json!("running");
            assert!(validate_tool_history(&running).is_err());
            assert_eq!(
                records.iter().filter(|r| r["table"] == "chat_turn").count(),
                1
            );
            let localized = adapter
                .localize(&raw, "abcdef0123456789abcdef01", Path::new("/fixture"))
                .unwrap();
            let parsed = adapter.parse(&localized).unwrap();
            let actual = adapter.tool_details(&localized, &parsed, true);
            let values: Vec<_> = parsed
                .events
                .iter()
                .enumerate()
                .filter(|(_, e)| matches!(e.kind, EventKind::ToolUse | EventKind::FileEdit))
                .map(|(i, _)| actual.get(i).unwrap())
                .collect();
            assert_eq!(values.len(), 4);
            assert!(
                values
                    .iter()
                    .all(|d| d.input.as_ref().unwrap()["session_id"] == ID)
            );
            assert_eq!(values[0].output.as_deref(), Some("OK"));
            assert_eq!(values[1].output.as_deref(), Some(""));
            assert!(!values[1].error);
            assert_eq!(values[2].output.as_deref(), Some("not found"));
            assert!(values[2].error);
            assert_eq!(
                values[3].output.as_deref(),
                Some(crate::domain::install::OPEN_CALL_PLACEHOLDER_OUTPUT)
            );
            assert!(values[3].error);
            let pi = crate::adapter::pi::Pi
                .render_with(&parsed, "pi-restored-tools", Path::new("/fixture"), &actual)
                .unwrap();
            for line in pi.lines() {
                let row: Value = serde_json::from_str(line).unwrap();
                if row["message"]["role"] == "assistant" {
                    assert_eq!(row["message"]["usage"]["totalTokens"], 0);
                }
            }
            let pi_session = crate::adapter::pi::Pi.parse(&pi).unwrap();
            assert_eq!(pi_session.counts().tools, 4);
            assert_eq!(pi_session.counts().prompts, 1);
        }
    }

    #[test]
    fn orphan_result_is_not_silently_discarded() {
        let session = Session {
            id: "source".into(),
            runtime: "pi".into(),
            cwd: None,
            events: vec![
                Event::text(EventKind::UserPrompt, "Inspect", None),
                Event::text(EventKind::ToolResult, "unpaired output", None),
            ],
        };
        assert!(
            render(
                &session,
                ID,
                Path::new("/fixture"),
                "trae",
                &ToolDetails::default()
            )
            .is_err()
        );
    }
    #[test]
    fn structured_result_diagnostics_are_not_truncated_to_stdout() {
        let result = json!({"status":"failed","error_message":"permission denied",
            "data":{"stdout":"","stderr":"details"}});
        assert_eq!(output_text(&result), result.to_string());
        assert!(failed(&result));
        let plain = json!({"status":"failed","error_message":"denied","data":{"stdout":"denied"}});
        assert_eq!(output_text(&plain), "denied");
    }
    #[test]
    fn pi_user_images_require_registration_and_keep_visible_model_pairing() {
        let data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
        let raw=[json!({"type":"session","version":3,"id":"pi-image","cwd":"/fixture"}),
            json!({"type":"message","id":"u","parentId":null,"message":{"role":"user","content":[
                {"type":"text","text":"before"},{"type":"image","mimeType":"image/png","data":data},{"type":"text","text":"after"}]}}),
            json!({"type":"message","id":"a","parentId":"u","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"recorded"}]}})]
            .iter().map(|r|format!("{r}\n")).collect::<String>();
        let pi = crate::adapter::pi::Pi;
        let session = pi.parse(&raw).unwrap();
        let details = pi.tool_details(&raw, &session, true);
        assert!(render(&session, ID, Path::new("/fixture"), "trae", &details).is_err());
        assert!(
            render_registered(
                &session,
                ID,
                Path::new("/fixture"),
                "trae",
                &details,
                &Default::default()
            )
            .is_err()
        );
        let image = crate::adapter::UserImage {
            mime_type: "image/png".into(),
            data: data.into(),
        };
        let digest = super::super::media::validate_user(&image).unwrap();
        let mapping = std::collections::BTreeMap::from([(
            digest,
            "bucket/i18n/account/image/content_png_1x1".into(),
        )]);
        let restored = render_registered(
            &session,
            ID,
            Path::new("/fixture"),
            "trae",
            &details,
            &mapping,
        )
        .unwrap();
        assert!(
            super::super::Trae
                .install(&restored, ID, Path::new("/fixture"))
                .is_err()
        );
        let localized = super::super::Trae
            .localize(&restored, "abcdef0123456789abcdef01", Path::new("/fixture"))
            .unwrap();
        let mut records: Vec<Value> = localized
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        validate_image_history(&records).unwrap();
        let parsed = super::super::Trae.parse(&localized).unwrap();
        let details = super::super::Trae.tool_details(&localized, &parsed, true);
        assert_eq!(details.images(0).len(), 3);
        let history = records
            .iter_mut()
            .find(|r| r["table"] == "history_v2" && r["data"]["content_source"] == "user_input")
            .unwrap();
        let mut body = decode(&history["data"]["messages"]).unwrap();
        body["raw_messages"][0]["content"][1]["image_url"]["url"] =
            json!("bucket/i18n/account/image/different_png_1x1");
        history["data"]["messages"] = json!(body.to_string());
        assert!(validate_image_history(&records).is_err());
        let image_only = raw
            .replace("{\"text\":\"before\",\"type\":\"text\"},", "")
            .replace(",{\"text\":\"after\",\"type\":\"text\"}", "");
        let session = pi.parse(&image_only).unwrap();
        let details = pi.tool_details(&image_only, &session, true);
        assert_eq!(session.counts().prompts, 1);
        render_registered(
            &session,
            ID,
            Path::new("/fixture"),
            "trae-cn",
            &details,
            &mapping,
        )
        .unwrap();
    }
}
