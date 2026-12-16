use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};

fn scope() -> Value {
    json!({"product":"doubao-work", "source_instance":"synthetic-desktop", "account_scope":"synthetic-account", "conversation_id":"synthetic-conversation"})
}

fn message(id: &str, index: &str, role: u8, text: &str) -> Value {
    json!({"conversation_id":"synthetic-conversation", "message_id":id, "index_in_conv":index, "user_type":role, "is_finish":true,
        "content_block":[{"block_type":10000,"content":{"text_block":{"text":text}},"is_finish":true}], "resource_refs":["synthetic:artifact"], "ext":{"private":"PRIVATE-NATIVE-EXT"}})
}

pub(crate) fn fixture(root: &Path) -> Value {
    let user = message("u", "9007199254740993", 1, "Read the synthetic artifact.");
    let mut assistant = message("a", "9007199254740994", 2, "The artifact is ready.");
    assistant["lazy"] = json!(true);
    let history = json!({"scope":scope(), "messages":[user,assistant.clone()],
        "pages":[{"cursor":"start", "next_cursor":null,"has_more":false,"message_ids":["u","a"],"raw":{"synthetic":true}}],
        "resolved_bodies":[{"message_id":"a","conversation_id":"synthetic-conversation","completed":true,"raw":assistant}],
        "terminal_message_ids":["a"]});
    let trajectory = json!({"scope":scope(),"agent_id":"synthetic-agent","records":[
        {"kind":"doubao.tool_call","conversation_id":"synthetic-conversation","message_id":"a","call_id":"read-call","name":"Read","input":{"path":"artifact.txt","aws_access_key_id":"AKIA4X7QZ2M5RT6VW3JH"},"native":{"private":"PRIVATE-TOOL-CONTEXT"}},
        {"kind":"doubao.tool_result","conversation_id":"synthetic-conversation","message_id":"a","call_id":"read-call","output":"Synthetic file body","error":false}
    ]});
    std::fs::write(
        root.join("history.json"),
        serde_json::to_vec(&history).unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.join("trajectory.json"),
        serde_json::to_vec(&trajectory).unwrap(),
    )
    .unwrap();
    std::fs::write(root.join("artifact.txt"), b"Synthetic file body").unwrap();
    let mut manifest = json!({"format":"agentgit-doubao-work-v1","value_codec":"json","application_version":"synthetic-1","observed_at":"2026-01-01T00:00:00Z","scope":scope(),
        "coverage":{"main_pagination":"complete","lazy_bodies":"complete","trajectory":"included","resources":"included","threads":"not_captured","uploaded_attachments":"not_captured","environment":"not_captured"},
        "files":[{"path":"history.json","kind":"history"},{"path":"trajectory.json","kind":"trajectory"},{"path":"artifact.txt","kind":"resource","owner_message_id":"a","media_type":"text/plain","reference":"synthetic:artifact"}]});
    refresh(root, &mut manifest);
    manifest
}

fn refresh(root: &Path, manifest: &mut Value) {
    for entry in manifest["files"].as_array_mut().unwrap() {
        let bytes = std::fs::read(root.join(entry["path"].as_str().unwrap())).unwrap();
        entry["bytes"] = json!(bytes.len());
        entry["sha256"] = json!(format!("{:x}", Sha256::digest(bytes)));
    }
    std::fs::write(
        root.join("manifest.json"),
        serde_json::to_vec(manifest).unwrap(),
    )
    .unwrap();
}

fn edit_history(root: &Path, manifest: &mut Value, edit: impl FnOnce(&mut Value)) {
    let mut history: Value =
        serde_json::from_slice(&std::fs::read(root.join("history.json")).unwrap()).unwrap();
    edit(&mut history);
    std::fs::write(
        root.join("history.json"),
        serde_json::to_vec(&history).unwrap(),
    )
    .unwrap();
    refresh(root, manifest);
}

/// One saved observation must retain tools/resources while conversion uses readable context.
#[test]
fn doubao_bundle_round_trip_details_publication_and_conversion() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("docs/mechanism-probing/samples/doubao/offline-v1");
    assert_eq!(load_bundle(&example).unwrap().coverage["tool_calls"], 1);
    let source = tempfile::tempdir().unwrap();
    fixture(source.path());
    let original = std::fs::read(source.path().join("history.json")).unwrap();
    let observation = load_bundle(source.path()).unwrap();
    assert_eq!(observation.raw, load_bundle(source.path()).unwrap().raw);
    let carrier = tempfile::tempdir().unwrap();
    let path = carrier.path().join("observation.jsonl");
    observation.materialize_at(&path).unwrap();
    observation.materialize_at(&path).unwrap();
    let session = DoubaoWork.parse_at(&path).unwrap();
    assert_eq!(
        crate::adapter::infer_runtime(&observation.raw),
        Some("doubao-work")
    );
    assert_eq!(session.id, observation.id);
    assert!(session.cwd.is_none());
    assert_eq!(session.counts().prompts, 1);
    assert_eq!(session.counts().replies, 1);
    assert_eq!(session.counts().tools, 1);
    assert_eq!(session.counts().outputs, 1);
    assert_eq!(session.events.last().unwrap().kind, EventKind::TurnEnd);
    let tool_index = session
        .events
        .iter()
        .position(|event| event.kind == EventKind::ToolUse)
        .unwrap();
    let details = DoubaoWork.tool_details(&observation.raw, &session, true);
    assert_eq!(
        details.get(tool_index).unwrap().input.as_ref().unwrap()["path"],
        "artifact.txt"
    );
    assert_eq!(
        details.get(tool_index).unwrap().output.as_deref(),
        Some("Synthetic file body")
    );
    assert_eq!(
        DoubaoWork.event_details(&observation.raw, &session)[tool_index]
            .as_ref()
            .unwrap()
            .input
            .as_ref()
            .unwrap()["path"],
        "artifact.txt"
    );
    let evidence: Vec<Value> = observation
        .raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let resource = evidence
        .iter()
        .find(|record| record["raw"]["path"] == "artifact.txt")
        .unwrap();
    assert_eq!(
        STANDARD
            .decode(resource["raw"]["data"].as_str().unwrap())
            .unwrap(),
        b"Synthetic file body"
    );
    let public: Vec<Value> = evidence.iter().filter_map(published_record).collect();
    let serialized = serde_json::to_string(&public).unwrap();
    assert!(!serialized.contains("PRIVATE-"));
    assert!(!serialized.contains("base64"));
    assert!(serialized.contains("Synthetic file body"));
    for record in &public {
        assert_eq!(published_record(record).as_ref(), Some(record));
    }
    let target = crate::adapter::get("claude-code").unwrap();
    let converted = target
        .render_with(
            &session,
            "converted",
            crate::adapter::test_workspace(),
            &details,
        )
        .unwrap();
    assert!(converted.contains("Read the synthetic artifact."));
    assert!(converted.contains("artifact.txt"));
    assert!(converted.contains("Synthetic file body"));
    assert_eq!(
        std::fs::read(source.path().join("history.json")).unwrap(),
        original
    );
    assert_eq!(observation.coverage["resource_files"], 1);
    let corrupted = observation
        .raw
        .replace("The artifact is ready.", "Altered observation.");
    std::fs::write(&path, corrupted).unwrap();
    assert!(
        DoubaoWork
            .read_native_bytes_at(&observation.id, &path)
            .is_err()
    );
    assert!(!DoubaoWork.installable());
    assert!(DoubaoWork.install("", "x", source.path()).is_err());
}

/// Rehashed inputs still need matching ownership, pagination, lazy and resource evidence.
#[test]
fn doubao_bundle_rejects_incomplete_or_conflicting_evidence() {
    for boundary in [
        "pagination",
        "lazy",
        "scope",
        "order",
        "resource_owner",
        "resource_reference",
        "resource_type",
        "unknown_kind",
        "duplicate",
        "budget",
        "traversal",
        "hash",
    ] {
        let source = tempfile::tempdir().unwrap();
        let mut manifest = fixture(source.path());
        match boundary {
            "pagination" => edit_history(source.path(), &mut manifest, |history| {
                history["pages"][0]["has_more"] = json!(true)
            }),
            "lazy" => edit_history(source.path(), &mut manifest, |history| {
                history["resolved_bodies"][0]["completed"] = json!(false)
            }),
            "scope" => edit_history(source.path(), &mut manifest, |history| {
                history["messages"][0]["conversation_id"] = json!("other")
            }),
            "order" => edit_history(source.path(), &mut manifest, |history| {
                history["messages"][1]["index_in_conv"] = json!("9007199254740993")
            }),
            "resource_owner" => {
                manifest["files"][2]["owner_message_id"] = json!("other");
                refresh(source.path(), &mut manifest);
            }
            "resource_reference" => {
                manifest["files"][2]["reference"] = json!("synthetic-conversation");
                refresh(source.path(), &mut manifest);
            }
            "resource_type" => {
                manifest["files"][2]["media_type"] = json!("image/png");
                refresh(source.path(), &mut manifest);
            }
            "unknown_kind" => {
                manifest["files"][2]["kind"] = json!("executable");
                refresh(source.path(), &mut manifest);
            }
            "duplicate" => {
                let entry = manifest["files"][0].clone();
                manifest["files"].as_array_mut().unwrap().push(entry);
                refresh(source.path(), &mut manifest);
            }
            "budget" => {
                manifest["files"][0]["bytes"] = json!(usize::MAX);
                std::fs::write(
                    source.path().join("manifest.json"),
                    serde_json::to_vec(&manifest).unwrap(),
                )
                .unwrap();
            }
            "traversal" => {
                manifest["files"][0]["path"] = json!("../history.json");
                std::fs::write(
                    source.path().join("manifest.json"),
                    serde_json::to_vec(&manifest).unwrap(),
                )
                .unwrap();
            }
            "hash" => std::fs::write(source.path().join("artifact.txt"), b"tampered").unwrap(),
            _ => unreachable!(),
        }
        assert!(load_bundle(source.path()).is_err(), "accepted {boundary}");
    }
}

/// Independent observations must not collide or silently fabricate missing tool output.
#[test]
fn doubao_observations_are_scoped_and_optional_evidence_is_honest() {
    let source = tempfile::tempdir().unwrap();
    let mut manifest = fixture(source.path());
    let first = load_bundle(source.path()).unwrap();
    let mut trajectory: Value =
        serde_json::from_slice(&std::fs::read(source.path().join("trajectory.json")).unwrap())
            .unwrap();
    trajectory["records"].as_array_mut().unwrap().pop();
    std::fs::write(
        source.path().join("trajectory.json"),
        serde_json::to_vec(&trajectory).unwrap(),
    )
    .unwrap();
    refresh(source.path(), &mut manifest);
    let missing = load_bundle(source.path()).unwrap();
    assert_ne!(first.id, missing.id);
    assert_eq!(missing.coverage["missing_tool_outputs"], 1);
    let session = DoubaoWork.parse(&missing.raw).unwrap();
    let index = session
        .events
        .iter()
        .position(|event| event.kind == EventKind::ToolUse)
        .unwrap();
    assert!(
        DoubaoWork
            .tool_details(&missing.raw, &session, true)
            .get(index)
            .unwrap()
            .output
            .is_none()
    );
    manifest["scope"]["account_scope"] = json!("other-account");
    edit_history(source.path(), &mut manifest, |history| {
        history["scope"]["account_scope"] = json!("other-account")
    });
    assert!(load_bundle(source.path()).is_err());
    manifest["files"]
        .as_array_mut()
        .unwrap()
        .retain(|entry| entry["kind"] == "history");
    manifest["coverage"]["trajectory"] = json!("absent");
    manifest["coverage"]["resources"] = json!("not_captured");
    refresh(source.path(), &mut manifest);
    let other_account = load_bundle(source.path()).unwrap();
    assert_ne!(first.id, other_account.id);
    assert_eq!(other_account.coverage["trajectory"], "absent");
}

#[cfg(unix)]
#[test]
fn doubao_bundle_refuses_resource_and_parent_symlinks() {
    use std::os::unix::fs::symlink;
    let source = tempfile::tempdir().unwrap();
    let mut manifest = fixture(source.path());
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("artifact.txt"), b"Synthetic file body").unwrap();
    std::fs::remove_file(source.path().join("artifact.txt")).unwrap();
    symlink(
        outside.path().join("artifact.txt"),
        source.path().join("artifact.txt"),
    )
    .unwrap();
    assert!(load_bundle(source.path()).is_err());
    std::fs::remove_file(source.path().join("artifact.txt")).unwrap();
    symlink(outside.path(), source.path().join("linked")).unwrap();
    manifest["files"][2]["path"] = json!("linked/artifact.txt");
    refresh(source.path(), &mut manifest);
    assert!(load_bundle(source.path()).is_err());
}

pub(crate) fn api_fixture(root: &Path) -> Value {
    let example =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/mechanism-probing/samples/doubao/api-v1");
    for name in ["manifest.json", "response.json", "trajectory.jsonl"] {
        std::fs::copy(example.join(name), root.join(name)).unwrap();
    }
    serde_json::from_slice(&std::fs::read(root.join("manifest.json")).unwrap()).unwrap()
}

/// API text can convert while unfinished tails and unowned tools retain their evidence boundaries.
#[test]
fn doubao_api_projection_preserves_source_and_exposes_conversion_losses() {
    let source = tempfile::tempdir().unwrap();
    let mut manifest = api_fixture(source.path());
    let original = std::fs::read(source.path().join("response.json")).unwrap();
    let observation = load_bundle(source.path()).unwrap();
    assert_eq!(load_bundle(source.path()).unwrap().raw, observation.raw);
    assert_eq!(observation.coverage["producer_kind"], "api_projection");
    assert_eq!(observation.coverage["api_window"], "exhausted");
    assert_eq!(observation.coverage["main_pagination"], "not_verified");
    assert_eq!(observation.coverage["history_completeness"], "unverified");
    assert_eq!(observation.coverage["completed_turns"], 1);
    assert_eq!(observation.coverage["pending_turns"], 1);
    assert_eq!(observation.coverage["unsupported_blocks"], 1);
    assert_eq!(observation.coverage["trajectory"], "evidence_only");
    let session = DoubaoWork.parse(&observation.raw).unwrap();
    assert_eq!(session.counts().prompts, 2);
    assert_eq!(session.counts().tools, 0);
    assert_eq!(session.counts().outputs, 0);
    assert_eq!(
        session
            .events
            .iter()
            .filter(|event| event.kind == EventKind::TurnEnd)
            .count(),
        1
    );
    assert_eq!(
        session.events.first().unwrap().text.as_deref(),
        Some("Keep the synthetic setting enabled.")
    );
    assert_ne!(session.events.last().unwrap().kind, EventKind::TurnEnd);
    let details = DoubaoWork.event_details(&observation.raw, &session);
    assert!(
        details
            .iter()
            .flatten()
            .any(|detail| detail.reason == Some("doubao_api_projection_loss"))
    );
    assert!(
        details
            .iter()
            .flatten()
            .any(|detail| detail.reason == Some("unsupported_doubao_api_block"))
    );
    let records = records(&observation.raw).unwrap();
    let source_record = records
        .iter()
        .find(|record| record["raw"]["path"] == "response.json")
        .unwrap();
    assert_eq!(
        STANDARD
            .decode(source_record["raw"]["data"].as_str().unwrap())
            .unwrap(),
        original
    );
    for record in records
        .iter()
        .filter(|record| record["kind"] == "doubao.api_message")
    {
        assert!(record["raw"].get("index_in_conv").is_none());
        assert!(record["raw"].get("is_finish").is_none());
    }
    let public: Vec<_> = records.iter().filter_map(published_record).collect();
    let serialized = serde_json::to_string(&public).unwrap();
    assert!(!serialized.contains("PRIVATE-"));
    assert!(!serialized.contains("source_message"));
    assert!(!serialized.contains("synthetic:image"));
    assert!(serialized.contains("api_projection"));
    for record in public {
        assert_eq!(published_record(&record), Some(record));
    }
    let codex = crate::adapter::get("codex")
        .unwrap()
        .render_with(
            &session,
            "converted",
            source.path(),
            &ToolDetails::default(),
        )
        .unwrap();
    assert!(codex.contains("Keep the synthetic setting enabled."));
    assert!(codex.contains("Pending synthetic request."));
    assert!(!codex.contains("function_call"));
    assert!(!codex.contains("PRIVATE-"));
    let mut response: Value = serde_json::from_slice(&original).unwrap();
    response["has_more"] = json!(true);
    response["turns"][1]["assistant"]["truncated"] = json!(true);
    std::fs::write(
        source.path().join("response.json"),
        serde_json::to_vec(&response).unwrap(),
    )
    .unwrap();
    refresh(source.path(), &mut manifest);
    let partial = load_bundle(source.path()).unwrap();
    assert_eq!(partial.coverage["api_window"], "partial");
    assert_eq!(partial.coverage["body_truncation"], "truncated");
    assert_ne!(partial.id, observation.id);
    response["turns"].as_array_mut().unwrap().truncate(1);
    std::fs::write(
        source.path().join("response.json"),
        serde_json::to_vec(&response).unwrap(),
    )
    .unwrap();
    refresh(source.path(), &mut manifest);
    let pending = load_bundle(source.path()).unwrap();
    let pending_session = DoubaoWork.parse(&pending.raw).unwrap();
    assert_eq!(pending.coverage["completed_turns"], 0);
    let tail: Vec<_> = pending_session.events.iter().collect();
    assert!(!DoubaoWork.tail_is_complete(&tail));
}

/// Rehashed response bytes cannot excuse ambiguous identity, scope or completion mappings.
#[test]
fn doubao_api_projection_rejects_conflicting_mappings_and_source_claims() {
    for boundary in [
        "pointer",
        "producer",
        "native_claim",
        "scope",
        "sequence",
        "message_id",
        "pending_middle",
        "role",
        "hash",
        "page",
        "file_kind",
    ] {
        let source = tempfile::tempdir().unwrap();
        let mut manifest = api_fixture(source.path());
        let mut response: Value =
            serde_json::from_slice(&std::fs::read(source.path().join("response.json")).unwrap())
                .unwrap();
        match boundary {
            "pointer" => manifest["mapping"]["status"] = json!("/missing"),
            "producer" => manifest["producer_kind"] = json!("native_desktop"),
            "native_claim" => manifest["coverage"] = json!({"main_pagination":"complete"}),
            "scope" => response["conversation_id"] = json!("other"),
            "sequence" => response["turns"][0]["sequence"] = json!("1"),
            "message_id" => response["turns"][0]["user"]["item_id"] = json!("synthetic-user"),
            "pending_middle" => response["turns"][1]["status"] = json!("in_progress"),
            "role" => response["turns"][1]["user"]["role"] = json!("system"),
            "hash" => {}
            "page" => {
                let page = manifest["pages"][0].clone();
                manifest["pages"].as_array_mut().unwrap().push(page);
            }
            "file_kind" => manifest["files"][1]["kind"] = json!("trajectory"),
            _ => unreachable!(),
        }
        std::fs::write(
            source.path().join("response.json"),
            serde_json::to_vec(&response).unwrap(),
        )
        .unwrap();
        refresh(source.path(), &mut manifest);
        if boundary == "hash" {
            std::fs::write(source.path().join("response.json"), b"{}").unwrap();
        }
        assert!(load_bundle(source.path()).is_err(), "accepted {boundary}");
    }
}
