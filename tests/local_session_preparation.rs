#![cfg(feature = "cli")]
//! Offline preparation exercises complete captured history without publication authority.

#[path = "support/lab_env.rs"]
mod lab_env;
use lab_env::LabEnv;
use serde_json::{Value, json};
use std::{path::Path, process::Command};

fn run(home: &Path, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
    command.env_clear_local();
    for name in ["PATH", "SystemRoot", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGIT_HOME", home.join("agit"))
        .env("AGIT_USE_SYSTEM_GIT", "1")
        .env("AGIT_SECRETS_KEYSTORE", "file")
        .env("CI", "1")
        .env("AGIT_AUTO_PUSH", "1")
        .env("NO_COLOR", "1");
    command.args(args).output().unwrap()
}

#[test]
fn offline_preparation_preserves_the_whole_session_and_matches_reference_objects() {
    let temporary = tempfile::tempdir().unwrap();
    let home = temporary.path();
    use agit::domain::privacy::{
        dictionary::{Label, Origin, Record},
        keys,
        management::Decision,
        storage::Store,
    };
    // A literal fixture is protected by an explicit rule, independent of detector heuristics.
    let directory =
        keys::pending_directory(&home.join("agit/privacy"), lab_env::LOCAL_HUB, None).unwrap();
    let mut dictionary = Store::open(&directory, None).unwrap();
    let secret = Record::new(
        &dictionary.dictionary_id,
        "fixture-sensitive-value",
        Origin::GlobalUser,
        Label::secret("explicit-block"),
    )
    .unwrap();
    dictionary
        .append(std::slice::from_ref(&secret), None)
        .unwrap();
    dictionary
        .decide(&Decision {
            scope: "global".into(),
            token: secret.token.clone(),
            name: "fixture secret".into(),
            block: Some(true),
            allow: None,
        })
        .unwrap();
    drop(dictionary);
    let native = home.join("session.jsonl");
    let records = [
        json!({"type":"session","version":3,"id":"fixture","cwd":"/fixture"}),
        json!({"type":"message","id":"user","message":{"role":"user","content":[{"type":"text","text":"Read the image"},{"type":"image","mimeType":"image/png","data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC"}]}}),
        json!({"type":"message","id":"call","message":{"role":"assistant","content":[{"type":"toolCall","id":"call-1","name":"Shell","arguments":{"command":"printf fixture","access_token":"fixture-sensitive-value"}}]}}),
        json!({"type":"message","id":"result","message":{"role":"toolResult","toolCallId":"call-1","toolName":"Shell","content":[{"type":"text","text":"complete result"}],"isError":false}}),
        json!({"type":"message","id":"reply","message":{"role":"assistant","content":[{"type":"text","text":"First reply"}]}}),
        json!({"type":"message","id":"followup","message":{"role":"user","content":[{"type":"text","text":"Continue"}]}}),
        json!({"type":"message","id":"last","message":{"role":"assistant","content":[{"type":"text","text":"Final reply"}]}}),
    ];
    std::fs::write(
        &native,
        records.iter().map(|r| format!("{r}\n")).collect::<String>(),
    )
    .unwrap();
    let source = home.join("source");
    let captured = run(
        home,
        &[
            "__record-pi-local-v1",
            native.to_str().unwrap(),
            source.to_str().unwrap(),
        ],
    );
    assert!(
        captured.status.success(),
        "{}",
        String::from_utf8_lossy(&captured.stderr)
    );
    let captured: Value = serde_json::from_slice(&captured.stdout).unwrap();
    assert_eq!(captured["records"], records.len());
    assert_eq!(captured["turns"], 2);
    let reference = home.join("reference");
    let candidate = home.join("candidate");
    for (output, extra) in [(&reference, Some("--reference")), (&candidate, None)] {
        let mut args = vec![
            "__prepare-session-local-v1",
            source.to_str().unwrap(),
            "session",
            output.to_str().unwrap(),
        ];
        args.extend(extra);
        let result = run(home, &args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let read = |root: &Path| -> Value {
        serde_json::from_slice(&std::fs::read(root.join("result.json")).unwrap()).unwrap()
    };
    let reference = read(&reference);
    let candidate = read(&candidate);
    assert_eq!(reference["heads"], candidate["heads"]);
    assert_eq!(reference["reports"], candidate["reports"]);
    assert_eq!(reference["manifest"], candidate["manifest"]);
    assert_eq!(candidate["snapshots"], 2);
    assert_eq!(candidate["uploaded"], false);
    assert!(candidate["stages"].get("worker_fallback").is_none());
    let repo = candidate["published_repository"].as_str().unwrap();
    let head = candidate["heads"][0]["oid"].as_str().unwrap();
    let objects = Command::new("git")
        .args(["-C", repo, "rev-list", "--objects", head])
        .output()
        .unwrap();
    assert!(objects.status.success());
    let materialized = agit::domain::storage::materialize_at(Path::new(repo), head, "LOG").unwrap();
    assert!(materialized.contains("complete result"));
    assert!(materialized.contains("First reply"));
    assert!(materialized.contains("Final reply"));
    assert!(materialized.contains("image/png"));
    assert!(!materialized.contains("fixture-sensitive-value"));
    let denied = run(
        home,
        &[
            "__prepare-session-local-v1",
            source.to_str().unwrap(),
            "session",
            home.join("candidate").to_str().unwrap(),
        ],
    );
    assert!(!denied.status.success());
    assert_eq!(read(&home.join("candidate"))["heads"], candidate["heads"]);
}
