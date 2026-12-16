//! API fields are mapped from retained responses without claiming native desktop coordinates.

use super::*;

pub(super) const FORMAT: &str = "agentgit-doubao-work-api-v1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiManifest {
    format: String,
    value_codec: String,
    producer_kind: String,
    application_version: String,
    observed_at: String,
    scope: Scope,
    files: Vec<Entry>,
    pages: Vec<ApiPage>,
    mapping: Mapping,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApiPage {
    file: String,
    turns_pointer: String,
    conversation_id_pointer: String,
    has_more_pointer: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mapping {
    turn_id: String,
    sequence: String,
    status: String,
    messages: Vec<MessageMapping>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageMapping {
    pointer: String,
    id: String,
    role: String,
    content: String,
    truncated: Option<String>,
    timestamp: Option<String>,
}

fn at<'a>(value: &'a Value, pointer: &str) -> Result<&'a Value> {
    ensure!(
        pointer.is_empty() || pointer.starts_with('/'),
        "Doubao API mapping must be a JSON Pointer"
    );
    value
        .pointer(pointer)
        .context("Doubao API mapping does not resolve")
}

fn string_at<'a>(value: &'a Value, pointer: &str) -> Result<&'a str> {
    at(value, pointer)?
        .as_str()
        .filter(|text| !text.is_empty())
        .context("Doubao API mapping requires a nonempty string")
}

fn sequence(value: &Value) -> Result<u128> {
    if let Some(number) = value.as_u64() {
        return Ok(number.into());
    }
    let text = value
        .as_str()
        .context("Doubao API sequence must be an integer or decimal string")?;
    ensure!(
        !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()),
        "invalid Doubao API sequence"
    );
    text.parse()
        .context("Doubao API sequence exceeds supported precision")
}

pub(super) fn load(
    root: &Path,
    manifest_bytes: Vec<u8>,
    manifest_value: Value,
) -> Result<Observation> {
    let manifest: ApiManifest = serde_json::from_value(manifest_value.clone())
        .map_err(|_| anyhow::anyhow!("unsupported Doubao API manifest schema"))?;
    ensure!(
        manifest.format == FORMAT
            && manifest.value_codec == "json"
            && manifest.producer_kind == "api_projection",
        "unsupported Doubao API format, codec or producer"
    );
    ensure!(
        manifest.scope.product == "doubao-work"
            && [
                &manifest.scope.source_instance,
                &manifest.scope.account_scope,
                &manifest.scope.conversation_id,
                &manifest.application_version,
                &manifest.observed_at
            ]
            .iter()
            .all(|value| !value.is_empty()),
        "Doubao API source provenance is incomplete"
    );
    ensure!(
        !manifest.files.is_empty()
            && manifest.files.len() <= 4096
            && !manifest.pages.is_empty()
            && manifest.pages.len() <= native_snapshot::MAX_NATIVE_RECORDS
            && !manifest.mapping.messages.is_empty()
            && manifest.mapping.messages.len() <= native_snapshot::MAX_NATIVE_RECORDS,
        "Doubao API inventory or mapping is missing or exceeds its budget"
    );
    let mut total = manifest_bytes.len();
    let mut files = BTreeMap::new();
    let mut responses = BTreeMap::new();
    let mut diagnostics = 0;
    for entry in &manifest.files {
        ensure!(
            ["api_response", "diagnostic"].contains(&entry.kind.as_str())
                && entry.owner_message_id.is_none()
                && entry.media_type.is_none()
                && entry.reference.is_none(),
            "unsupported Doubao API file claim"
        );
        ensure!(
            entry.path != "manifest.json" && !files.contains_key(&entry.path),
            "duplicate Doubao API file"
        );
        total = total
            .checked_add(entry.bytes)
            .context("Doubao API size overflow")?;
        ensure!(
            total <= native_snapshot::MAX_NATIVE_BYTES,
            "Doubao API bundle exceeds byte budget"
        );
        let bytes = read_entry(root, &entry.path, entry.bytes)?;
        ensure!(
            bytes.len() == entry.bytes && hash(&bytes) == entry.sha256,
            "Doubao API file size or digest mismatch"
        );
        if entry.kind == "api_response" {
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("invalid Doubao API response JSON"))?;
            responses.insert(entry.path.clone(), value);
        } else {
            diagnostics += 1;
        }
        files.insert(entry.path.clone(), bytes);
    }
    let mut seen_pages = BTreeSet::new();
    let mut seen_turns = BTreeSet::new();
    let mut seen_messages = BTreeSet::new();
    let mut turns = BTreeMap::new();
    let mut has_more = false;
    let mut message_count = 0;
    let mut truncated_count = 0;
    let mut unknown_blocks = 0;
    let mut unverified_truncation = false;
    for (page_index, page) in manifest.pages.iter().enumerate() {
        ensure!(
            seen_pages.insert((&page.file, &page.turns_pointer)),
            "duplicate Doubao API page"
        );
        let response = responses
            .get(&page.file)
            .context("Doubao API page has no response file")?;
        has_more = at(response, &page.has_more_pointer)?
            .as_bool()
            .context("Doubao API pagination flag is not boolean")?;
        ensure!(
            string_at(response, &page.conversation_id_pointer)? == manifest.scope.conversation_id,
            "Doubao API page scope mismatch"
        );
        ensure!(
            has_more || page_index + 1 == manifest.pages.len(),
            "Doubao API pages continue after exhaustion"
        );
        let page_turns = at(response, &page.turns_pointer)?
            .as_array()
            .context("Doubao API turns are not an array")?;
        for turn in page_turns {
            ensure!(
                seen_turns.len() < native_snapshot::MAX_NATIVE_RECORDS,
                "Doubao API turns exceed record budget"
            );
            let id = string_at(turn, &manifest.mapping.turn_id)?;
            ensure!(
                seen_turns.insert(id.to_owned()),
                "duplicate Doubao API turn identity"
            );
            let order = sequence(at(turn, &manifest.mapping.sequence)?)?;
            let status = string_at(turn, &manifest.mapping.status)?;
            let mut messages = Vec::new();
            let mut roles = BTreeSet::new();
            for mapping in &manifest.mapping.messages {
                let original = at(turn, &mapping.pointer)?;
                if original.is_null() {
                    continue;
                }
                let message_id = string_at(original, &mapping.id)?;
                ensure!(
                    seen_messages.insert(message_id.to_owned()),
                    "duplicate Doubao API message identity"
                );
                ensure!(
                    seen_messages.len() <= native_snapshot::MAX_NATIVE_RECORDS,
                    "Doubao API messages exceed record budget"
                );
                let role = string_at(original, &mapping.role)?;
                ensure!(
                    ["user", "assistant"].contains(&role) && roles.insert(role),
                    "unsupported or duplicate Doubao API role in turn"
                );
                let content = at(original, &mapping.content)?
                    .as_array()
                    .context("Doubao API message content is not an array")?;
                let truncated = match &mapping.truncated {
                    Some(pointer) => Some(
                        at(original, pointer)?
                            .as_bool()
                            .context("Doubao API truncation flag is not boolean")?,
                    ),
                    None => {
                        unverified_truncation = true;
                        None
                    }
                };
                truncated_count += usize::from(truncated == Some(true));
                unknown_blocks += content
                    .iter()
                    .filter(|block| super::super::api_block_text(block).is_none())
                    .count();
                let mut projected = json!({
                    "message_id":message_id, "conversation_id":manifest.scope.conversation_id,
                    "turn_id":id, "turn_sequence":order.to_string(), "turn_status":status,
                    "role":role, "content":content, "truncated":truncated,
                    "source_message":original
                });
                if let Some(pointer) = &mapping.timestamp {
                    projected["create_time"] = json!(string_at(original, pointer)?);
                }
                messages.push(projected);
                message_count += 1;
            }
            ensure!(
                roles.contains("user"),
                "Doubao API turn has no user message"
            );
            messages.sort_by_key(|message| usize::from(message["role"] == "assistant"));
            ensure!(
                turns.insert(order, (status.to_owned(), messages)).is_none(),
                "duplicate Doubao API turn sequence"
            );
        }
    }
    ensure!(
        responses
            .keys()
            .all(|path| manifest.pages.iter().any(|page| &page.file == path)),
        "unmapped Doubao API response file"
    );
    let last_order = turns.keys().next_back().copied();
    ensure!(
        turns
            .iter()
            .all(|(order, (status, messages))| Some(*order) == last_order
                || (status == "completed"
                    && messages
                        .iter()
                        .any(|message| message["role"] == "assistant"))),
        "Doubao API incomplete turn must be the tail"
    );
    let completed_turns = turns
        .values()
        .filter(|(status, messages)| {
            status == "completed" && messages.iter().any(|m| m["role"] == "assistant")
        })
        .count();
    let coverage = json!({
        "producer_kind":"api_projection", "api_window":if has_more {"partial"} else {"exhausted"},
        "main_pagination":"not_verified", "lazy_bodies":"not_verified", "history_completeness":"unverified",
        "body_truncation":if truncated_count > 0 {"truncated"} else if unverified_truncation {"not_verified"} else {"none_reported"},
        "trajectory":if diagnostics > 0 {"evidence_only"} else {"not_captured"},
        "resources":"not_captured", "threads":"not_captured", "uploaded_attachments":"not_captured", "environment":"not_captured",
        "messages":message_count, "completed_turns":completed_turns, "pending_turns":turns.len()-completed_turns,
        "tool_calls":0, "unassociated_evidence_files":diagnostics, "unsupported_blocks":unknown_blocks
    });
    let mut raw = String::new();
    append(
        &mut raw,
        &wrapper(
            "doubao.header",
            "pending",
            json!({"manifest":manifest_value,"coverage":coverage}),
        ),
    )?;
    for (path, bytes) in files {
        append(
            &mut raw,
            &wrapper(
                "doubao.evidence",
                "pending",
                json!({"path":path,"encoding":"base64","data":STANDARD.encode(bytes)}),
            ),
        )?;
    }
    let mut reasons = vec!["api_projection"];
    if diagnostics > 0 {
        reasons.push("unassociated_trajectory");
    }
    if has_more {
        reasons.push("partial_api_window");
    }
    if truncated_count > 0 {
        reasons.push("truncated_api_text");
    }
    if unverified_truncation {
        reasons.push("unverified_api_truncation");
    }
    let mut notices = Some(reasons);
    for (_, (status, messages)) in turns {
        let terminal = (status == "completed")
            .then(|| {
                messages
                    .iter()
                    .find(|m| m["role"] == "assistant")
                    .map(|m| m["message_id"].clone())
            })
            .flatten();
        for message in messages {
            let is_user = message["role"] == "user";
            append(&mut raw, &wrapper("doubao.api_message", "pending", message))?;
            if is_user && let Some(reasons) = notices.take() {
                for reason in reasons {
                    append(
                        &mut raw,
                        &wrapper("doubao.api_notice", "pending", json!({"reason":reason})),
                    )?;
                }
            }
        }
        if let Some(id) = terminal {
            append(
                &mut raw,
                &wrapper(
                    "doubao.turn_end",
                    "pending",
                    json!({"message_id":id,"completion_basis":"api_turn_status","status":status}),
                ),
            )?;
        }
    }
    finish(raw, coverage)
}
