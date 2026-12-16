#![cfg(feature = "cli")]

#[path = "support/lab_env.rs"]
mod lab_env;

use lab_env::LabEnv;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::{Command, Output, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_agit");
/// The window in which a flush that does not wait for a held state gate finishes; one that waits
/// is still running at its end. It only gives a wrong flush time to show itself, so a correct one
/// passes however long it lasts.
const UNGATED_WINDOW: Duration = Duration::from_secs(2);

struct Fixture {
    home: tempfile::TempDir,
    hub: String,
    sink: String,
}
impl Fixture {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
            hub: "http://127.0.0.1:9".into(),
            sink: "http://127.0.0.1:9".into(),
        }
    }
    fn command(&self) -> Command {
        let mut command = Command::new(BIN);
        command
            .current_dir(self.home.path())
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("AGIT_HOME", self.home.path().join("agit"))
            .env("AGIT_HUB_URL", &self.hub)
            .env("AGIT_TELEMETRY_HOST", &self.sink)
            .env("AGIT_TELEMETRY_KEY", "synthetic_project")
            .env("CODEX_HOME", self.home.path().join("codex"))
            .env("CLAUDE_CONFIG_DIR", self.home.path().join("claude"))
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("CI", "1");
        for name in [
            "AGIT_TELEMETRY_DEFER",
            "AGIT_TELEMETRY_DISABLED",
            "DO_NOT_TRACK",
            "AGIT_TELEMETRY_DEBUG",
            "AGIT_PROTOCOL_CHILD",
            "AGIT_SESSION",
            "AGIT_RC",
            "AGIT_MCP_TOOL",
            "AGIT_TELEMETRY_PARENT_ID",
            "AGIT_INSTALL_CHANNEL",
            "AGIT_INSTALLER_ONBOARDING_HANDLED",
            "AGIT_INSTALLER_YES",
            "AGIT_ACQUISITION_ID",
            "AGIT_CAMPAIGN_URL",
            "AGIT_YES",
        ] {
            command.env_remove(name);
        }
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }
    fn enable(&self) {
        self.preference(true);
    }
    fn disable(&self) {
        self.preference(false);
    }
    fn preference(&self, enabled: bool) {
        // The choice is made under the state gate, as the product makes it. A flush worker left
        // behind by an earlier run holds the gate across its read and its write of the queue;
        // without the gate, that write can land after the removal below and restore the queue.
        let _gate = self.gate();
        self.choose(enabled);
    }
    /// Writes the choice the way the product's opt-out does; the caller holds the state gate.
    fn choose(&self, enabled: bool) {
        let previous: Value = std::fs::read(self.path("preferences.json"))
            .ok()
            .and_then(|body| serde_json::from_slice(&body).ok())
            .unwrap_or(json!({}));
        let preferences = json!({
            "preference": if enabled {"enabled"} else {"disabled"},
            "generation": previous["generation"].as_u64().unwrap_or(0) + 1,
            "device_id": if enabled {json!(uuid::Uuid::new_v4())} else {Value::Null},
            "decision_source": if enabled {"explicit_enable"} else {"explicit_disable"},
            "notice_version": agit::telemetry::state::NOTICE_VERSION
        });
        std::fs::write(self.path("preferences.json"), preferences.to_string()).unwrap();
        for name in ["queue.json", "activity.json", "pending-install.json"] {
            if enabled && name == "pending-install.json" {
                continue;
            }
            let _ = std::fs::remove_file(self.path(name));
        }
    }
    /// The product's state gate, held until the returned file is dropped.
    fn gate(&self) -> std::fs::File {
        std::fs::create_dir_all(self.path("")).unwrap();
        let gate = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.path("gate.lock"))
            .unwrap();
        fs2::FileExt::lock_exclusive(&gate).unwrap();
        gate
    }
    /// The queue file as written: every write replaces the file, so a write changes its identity
    /// even when it writes the same bytes.
    fn queue_file(&self) -> Option<(Vec<u8>, u64)> {
        let path = self.path("queue.json");
        let body = std::fs::read(&path).ok()?;
        #[cfg(unix)]
        let identity = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path).unwrap());
        #[cfg(not(unix))]
        let identity = 0;
        Some((body, identity))
    }
    fn path(&self, name: &str) -> std::path::PathBuf {
        self.home.path().join("agit/telemetry").join(name)
    }
    fn queue(&self) -> Value {
        std::fs::read(self.path("queue.json"))
            .ok()
            .and_then(|body| serde_json::from_slice(&body).ok())
            .unwrap_or(json!({"entries":[]}))
    }
    fn events(&self) -> Vec<Value> {
        self.queue()["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["event"].clone())
            .collect()
    }
    fn login(&self, account: Option<&str>) {
        let path = self.home.path().join("agit/credentials").join(format!(
            "{}.json",
            agit::infra::config::hub_host_key(&self.hub).unwrap()
        ));
        agit::infra::credentials::save_at(
            &path,
            &agit::infra::credentials::HubCredential {
                account_id: account.map(str::to_owned),
                username: "private-username-canary".into(),
                email: Some("private-email-canary@example.test".into()),
                hub: Some(self.hub.clone()),
                access_token: "private-access-canary".into(),
                refresh_token: "private-refresh-canary".into(),
                access_expires_at: "2090-01-01T00:00:00Z".into(),
                refresh_expires_at: "2090-02-01T00:00:00Z".into(),
            },
        )
        .unwrap();
    }
}

fn receive(mut stream: TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut byte = [0];
    while !bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        bytes.push(byte[0]);
        assert!(bytes.len() < 8192);
    }
    let header = String::from_utf8(bytes).unwrap();
    let size = header
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    let mut body = vec![0; size];
    stream.read_exact(&mut body).unwrap();
    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{\"status\":1}").unwrap();
    assert!(!header.to_ascii_lowercase().contains("authorization:"));
    String::from_utf8(body).unwrap()
}

#[test]
fn maintenance_setup_does_not_establish_a_telemetry_preference() {
    let f = Fixture::new();
    let output = f.run(&["setup", "--skill", "--installed-only", "--quiet"]);
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert!(!f.path("preferences.json").exists());
    assert!(!f.path("queue.json").exists());
}

#[test]
fn quiet_setup_discloses_the_first_choice_and_suppresses_repeated_notices() {
    let mut f = Fixture::new();
    f.sink.clear();
    let args = ["setup", "--skill", "--runtime", "codex", "--yes", "--quiet"];
    let first = f.run(&args);
    assert!(first.status.success(), "{first:?}");
    assert!(first.stdout.is_empty(), "{first:?}");
    let notice = String::from_utf8(first.stderr).unwrap();
    assert!(notice.contains("PostHog"));
    assert!(notice.contains("Usage statistics are enabled"));
    assert!(notice.contains("AGIT_TELEMETRY_DISABLED"));
    let preferences = std::fs::read(f.path("preferences.json")).unwrap();
    let repeated = f.run(&args);
    assert!(repeated.status.success(), "{repeated:?}");
    assert!(repeated.stdout.is_empty(), "{repeated:?}");
    assert!(repeated.stderr.is_empty(), "{repeated:?}");
    assert_eq!(
        std::fs::read(f.path("preferences.json")).unwrap(),
        preferences
    );
}

#[test]
fn local_commands_keep_json_contract_and_capture_only_classified_values() {
    let sink = TcpListener::bind("127.0.0.1:0").unwrap();
    sink.set_nonblocking(true).unwrap();
    let mut f = Fixture::new();
    f.sink = format!("http://{}", sink.local_addr().unwrap());
    f.enable();
    f.login(Some("account-alice"));
    let output = f
        .command()
        .args(["status", "--json"])
        .env("AGIT_SESSION_ID", "private-native-canary")
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["ok"], true);
    let invalid = f.run(&[
        "search",
        "private-query-canary",
        "--local",
        "--tool",
        "private-tool-canary",
        "--limit",
        "5",
        "--json",
    ]);
    assert!(serde_json::from_slice::<Value>(&invalid.stdout).is_ok());
    let entries = f.events();
    let text = serde_json::to_string(&entries).unwrap();
    for canary in [
        "private-native-canary",
        "private-query-canary",
        "private-tool-canary",
        "private-username-canary",
        "private-email-canary",
        "private-access-canary",
        "private-refresh-canary",
    ] {
        assert!(!text.contains(canary), "leaked {canary}");
    }
    let event = entries
        .iter()
        .find(|event| {
            event["event"] == "cli_command_finished" && event["properties"]["command"] == "status"
        })
        .unwrap();
    assert_eq!(event["properties"]["user_id"], "account-alice");
    assert_eq!(event["properties"]["agit_session_id_env_present"], true);
    assert_eq!(event["properties"]["agit_session_env_present"], false);
    assert_eq!(event["properties"]["ci"], true);
    assert!(matches!(sink.accept(),Err(error) if error.kind()==std::io::ErrorKind::WouldBlock));
}

#[test]
fn disable_overrides_debug_purges_events_and_stops_a_running_protocol_parent() {
    let f = Fixture::new();
    f.enable();
    f.run(&["status"]);
    assert!(!f.events().is_empty());
    let mut child = f
        .command()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"{\"id\":1,\"method\":\"initialize\"}\n")
        .unwrap();
    let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
    f.disable();
    child.stdin.take();
    assert!(child.wait().unwrap().success());
    assert!(!f.path("queue.json").exists());
    let output = f
        .command()
        .args(["status", "--json"])
        .env("AGIT_TELEMETRY_DEBUG", "1")
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&output.stderr).contains("telemetry_preview"));
    assert!(!f.path("queue.json").exists());
    f.run(&["--internal-telemetry-flush"]);
    assert!(!f.path("queue.json").exists());
}

#[test]
fn overrides_and_self_hosted_destinations_fail_closed() {
    let f = Fixture::new();
    f.run(&["--version"]);
    f.run(&["--private-canary"]);
    f.run(&["telemetry", "status"]);
    assert!(!f.path("preferences.json").exists());
    f.enable();
    for (name, value) in [
        ("DO_NOT_TRACK", "1"),
        ("AGIT_TELEMETRY_DISABLED", "invalid"),
        ("AGIT_TELEMETRY_DEFER", "1"),
    ] {
        let out = f
            .command()
            .args(["status"])
            .env(name, value)
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(f.events().is_empty());
    }
    let out = f
        .command()
        .arg("status")
        .env_remove("AGIT_TELEMETRY_HOST")
        .env_remove("AGIT_TELEMETRY_KEY")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(f.events().is_empty());
    let removed = f.run(&["telemetry", "status"]);
    assert!(!removed.status.success());
    assert!(!String::from_utf8_lossy(&f.run(&["--help"]).stdout).contains("telemetry"));
}

#[test]
fn account_switches_rotate_activity_without_rewriting_old_events() {
    let f = Fixture::new();
    f.enable();
    f.login(Some("account-alice"));
    f.run(&["status"]);
    let old = f
        .events()
        .into_iter()
        .find(|event| event["event"] == "cli_command_finished")
        .unwrap();
    f.login(Some("account-bob"));
    f.run(&["status"]);
    let all = f.events();
    let new = all
        .iter()
        .rev()
        .find(|event| event["event"] == "cli_command_finished")
        .unwrap();
    assert_eq!(old["properties"]["user_id"], "account-alice");
    assert_eq!(new["properties"]["user_id"], "account-bob");
    assert_ne!(
        old["properties"]["device_id"],
        new["properties"]["device_id"]
    );
    assert_ne!(
        old["properties"]["session_id"],
        new["properties"]["session_id"]
    );
    assert!(
        all.iter()
            .any(|event| event["properties"]["user_id"] == "account-alice")
    );
}

#[test]
fn explicit_flush_uses_the_posthog_envelope_without_hub_credentials() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut f = Fixture::new();
    f.sink = format!("http://{}", listener.local_addr().unwrap());
    f.enable();
    f.login(Some("account-alice"));
    f.run(&["status"]);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        tx.send(receive(stream)).unwrap();
    });
    assert!(f.run(&["--internal-telemetry-flush"]).status.success());
    let raw = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let body: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(body["api_key"], "synthetic_project");
    for event in body["batch"].as_array().unwrap() {
        assert!(uuid::Uuid::parse_str(event["uuid"].as_str().unwrap()).is_ok());
        assert_eq!(event["uuid"], event["properties"]["event_id"]);
        assert!(chrono::DateTime::parse_from_rfc3339(event["timestamp"].as_str().unwrap()).is_ok());
        assert_eq!(event["properties"]["$geoip_disable"], true);
        assert_eq!(event["properties"]["user_id"], "account-alice");
        assert_eq!(event["distinct_id"], "development:account-alice");
    }
    assert!(!raw.contains("private-access-canary"));
    assert!(!raw.contains("private-refresh-canary"));
    assert!(f.events().is_empty());
}

#[test]
fn ordinary_online_command_launches_a_bounded_sender_after_its_final_event() {
    let sink = TcpListener::bind("127.0.0.1:0").unwrap();
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut f = Fixture::new();
    f.sink = format!("http://{}", sink.local_addr().unwrap());
    f.hub = format!("http://{}", hub.local_addr().unwrap());
    f.enable();
    f.login(None);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (stream, _) = sink.accept().unwrap();
        tx.send(receive(stream)).unwrap();
    });
    std::thread::spawn(move || {
        let (mut stream, _) = hub.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut header = Vec::new();
        let mut byte = [0];
        while !header.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            header.push(byte[0]);
        }
        let body =
            json!({"username":"private-username-canary","account_id":"account-alice"}).to_string();
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
    });
    let start = Instant::now();
    let result = f.run(&["whoami", "--check", "--json"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(start.elapsed() < Duration::from_secs(5));
    let raw = rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let body: Value = serde_json::from_str(&raw).unwrap();
    let final_event = body["batch"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["event"] == "cli_command_finished")
        .unwrap();
    assert_eq!(final_event["properties"]["user_id"], "account-alice");
    assert_eq!(final_event["properties"]["exit_category"], "ok");
}

#[test]
fn an_inflight_identity_check_cannot_attribute_its_completion_to_another_account() {
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut f = Fixture::new();
    f.hub = format!("http://{}", hub.local_addr().unwrap());
    f.enable();
    f.login(Some("account-alice"));
    let mut child = f
        .command()
        .args(["whoami", "--check", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (mut stream, _) = hub.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut header = Vec::new();
    let mut byte = [0];
    while !header.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        header.push(byte[0]);
    }
    f.login(Some("account-bob"));
    let body =
        json!({"username":"private-username-canary","account_id":"account-alice"}).to_string();
    write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
    assert!(child.wait().unwrap().success());
    assert!(
        f.events()
            .iter()
            .all(|event| event["properties"]["user_id"] != "account-bob")
    );
    assert!(
        !f.events()
            .iter()
            .any(|event| event["event"] == "cli_command_finished")
    );
}

#[test]
fn identity_refresh_cannot_revive_a_collector_after_disable_and_enable() {
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut f = Fixture::new();
    f.hub = format!("http://{}", hub.local_addr().unwrap());
    f.enable();
    f.login(None);
    let mut child = f
        .command()
        .args(["whoami", "--check", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (mut stream, _) = hub.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut header = Vec::new();
    let mut byte = [0];
    while !header.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        header.push(byte[0]);
    }
    f.disable();
    f.enable();
    let body =
        json!({"username":"private-username-canary","account_id":"account-alice"}).to_string();
    write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
    assert!(child.wait().unwrap().success());
    assert!(f.events().is_empty());
    assert!(!f.path("activity.json").exists());
}

#[test]
fn hooks_aggregate_without_extending_foreground_activity() {
    let f = Fixture::new();
    f.enable();
    f.run(&["status"]);
    let before: Value =
        serde_json::from_slice(&std::fs::read(f.path("activity.json")).unwrap()).unwrap();
    for _ in 0..4 {
        assert!(f.run(&["hooks", "settle"]).status.success());
    }
    let after: Value =
        serde_json::from_slice(&std::fs::read(f.path("activity.json")).unwrap()).unwrap();
    assert_eq!(before["last_active"], after["last_active"]);
    let summaries = f
        .events()
        .into_iter()
        .filter(|event| event["event"] == "cli_integration_summary")
        .collect::<Vec<_>>();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0]["properties"]["integration_count"], 4);
}

/// A terminal held behind another writer polls `hooks native-lease` for as long as the hold
/// lasts. Those polls leave telemetry exactly as it was: no event, no queue, no activity, no state
/// file touched. A hook that is reported still is, in the same home.
#[cfg(unix)]
#[test]
fn lease_polls_leave_telemetry_untouched() {
    let f = Fixture::new();
    f.enable();
    let snapshot = || {
        let mut files = std::fs::read_dir(f.path(""))
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                (path.clone(), std::fs::read(&path).unwrap_or_default())
            })
            .collect::<Vec<_>>();
        files.sort();
        files
    };
    let before = snapshot();
    let session = uuid::Uuid::new_v4().to_string();
    for _ in 0..3 {
        let poll = f.run(&["hooks", "native-lease", "--session", &session]);
        assert!(poll.status.success(), "{poll:?}");
    }
    assert_eq!(snapshot(), before);
    assert!(f.run(&["hooks", "settle"]).status.success());
    assert!(
        f.events()
            .iter()
            .any(|event| event["event"] == "cli_integration_summary"),
        "telemetry was live for the polls above"
    );
}

#[test]
fn failed_upload_retries_preserve_uuid_timestamp_and_occurrence_identity() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut f = Fixture::new();
    f.sink = format!("http://{}", listener.local_addr().unwrap());
    f.enable();
    f.login(Some("account-alice"));
    f.run(&["status"]);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for status in [503, 200] {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut header = Vec::new();
            let mut byte = [0];
            while !header.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                header.push(byte[0]);
            }
            let header = String::from_utf8(header).unwrap();
            let size = header
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                })
                .unwrap();
            let mut body = vec![0; size];
            stream.read_exact(&mut body).unwrap();
            write!(
                stream,
                "HTTP/1.1 {status} Result\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            tx.send(body).unwrap();
        }
    });
    f.run(&["--internal-telemetry-flush"]);
    let first: Value =
        serde_json::from_slice(&rx.recv_timeout(Duration::from_secs(3)).unwrap()).unwrap();
    assert!(!f.events().is_empty());
    let mut queue = f.queue();
    assert!(queue["next_send"].as_i64().unwrap() > chrono::Utc::now().timestamp_millis());
    queue["next_send"] = json!(0);
    std::fs::write(f.path("queue.json"), serde_json::to_vec(&queue).unwrap()).unwrap();
    f.login(Some("account-bob"));
    f.run(&["--internal-telemetry-flush"]);
    let second: Value =
        serde_json::from_slice(&rx.recv_timeout(Duration::from_secs(3)).unwrap()).unwrap();
    assert_eq!(first["batch"], second["batch"]);
    assert!(f.events().is_empty());
}

#[test]
fn verified_install_is_observable_without_setup_or_login_and_is_deduplicated() {
    let f = Fixture::new();
    let acquisition = uuid::Uuid::new_v4().to_string();
    for _ in 0..2 {
        let output = f
            .command()
            .arg("--internal-install-completed")
            .env("AGIT_ACQUISITION_ID", &acquisition)
            .env("AGIT_INSTALL_CHANNEL", "create_agit")
            .output()
            .unwrap();
        assert!(output.status.success());
    }
    let events = f.events();
    let installs: Vec<_> = events
        .iter()
        .filter(|e| e["event"] == "cli_install_succeeded")
        .collect();
    assert_eq!(installs.len(), 1);
    let install = installs[0];
    assert_eq!(install["properties"]["acquisition_id"], acquisition);
    assert_eq!(install["properties"]["channel"], "create_agit");
    assert_eq!(install["properties"]["installation_verified"], true);
    assert_eq!(install["properties"]["ci"], true);
    assert!(install["properties"]["user_id"].is_null());
    assert!(
        events
            .iter()
            .all(|e| e["event"] != "cli_acquisition_linked")
    );
    let prefs: Value =
        serde_json::from_slice(&std::fs::read(f.path("preferences.json")).unwrap()).unwrap();
    assert_eq!(install["properties"]["installation_id"], prefs["device_id"]);
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event"] == "cli_install_attributed")
            .count(),
        1
    );
}

#[test]
fn installation_obeys_opt_out_and_reenable_cannot_restore_the_old_acquisition() {
    for optout in [
        "DO_NOT_TRACK",
        "AGIT_TELEMETRY_DISABLED",
        "AGIT_TELEMETRY_DEFER",
    ] {
        let f = Fixture::new();
        f.command()
            .arg("--internal-install-completed")
            .env(optout, "1")
            .output()
            .unwrap();
        assert!(f.events().is_empty());
        assert!(!f.path("preferences.json").exists());
    }
    let f = Fixture::new();
    f.command()
        .arg("--internal-install-completed")
        .env("AGIT_ACQUISITION_ID", uuid::Uuid::new_v4().to_string())
        .output()
        .unwrap();
    // An opt-out cannot be undone by a flush still running from an earlier command only because
    // every queue write happens under the gate the opt-out takes, and the flush reads the choice
    // under that gate. While the opt-out holds the gate, a flush must leave the queue file as it
    // is; one that writes around the gate replaces it within the window. Once the opt-out
    // releases the gate, a flush waiting for it must write nothing; one that read the choice
    // before the gate writes the queue the opt-out removed.
    {
        let gate = f.gate();
        let before = f.queue_file();
        let flush = f
            .command()
            .arg("--internal-telemetry-flush")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || done.send(flush.wait_with_output()));
        let early = finished.recv_timeout(UNGATED_WINDOW).ok();
        assert_eq!(f.queue_file(), before);
        f.choose(false);
        drop(gate);
        early.unwrap_or_else(|| finished.recv().unwrap()).unwrap();
        assert_eq!(f.queue_file(), None, "a flush wrote after the opt-out");
    }
    f.run(&["--internal-install-completed"]);
    assert!(f.events().is_empty());
    f.enable();
    f.run(&["--internal-install-completed"]);
    assert!(
        f.events()
            .iter()
            .all(|e| e["properties"]["acquisition_id"].is_null())
    );
}

#[test]
fn a_tagged_reinstall_attributes_an_existing_install_without_counting_it_twice() {
    let f = Fixture::new();
    f.run(&["--internal-install-completed"]);
    let id = uuid::Uuid::new_v4().to_string();
    f.command()
        .arg("--internal-install-completed")
        .env("AGIT_ACQUISITION_ID", &id)
        .output()
        .unwrap();
    let events = f.events();
    assert_eq!(
        events
            .iter()
            .filter(|e| e["event"] == "cli_install_succeeded")
            .count(),
        1
    );
    assert!(
        events
            .iter()
            .any(|e| e["event"] == "cli_install_attributed"
                && e["properties"]["acquisition_id"] == id)
    );
}

fn reply_to_login(listener: &TcpListener, child: &mut std::process::Child, body: Value) {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "login did not reach the Hub");
                    assert!(
                        child.try_wait().unwrap().is_none(),
                        "login exited before its request"
                    );
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("{error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut header = Vec::new();
        let mut byte = [0];
        while !header.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            header.push(byte[0]);
        }
        let path = String::from_utf8_lossy(&header)
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_owned();
        if path == "/api/cli/version" || path.starts_with("/api/me/privacy/") {
            write!(
                stream,
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            continue;
        }
        assert!(
            path.starts_with("/api/auth/"),
            "unexpected login request: {path}"
        );
        let length = String::from_utf8_lossy(&header)
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .and_then(|s| s.trim().parse::<usize>().ok())
            })
            .unwrap_or(0);
        stream.read_exact(&mut vec![0; length]).unwrap();
        let body = body.to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        return;
    }
}

#[test]
fn first_browser_handoff_and_completed_login_join_the_install_without_linking_another_account() {
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut f = Fixture::new();
    f.hub = format!("http://{}", hub.local_addr().unwrap());
    let acquisition = uuid::Uuid::new_v4().to_string();
    f.command()
        .arg("--internal-install-completed")
        .env("AGIT_ACQUISITION_ID", &acquisition)
        .output()
        .unwrap();
    let install = f
        .events()
        .into_iter()
        .find(|e| e["event"] == "cli_install_succeeded")
        .unwrap();
    let installation = install["properties"]["installation_id"].as_str().unwrap();
    let mut child = f
        .command()
        .args(["login", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    reply_to_login(
        &hub,
        &mut child,
        json!({"state":"private-state-canary", "url":format!("{}/auth/cli?state=private-state-canary", f.hub), "expires_in":300}),
    );
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(8));
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains(&format!("installation_id={installation}"))
    );
    assert!(
        !f.events()
            .iter()
            .any(|e| e["event"] == "cli_acquisition_linked")
    );
    // The Hub hands out one session per request, so each account completes its own request.
    for (account, state) in [
        ("account-alice", "private-state-canary"),
        ("account-bob", "private-state-canary-second"),
    ] {
        let mut child = f
            .command()
            .args(["login", "--complete", state])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        reply_to_login(
            &hub,
            &mut child,
            json!({"account_id":account, "username":"private-name-canary", "access_token":"private-access-canary", "refresh_token":"private-refresh-canary", "access_expires_at":"2099-01-01T00:00:00Z", "refresh_expires_at":"2099-02-01T00:00:00Z"}),
        );
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let events = f.events();
    let links: Vec<_> = events
        .iter()
        .filter(|e| e["event"] == "cli_acquisition_linked")
        .collect();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0]["properties"]["installation_id"], installation);
    assert_eq!(links[0]["properties"]["acquisition_id"], acquisition);
    assert_eq!(links[0]["properties"]["user_id"], "account-alice");
    assert!(
        events
            .iter()
            .filter(|e| e["properties"]["user_id"] == "account-bob")
            .all(|e| e["properties"]["installation_id"].is_null())
    );
    assert!(!serde_json::to_string(&events).unwrap().contains("canary"));
}

#[test]
fn official_installation_keys_do_not_cross_into_another_hubs_authorization_url() {
    for configured in [false, true] {
        let mut f = Fixture::new();
        f.hub = "https://agent-git.com".into();
        f.run(&["--internal-install-completed"]);
        let hub = TcpListener::bind("127.0.0.1:0").unwrap();
        let other = format!("http://{}", hub.local_addr().unwrap());
        let mut command = f.command();
        if !configured {
            command
                .env_remove("AGIT_TELEMETRY_HOST")
                .env_remove("AGIT_TELEMETRY_KEY");
        }
        let mut child = command
            .args(["login", "--hub", &other, "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        reply_to_login(
            &hub,
            &mut child,
            json!({"state":"synthetic-other-hub", "url":format!("{other}/auth/cli?state=synthetic-other-hub"), "expires_in":300}),
        );
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(8));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("installation_id="));
    }
}

/// The first account saved after an acquisition is linked exactly once: a login that meets a held
/// state gate and a queue it cannot read still leaves the link owed, and the flush worker waits for
/// a held gate and queues the link after its release. A worker that gives up on a busy gate is
/// caught when it exits inside the observation window; one that links every saved account credits
/// the second sign-in as well.
#[test]
fn the_first_saved_account_survives_a_busy_collector_and_a_broken_queue() {
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut f = Fixture::new();
    f.hub = format!("http://{}", hub.local_addr().unwrap());
    f.run(&["--internal-install-completed"]);
    let gate = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.path("gate.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&gate).unwrap();
    std::fs::write(f.path("queue.json"), b"invalid queue").unwrap();
    let mut first = None;
    // The Hub hands out one session per request, so each account completes its own request.
    for (account, state) in [
        ("account-alice", "private-state-canary"),
        ("account-bob", "private-state-canary-second"),
    ] {
        let mut child = f
            .command()
            .args(["login", "--complete", state])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        reply_to_login(
            &hub,
            &mut child,
            json!({"account_id":account, "username":"private-name-canary", "access_token":"private-access-canary", "refresh_token":"private-refresh-canary", "access_expires_at":"2099-01-01T00:00:00Z", "refresh_expires_at":"2099-02-01T00:00:00Z"}),
        );
        if first.is_none() {
            assert!(child.try_wait().unwrap().is_none());
            fs2::FileExt::unlock(&gate).unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let preferences: Value =
            serde_json::from_slice(&std::fs::read(f.path("preferences.json")).unwrap()).unwrap();
        let owner = preferences["first_acquisition_account"].clone();
        assert_eq!(owner["account_id"], "account-alice");
        if let Some(first) = &first {
            assert_eq!(&owner, first);
        } else {
            first = Some(owner);
        }
        assert_eq!(preferences["acquisition_completed"], false);
    }
    let held = f.gate();
    std::fs::remove_file(f.path("queue.json")).unwrap();
    let mut flush = f
        .command()
        .arg("--internal-telemetry-flush")
        .spawn()
        .unwrap();
    std::thread::sleep(UNGATED_WINDOW);
    assert!(flush.try_wait().unwrap().is_none());
    drop(held);
    assert!(flush.wait().unwrap().success());
    let linked: Vec<_> = f
        .events()
        .into_iter()
        .filter(|e| e["event"] == "cli_acquisition_linked")
        .collect();
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0]["properties"]["user_id"], "account-alice");
    assert_eq!(linked[0]["uuid"], first.as_ref().unwrap()["event_id"]);
    assert_eq!(linked[0]["timestamp"], first.as_ref().unwrap()["saved_at"]);
}

#[test]
fn hidden_install_defers_ids_until_visible_consent_and_preserves_its_occurrence_time() {
    let f = Fixture::new();
    let output = f
        .command()
        .args(["--internal-install-completed", "--defer-notice"])
        .env("AGIT_INSTALL_CHANNEL", "npm_global")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert!(!f.path("preferences.json").exists());
    assert!(f.events().is_empty());
    let fact: Value =
        serde_json::from_slice(&std::fs::read(f.path("pending-install.json")).unwrap()).unwrap();
    assert!(fact.get("device_id").is_none());
    f.run(&["--version"]);
    assert!(!f.path("preferences.json").exists());
    f.enable();
    assert!(f.run(&["status", "--json"]).status.success());
    let installs: Vec<_> = f
        .events()
        .into_iter()
        .filter(|e| e["event"] == "cli_install_succeeded")
        .collect();
    assert_eq!(installs.len(), 1);
    assert_eq!(installs[0]["timestamp"], fact["verified_at"]);
    assert_eq!(installs[0]["properties"]["channel"], "npm_global");
    assert!(!f.path("pending-install.json").exists());
}

#[test]
fn declining_statistics_purges_the_hidden_install_fact_before_reenable() {
    let f = Fixture::new();
    f.run(&["--internal-install-completed", "--defer-notice"]);
    assert!(f.path("pending-install.json").exists());
    f.disable();
    assert!(!f.path("pending-install.json").exists());
    f.run(&["--internal-install-completed", "--defer-notice"]);
    assert!(!f.path("pending-install.json").exists());
    f.enable();
    assert!(f.events().is_empty());
}

#[test]
fn manual_installations_bind_their_key_before_the_first_authorization_handoff() {
    let mut f = Fixture::new();
    f.enable();
    let mut first_installation = None;
    for first in [true, false] {
        let hub = TcpListener::bind("127.0.0.1:0").unwrap();
        f.hub = format!("http://{}", hub.local_addr().unwrap());
        let mut child = f
            .command()
            .args(["login", "--json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        reply_to_login(
            &hub,
            &mut child,
            json!({"state":"private-state-canary", "url":format!("{}/auth/cli?state=private-state-canary", f.hub), "expires_in":300}),
        );
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(8));
        let prefs: Value =
            serde_json::from_slice(&std::fs::read(f.path("preferences.json")).unwrap()).unwrap();
        assert_eq!(prefs["install_reported"], false);
        if first {
            assert!(String::from_utf8_lossy(&output.stdout).contains("installation_id="));
            assert!(prefs["acquisition_route"].is_string());
            first_installation = Some(prefs["acquisition_route"].clone());
        } else {
            assert!(!String::from_utf8_lossy(&output.stdout).contains("installation_id="));
            assert_eq!(Some(prefs["acquisition_route"].clone()), first_installation);
        }
    }
}

#[test]
fn installer_retains_first_and_latest_campaigns_locally_and_opt_out_erases_them() {
    let fixture = Fixture::new();
    fixture.enable();
    for source in ["first", "latest"] {
        let output = fixture.command()
            .args(["--internal-install-completed"])
            .env("AGIT_CAMPAIGN_URL", format!("https://example.test/?utm_source={source}&utm_id=launch&code=private-campaign-canary"))
            .output().unwrap();
        assert!(output.status.success());
    }
    let preferences: Value =
        serde_json::from_slice(&std::fs::read(fixture.path("preferences.json")).unwrap()).unwrap();
    assert_eq!(
        preferences["campaign_first"]["parameters"]["utm_source"][0],
        "first"
    );
    assert_eq!(
        preferences["campaign_latest"]["parameters"]["utm_source"][0],
        "latest"
    );
    assert!(!preferences.to_string().contains("private-campaign-canary"));
    assert!(!fixture.queue().to_string().contains("utm_source"));
    fixture.disable();
    let preferences: Value =
        serde_json::from_slice(&std::fs::read(fixture.path("preferences.json")).unwrap()).unwrap();
    assert!(preferences["campaign_first"].is_null());
    assert!(preferences["campaign_latest"].is_null());
}

#[test]
fn maximum_escaped_campaign_round_trips_pending_and_active_preferences() {
    let mut raw = "https://example.test/?".to_owned();
    for index in 0..8 {
        if index > 0 {
            raw.push('&');
        }
        raw.push_str(&format!("utm_{index}={}", "\\".repeat(1024)));
    }
    raw.truncate(8192);
    let fixture = Fixture::new();
    assert!(
        fixture
            .command()
            .args(["--internal-install-completed", "--defer-notice"])
            .env("AGIT_CAMPAIGN_URL", &raw)
            .output()
            .unwrap()
            .status
            .success()
    );
    let pending: Value =
        serde_json::from_slice(&std::fs::read(fixture.path("pending-install.json")).unwrap())
            .unwrap();
    assert_eq!(
        pending["campaign"]["parameters"].as_object().unwrap().len(),
        8
    );
    fixture.enable();
    assert!(fixture.run(&["--version"]).status.success());
    let preferences: Value =
        serde_json::from_slice(&std::fs::read(fixture.path("preferences.json")).unwrap()).unwrap();
    assert_eq!(
        preferences["campaign_first"]["parameters"],
        pending["campaign"]["parameters"]
    );
    assert_eq!(
        preferences["campaign_latest"]["parameters"],
        pending["campaign"]["parameters"]
    );
    assert!(fixture.run(&["status", "--json"]).status.success());
    assert!(
        fixture
            .command()
            .args(["--internal-install-completed"])
            .env("AGIT_CAMPAIGN_URL", &raw)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(fixture.run(&["status", "--json"]).status.success());
}

#[test]
fn installer_stages_preserve_consent_and_do_not_claim_a_verified_install() {
    let fixture = Fixture::new();
    let attempt = uuid::Uuid::new_v4();
    let acquisition = uuid::Uuid::new_v4();
    let stage = |phase: &str, outcome: &str| {
        json!({"attempt_id":attempt,"stage":phase,"outcome":outcome,
            "elapsed_ms":100_000_000,"error_category":"filesystem"})
        .to_string()
    };
    for override_name in [
        "DO_NOT_TRACK",
        "AGIT_TELEMETRY_DEFER",
        "AGIT_TELEMETRY_DISABLED",
    ] {
        assert!(
            fixture
                .command()
                .env(override_name, "1")
                .args(["--internal-install-stage", &stage("started", "started")])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(!fixture.path("preferences.json").exists());
    }
    // The start carries the installer's freshness, so a stale npx cache is not read as an install
    // problem; only the start does.
    let mut start: Value = serde_json::from_str(&stage("started", "started")).unwrap();
    start["installer_freshness"] = json!("stale");
    for payload in [
        start.to_string(),
        stage("binary_copy", "error"),
        stage("finished", "error"),
    ] {
        assert!(
            fixture
                .command()
                .env("AGIT_INSTALLER_YES", "1")
                .env("AGIT_ACQUISITION_ID", acquisition.to_string())
                .args(["--internal-install-stage", &payload])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    let events = fixture.events();
    assert_eq!(events.len(), 3);
    for event in &events {
        assert_eq!(event["event"], "cli_install_stage");
        assert_eq!(event["properties"]["attempt_id"], attempt.to_string());
        assert_eq!(
            event["properties"]["acquisition_id"],
            acquisition.to_string()
        );
        assert_eq!(event["properties"]["elapsed_ms"], 86_400_000);
        assert_eq!(
            event["properties"]["coverage"],
            "visible_installer_after_package_fetch"
        );
    }
    let preferences: Value =
        serde_json::from_slice(&std::fs::read(fixture.path("preferences.json")).unwrap()).unwrap();
    assert_ne!(preferences["install_reported"], true);
    assert_eq!(events[0]["distinct_id"], events[2]["distinct_id"]);
    let freshness: Vec<&Value> = events
        .iter()
        .filter_map(|event| event["properties"].get("installer_freshness"))
        .collect();
    assert_eq!(freshness, [&json!("stale")]);
    let invalid = stage("private-path-canary", "error");
    fixture.run(&["--internal-install-stage", &invalid]);
    start["installer_freshness"] = json!("private-path-canary");
    fixture.run(&["--internal-install-stage", &start.to_string()]);
    assert_eq!(fixture.events().len(), events.len());
    fixture.disable();
    fixture.run(&["--internal-install-stage", &stage("started", "started")]);
    assert!(fixture.events().is_empty());
}

#[test]
fn installer_terminal_delivery_survives_a_successful_start_upload() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut fixture = Fixture::new();
    fixture.sink = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for _ in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            tx.send(receive(stream)).unwrap();
        }
    });
    let attempt = uuid::Uuid::new_v4();
    let record = |phase: &str, outcome: &str| {
        let payload = json!({"attempt_id":attempt,"stage":phase,"outcome":outcome,
            "elapsed_ms":1,"error_category":"filesystem"})
        .to_string();
        assert!(
            fixture
                .command()
                .env("AGIT_INSTALLER_YES", "1")
                .args(["--internal-install-stage", &payload])
                .output()
                .unwrap()
                .status
                .success()
        );
    };
    record("started", "started");
    let first: Value =
        serde_json::from_str(&rx.recv_timeout(Duration::from_secs(3)).unwrap()).unwrap();
    assert_eq!(first["batch"][0]["properties"]["stage"], "started");
    record("binary_copy", "error");
    record("finished", "error");
    let final_batch: Value =
        serde_json::from_str(&rx.recv_timeout(Duration::from_secs(3)).unwrap()).unwrap();
    let phases = final_batch["batch"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["properties"]["stage"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(phases, ["binary_copy", "finished"]);
    assert!(fixture.events().is_empty());

    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    closed.set_nonblocking(true).unwrap();
    let mut delayed = Fixture::new();
    delayed.sink = format!("http://{}", closed.local_addr().unwrap());
    delayed.enable();
    let mut queue = delayed.queue();
    queue["failures"] = json!(1);
    queue["next_send"] = json!(chrono::Utc::now().timestamp_millis() + 60_000);
    std::fs::write(
        delayed.path("queue.json"),
        serde_json::to_vec(&queue).unwrap(),
    )
    .unwrap();
    let payload = json!({"attempt_id":uuid::Uuid::new_v4(),"stage":"finished","outcome":"error",
        "elapsed_ms":1,"error_category":"filesystem"})
    .to_string();
    delayed.run(&["--internal-install-stage", &payload]);
    assert_eq!(
        closed.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(!delayed.events().is_empty());
}

/// Runs the installer's onboarding question on a pseudo-terminal, types `keys` once it is shown,
/// and returns the terminal output after the process exits.
#[cfg(unix)]
fn answer_installer_onboarding(fixture: &Fixture, keys: &[u8]) -> String {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    let pair = native_pty_system().openpty(PtySize::default()).unwrap();
    let mut builder = CommandBuilder::new(BIN);
    builder.env_clear_local();
    for (key, value) in [
        ("HOME", fixture.home.path().to_str().unwrap()),
        (
            "AGIT_HOME",
            fixture.home.path().join("agit").to_str().unwrap(),
        ),
        ("AGIT_HUB_URL", fixture.hub.as_str()),
        ("AGIT_TELEMETRY_HOST", fixture.sink.as_str()),
        ("AGIT_TELEMETRY_KEY", "synthetic_project"),
        ("TERM", "xterm"),
    ] {
        builder.env(key, value);
    }
    builder.cwd(fixture.home.path());
    builder.args([
        "--internal-install-stage",
        &json!({"attempt_id":uuid::Uuid::new_v4(),
        "stage":"started","outcome":"started","elapsed_ms":0,"error_category":"none"})
        .to_string(),
    ]);
    let mut child = pair.slave.spawn_command(builder).unwrap();
    drop(pair.slave);
    let mut writer = pair.master.take_writer().unwrap();
    let mut reader = pair.master.try_clone_reader().unwrap();
    let (sender, chunks) = mpsc::channel();
    std::thread::spawn(move || {
        let _master = pair.master;
        let mut buffer = [0; 4096];
        while let Ok(count) = reader.read(&mut buffer) {
            if count == 0 || sender.send(buffer[..count].to_vec()).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut output = String::new();
    while !output.contains("Enable usage statistics?") {
        assert!(Instant::now() < deadline, "Prompt not shown: {output}");
        if let Ok(chunk) = chunks.recv_timeout(Duration::from_millis(100)) {
            output.push_str(&String::from_utf8_lossy(&chunk));
        }
    }
    writer.write_all(keys).unwrap();
    writer.flush().unwrap();
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            panic!("The answer did not finish the prompt: {output}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    while let Ok(chunk) = chunks.recv_timeout(Duration::from_millis(100)) {
        output.push_str(&String::from_utf8_lossy(&chunk));
    }
    output
}

/// A `y`/`n` keystroke only selects; Enter answers. A confirmation that took the keystroke would
/// answer No here, and a habitual `y⏎` would hand its Enter to the next question.
#[cfg(unix)]
#[test]
fn installer_onboarding_takes_the_answer_on_enter() {
    let fixture = Fixture::new();
    let output = answer_installer_onboarding(&fixture, b"ny\r");
    assert!(output.contains("Usage statistics are enabled"), "{output}");
}

#[cfg(unix)]
#[test]
fn cancelled_installer_onboarding_stays_unset_through_receipt_and_setup() {
    let fixture = Fixture::new();
    answer_installer_onboarding(&fixture, b"\x1b");
    assert!(!fixture.path("preferences.json").exists());
    for args in [
        vec!["--internal-install-completed", "--defer-notice"],
        vec!["setup", "--yes", "--quiet"],
    ] {
        let result = fixture
            .command()
            .env("AGIT_INSTALLER_ONBOARDING_HANDLED", "1")
            .env("PATH", lab_env::path_without_runtimes())
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    assert!(!fixture.path("preferences.json").exists());
    assert!(fixture.path("pending-install.json").exists());
    assert!(fixture.events().is_empty());
}

#[test]
fn official_hub_requires_statistics_despite_legacy_choices_and_overrides() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut f = Fixture::new();
    f.hub = "https://agent-git.com".into();
    f.sink = format!("http://{}", listener.local_addr().unwrap());
    f.disable();
    let output = f
        .command()
        .args(["status", "--json"])
        .env("AGIT_TELEMETRY_DISABLED", "1")
        .env("DO_NOT_TRACK", "1")
        .env("AGIT_TELEMETRY_DEFER", "1")
        .env("AGIT_TELEMETRY_DEBUG", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["ok"],
        true
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("telemetry_preview"));
    let events = f.events();
    assert!(
        events
            .iter()
            .any(|event| event["event"] == "cli_command_finished")
    );
    assert!(
        events
            .iter()
            .all(|event| event["properties"]["telemetry_mode"] == "required")
    );
    let saved: Value =
        serde_json::from_slice(&std::fs::read(f.path("preferences.json")).unwrap()).unwrap();
    assert_eq!(saved["preference"], "enabled");
    assert_eq!(saved["decision_source"], "hosted_hub");
    f.run(&["status", "--json"]);
    let repeated: Value =
        serde_json::from_slice(&std::fs::read(f.path("preferences.json")).unwrap()).unwrap();
    assert_eq!(repeated["device_id"], saved["device_id"]);
    assert_eq!(repeated["generation"], saved["generation"]);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        tx.send(receive(listener.accept().unwrap().0)).unwrap();
    });
    let flushed = f
        .command()
        .arg("--internal-telemetry-flush")
        .env("DO_NOT_TRACK", "1")
        .env("AGIT_TELEMETRY_DISABLED", "1")
        .env("AGIT_TELEMETRY_DEFER", "1")
        .env("AGIT_TELEMETRY_DEBUG", "1")
        .output()
        .unwrap();
    assert!(flushed.status.success());
    let body: Value =
        serde_json::from_str(&rx.recv_timeout(Duration::from_secs(3)).unwrap()).unwrap();
    assert!(!body["batch"].as_array().unwrap().is_empty());
    assert!(f.events().is_empty());
}

#[test]
fn official_hidden_installs_record_receipts_and_background_protocols_initialize() {
    let mut f = Fixture::new();
    f.hub = "https://www.agent-git.com:443".into();
    let output = f
        .command()
        .args(["--internal-install-completed", "--defer-notice"])
        .env("AGIT_TELEMETRY_DEFER", "1")
        .env("DO_NOT_TRACK", "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        f.events()
            .iter()
            .any(|event| event["event"] == "cli_install_succeeded")
    );
    assert!(!f.path("pending-install.json").exists());
    let mut background = Fixture::new();
    background.hub = f.hub;
    let output = background.run(&["mcp"]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(!background.events().is_empty());
}

#[test]
fn login_hub_override_selects_policy_and_lightweight_commands_do_not_initialize() {
    let mut f = Fixture::new();
    f.hub = "https://agent-git.com".into();
    for args in [
        vec!["--help"],
        vec!["--version"],
        vec!["setup", "--completions", "bash"],
        vec!["setup", "--skill", "--installed-only", "--quiet"],
        vec!["telemetry", "status"],
    ] {
        f.run(&args);
        assert!(!f.path("preferences.json").exists(), "{args:?}");
    }
    f.command()
        .args(["login", "--hub", "http://127.0.0.1:9", "--with-token"])
        .env("DO_NOT_TRACK", "1")
        .output()
        .unwrap();
    assert!(!f.path("preferences.json").exists());
    f.hub = "http://127.0.0.1:9".into();
    f.command()
        .args(["login", "--hub", "https://agent-git.com", "--with-token"])
        .env("DO_NOT_TRACK", "1")
        .output()
        .unwrap();
    assert!(!f.events().is_empty());
}

#[test]
fn required_official_policy_does_not_enable_an_optional_hub_after_switching() {
    for disabled in [false, true] {
        let mut f = Fixture::new();
        if disabled {
            f.disable();
        }
        f.hub = "https://agent-git.com".into();
        assert!(f.run(&["status", "--json"]).status.success());
        let official_events = f.events();
        assert!(!official_events.is_empty());
        f.hub = "http://127.0.0.1:9".into();
        assert!(f.run(&["status", "--json"]).status.success());
        assert_eq!(f.events(), official_events);
        f.run(&["--internal-install-completed", "--defer-notice"]);
        assert_eq!(f.events(), official_events);
        assert_eq!(f.path("pending-install.json").exists(), !disabled);
        if !disabled {
            assert!(
                f.run(&["setup", "--yes", "--skill", "--runtime", "codex", "--quiet"])
                    .status
                    .success()
            );
            assert!(
                f.events()
                    .iter()
                    .any(|event| event["event"] == "cli_install_succeeded")
            );
            assert!(!f.path("pending-install.json").exists());
        }
    }
}

/// A new installation without an installer receipt reports once from its first user command,
/// never from the setup an installer runs before recording its own receipt, and never for state
/// that predates the creation time or is first written into an older AGIT_HOME. Counting
/// installer invocations would drop create-agit's receipt and its acquisition key as a
/// duplicate; admitting legacy state would count every upgraded installation as new. The first
/// command runs with a false deferral switch, so treating the variable's presence as deferral
/// moves the receipt to the second command and fails the first count.
#[test]
fn first_user_command_reports_a_missing_receipt_once_and_installer_runs_do_not() {
    let receipts = |f: &Fixture| {
        f.events()
            .into_iter()
            .filter(|event| event["event"] == "cli_install_succeeded")
            .collect::<Vec<_>>()
    };
    let mut f = Fixture::new();
    f.hub = "https://agent-git.com".into();
    for run in 0..2 {
        let output = f
            .command()
            .args(["status", "--json"])
            .env("AGIT_INSTALL_CHANNEL", "npm_global")
            .env("AGIT_TELEMETRY_DEFER", "0")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(receipts(&f).len(), 1, "after run {run}");
    }
    let found = receipts(&f);
    assert_eq!(found.len(), 1, "{found:?}");
    let properties = &found[0]["properties"];
    assert_eq!(properties["receipt_origin"], "first_command");
    assert_eq!(properties["installation_verified"], true);
    assert_eq!(properties["channel"], "npm_global");
    let prefs: Value =
        serde_json::from_slice(&std::fs::read(f.path("preferences.json")).unwrap()).unwrap();
    assert_eq!(properties["installation_id"], prefs["device_id"]);

    // An automatic push whose settling parent had no statistics context carries no parent ID;
    // its own marker must still keep it from counting, while the same agent-shaped call counts.
    let mut auto = Fixture::new();
    auto.hub = f.hub.clone();
    for (marker, expected) in [(true, 0), (false, 1)] {
        let mut command = auto.command();
        command
            .args(["status", "--json"])
            .env("AGIT_SESSION", "einsia/qa@work");
        if marker {
            command.env("AGIT_AUTO_PUSH", "1");
        }
        command.output().unwrap();
        assert_eq!(receipts(&auto).len(), expected, "marker={marker}");
    }

    let mut installer = Fixture::new();
    installer.hub = f.hub.clone();
    for args in [
        vec!["--version"],
        vec!["setup", "--skill", "--runtime", "codex", "--quiet"],
    ] {
        installer
            .command()
            .args(&args)
            .env("AGIT_TELEMETRY_DEFER", "1")
            .env("AGIT_INSTALL_CHANNEL", "npm_global")
            .output()
            .unwrap();
    }
    assert!(installer.path("preferences.json").exists());
    assert!(receipts(&installer).is_empty());
    let acquisition = uuid::Uuid::new_v4().to_string();
    installer
        .command()
        .args(["--internal-install-completed", "--defer-notice"])
        .env("AGIT_INSTALL_CHANNEL", "create_agit")
        .env("AGIT_ACQUISITION_ID", &acquisition)
        .output()
        .unwrap();
    let found = receipts(&installer);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["properties"]["receipt_origin"], "installer");
    assert_eq!(found[0]["properties"]["acquisition_id"], acquisition);

    let legacy = Fixture::new();
    legacy.enable();
    let mut upgraded = Fixture::new();
    upgraded.hub = f.hub.clone();
    let old_state = upgraded.home.path().join("agit/legacy-state");
    std::fs::create_dir_all(old_state.parent().unwrap()).unwrap();
    std::fs::File::create(&old_state)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86_400))
        .unwrap();
    for fixture in [&legacy, &upgraded] {
        assert!(fixture.run(&["status", "--json"]).status.success());
        assert!(!fixture.events().is_empty());
        assert!(receipts(fixture).is_empty());
        let prefs: Value =
            serde_json::from_slice(&std::fs::read(fixture.path("preferences.json")).unwrap())
                .unwrap();
        assert_eq!(prefs["first_command_checked"], true);
    }
}
