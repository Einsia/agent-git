//! A branch a project opens for a captured session records, in its own session metadata, the
//! conversation that opened it, so the project's capture rule applies to the branch whatever it is
//! named and on whichever machine it is read. From the CLI entry point this pins that the import a
//! project runs writes that record on the line's first settled turn, also when the capture began
//! before that turn was finished, that a later settlement keeps it, and that a line the user opens
//! (an import of their own, a fork of the capture) has none: such a line is not judged by the
//! opener of another.

#[path = "support/lab_env.rs"]
mod lab_env;

use lab_env::LabEnv;
use sha2::{Digest as _, Sha256};
use std::process::Command;
use std::{fs, io::Write as _};

const CAPTURED: &str = "aaaaaaaa-0000-4000-8000-000000000041";
const IMPORTED: &str = "bbbbbbbb-0000-4000-8000-000000000042";
const HUB: &str = "http://127.0.0.1:1";

struct Lab {
    _tmp: tempfile::TempDir,
    home: std::path::PathBuf,
    agit_home: std::path::PathBuf,
    work: std::path::PathBuf,
}

impl Lab {
    fn new() -> Lab {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let agit_home = tmp.path().join("agit");
        let work = tmp.path().join("work");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        // The author comes from the credentials; the Hub is unreachable, so nothing leaves.
        let cred = agit::infra::credentials::HubCredential {
            account_id: None,
            username: "me".into(),
            email: None,
            hub: Some(HUB.into()),
            access_token: "fake".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_token: "fake".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        };
        let key = agit::infra::config::hub_host_key(HUB).unwrap();
        agit::infra::credentials::save_at(
            &agit_home.join("credentials").join(format!("{key}.json")),
            &cred,
        )
        .unwrap();
        Lab {
            _tmp: tmp,
            home,
            agit_home,
            work,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command
            .current_dir(&self.work)
            .env_clear_local()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("AGIT_HOME", &self.agit_home)
            .env("AGIT_HUB_URL", HUB)
            .env("AGIT_YES", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0");
        command
    }

    fn run(&self, args: &[&str]) -> String {
        let out = self.command().args(args).output().unwrap();
        assert!(
            out.status.success(),
            "`agit {}` failed:\n{}{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Appends records to the session's Claude Code transcript.
    fn append(&self, session: &str, bodies: &[serde_json::Value]) {
        let path = self
            .home
            .join(".claude")
            .join("projects")
            .join(agit::adapter::claude_code::slug_for(&self.work))
            .join(format!("{session}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let written = fs::read_to_string(&path).map_or(0, |text| text.lines().count());
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        for (i, body) in bodies.iter().enumerate() {
            let n = written + i;
            let mut record = serde_json::json!({
                "sessionId": session, "cwd": self.work,
                "uuid": format!("{session}-{n}"),
                "timestamp": format!("2026-10-26T11:00:{n:02}.000Z"),
            });
            record
                .as_object_mut()
                .unwrap()
                .extend(body.as_object().unwrap().clone());
            writeln!(file, "{record}").unwrap();
        }
    }

    /// Appends finished turns to the session's Claude Code transcript.
    fn turns(&self, session: &str, prompts: &[&str]) {
        let bodies: Vec<_> = prompts.iter().flat_map(|p| [prompt(p), reply()]).collect();
        self.append(session, &bodies);
    }

    fn meta_at(&self, branch: &str) -> serde_json::Value {
        let out = Command::new("git")
            .args([
                "cat-file",
                "-p",
                &format!("refs/heads/{branch}:session/meta.json"),
            ])
            .current_dir(self.agit_home.join("repos/me/qa"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn capture_at(&self, branch: &str) -> serde_json::Value {
        self.meta_at(branch)["capture"].clone()
    }
}

fn prompt(text: &str) -> serde_json::Value {
    serde_json::json!({"type": "user", "message": {"role": "user", "content": text}})
}

fn reply() -> serde_json::Value {
    serde_json::json!({"type": "assistant", "message": {"role": "assistant",
        "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"}})
}

#[test]
fn a_project_capture_records_its_opener_in_the_line_it_opens() {
    let lab = Lab::new();
    lab.run(&["init", "qa"]);
    let capture = [
        "import",
        CAPTURED,
        "--from",
        "claude-code",
        "--into",
        "me/qa@add-a-dark-mode-toggle-1a2b",
        "--independent",
        "--project-capture",
    ];
    // A session start can capture a conversation before its first turn is finished.
    lab.append(CAPTURED, &[prompt("add a dark mode toggle")]);
    lab.run(&capture);
    assert!(lab.meta_at("add-a-dark-mode-toggle-1a2b")["turn"].is_null());
    lab.append(CAPTURED, &[reply()]);
    lab.run(&capture);
    let opener = serde_json::json!({"runtime": "claude-code", "session": CAPTURED});
    assert_eq!(lab.capture_at("add-a-dark-mode-toggle-1a2b"), opener);

    lab.turns(CAPTURED, &["make it follow the system theme"]);
    lab.run(&["commit", "me/qa@add-a-dark-mode-toggle-1a2b"]);
    assert_eq!(lab.capture_at("add-a-dark-mode-toggle-1a2b"), opener);

    lab.run(&["fork", "me/qa@add-a-dark-mode-toggle-1a2b", "-b", "variant"]);
    assert!(lab.capture_at("variant").is_null());

    lab.turns(IMPORTED, &["sketch the release notes"]);
    lab.run(&[
        "import",
        IMPORTED,
        "--from",
        "claude-code",
        "--into",
        "me/qa@notes",
        "--independent",
    ]);
    assert!(lab.capture_at("notes").is_null());
}

/// An IDE import can seed a fresh CLI conversation without treating the IDE's
/// native ID as an agy trajectory or taking over its active branch.
#[test]
fn antigravity_ide_import_hands_an_unclaimed_view_to_agy() {
    let lab = Lab::new();
    lab.run(&["init", "qa"]);
    let path = lab
        .home
        .join(".gemini/antigravity-ide/brain")
        .join(IMPORTED)
        .join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let fixture = include_str!("fixtures/agy-1.5.20-resumed.jsonl");
    fs::write(
        &path,
        fixture.lines().take(4).collect::<Vec<_>>().join("\n") + "\n",
    )
    .unwrap();
    lab.run(&[
        "import",
        IMPORTED,
        "--from",
        "antigravity-ide",
        "--link-only",
    ]);
    lab.run(&[
        "import",
        IMPORTED,
        "--from",
        "antigravity",
        "--independent",
        "--into",
        "me/qa@ide",
    ]);
    assert_eq!(lab.meta_at("ide")["turn"], 1);
    fs::write(path, fixture).unwrap();
    lab.run(&["commit", "me/qa@ide"]);
    assert_eq!(lab.meta_at("ide")["turn"], 2);
    lab.run(&["setup", "--runtime", "agy", "--hooks"]);
    let claimed = lab
        .command()
        .args(["resume", "me/qa@ide", "--as", "agy", "--no-launch"])
        .output()
        .unwrap();
    assert!(!claimed.status.success(), "{claimed:?}");
    lab.run(&["fork", "me/qa@ide", "-b", "handoff"]);
    let launch = lab.run(&["resume", "me/qa@handoff", "--as", "agy", "--no-launch"]);
    assert!(launch.contains("AGIT_AGY_HANDOFF="), "{launch}");
    assert!(!launch.contains("--conversation"), "{launch}");
}

#[test]
fn agy_continues_the_original_tool_conversation_and_settles_the_resumed_turn_once() {
    let lab = Lab::new();
    let native = lab.home.join(".gemini/antigravity-cli");
    let path = native
        .join("brain")
        .join(CAPTURED)
        .join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::create_dir_all(native.join("conversations")).unwrap();
    fs::write(
        native.join("conversations").join(format!("{CAPTURED}.db")),
        [],
    )
    .unwrap();
    let db = rusqlite::Connection::open(native.join("conversation_summaries.db")).unwrap();
    db.execute_batch("CREATE TABLE conversation_summaries(conversation_id TEXT,workspace_uris TEXT,parent_conversation_id TEXT,title TEXT,last_modified_time TEXT)").unwrap();
    db.execute(
        "INSERT INTO conversation_summaries VALUES(?,?,'','','')",
        [
            CAPTURED,
            &serde_json::json!([url::Url::from_directory_path(&lab.work).unwrap().as_str()])
                .to_string(),
        ],
    )
    .unwrap();
    let fixture = include_str!("fixtures/agy-1.5.20-resumed.jsonl");
    let first = fixture.lines().take(4).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(&path, first).unwrap();
    let adapter = agit::adapter::get("agy").unwrap();
    let parsed = adapter.parse(fixture).unwrap();
    assert!(
        parsed
            .events
            .iter()
            .any(|event| event.tool.as_deref() == Some("read_file"))
    );
    assert!(
        parsed
            .events
            .iter()
            .any(|event| event.kind == agit::adapter::EventKind::ToolResult
                && event.text.as_deref().unwrap().contains("amber"))
    );
    let saved = agit::domain::transcript::wrap_lines(
        fixture,
        adapter.id(),
        &format!("agit-{}", "a".repeat(40)),
    );
    let (converted, _) = agit::domain::transcript::display::render_native(
        &saved,
        "claude-code",
        CAPTURED,
        &lab.work,
    )
    .unwrap();
    let rows: Vec<serde_json::Value> = converted
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let blocks: Vec<_> = rows
        .iter()
        .filter_map(|row| row["message"]["content"].as_array())
        .flatten()
        .collect();
    let call = blocks
        .iter()
        .find(|block| block["type"] == "tool_use")
        .unwrap();
    assert_eq!(call["name"], "read_file");
    assert_eq!(call["input"]["Path"], "\"/workspace/marker.txt\"");
    let evidence = blocks
        .iter()
        .find_map(|block| {
            block["text"]
                .as_str()
                .filter(|body| body.starts_with("[Antigravity CLI tool output without a call ID]"))
        })
        .unwrap();
    assert!(evidence.ends_with("1: amber"));
    assert_eq!(converted.matches("1: amber").count(), 1);
    lab.run(&["init", "qa"]);
    let repo = agit::domain::repo::Repo::open(lab.agit_home.join("repos/me/qa")).unwrap();
    let identity = agit::hub::identity::RemoteIdentity::new(HUB, IMPORTED).unwrap();
    agit::hub::identity::pin(&repo, &identity).unwrap();
    let root = lab.work.canonicalize().unwrap();
    let key = hex::encode(Sha256::digest(root.to_string_lossy().as_bytes()));
    let projects = lab.agit_home.join("projects");
    fs::create_dir_all(&projects).unwrap();
    fs::write(
        projects.join(format!("{}.json", &key[..24])),
        serde_json::json!({
            "root": root, "repository": "me/qa", "identity": identity, "account": "me",
            "enabled": true, "auto_upload": true, "history": "none", "excluded": []
        })
        .to_string(),
    )
    .unwrap();
    let mut payload: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/agy-1.5.20-stop.json")).unwrap();
    for field in ["artifactDirectoryPath", "transcriptPath"] {
        let relative = payload[field]
            .as_str()
            .unwrap()
            .strip_prefix("/home/tester/")
            .unwrap();
        payload[field] = serde_json::json!(lab.home.join(relative));
    }
    payload["cwd"] = serde_json::json!(lab.work);
    payload["workspacePaths"] = serde_json::json!([lab.work]);
    fs::write(
        path.with_file_name("transcript_full.jsonl"),
        "full log only",
    )
    .unwrap();
    let stop = |payload: &serde_json::Value| {
        let mut child = lab
            .command()
            .env("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")
            .args(["hooks", "settle", "--runtime", "antigravity-cli"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(child.stdin.take().unwrap(), payload).unwrap();
        assert!(child.wait().unwrap().success());
        lab.run(&["project", "recover", "."]);
    };
    stop(&payload);
    let status: serde_json::Value = serde_json::from_str(&lab.run(&["status", "--json"])).unwrap();
    let item = &status["result"]["value"]["sessions"]["items"][0];
    assert_eq!(item["session_id"], CAPTURED, "{status}");
    let branch = item["branch"].as_str().unwrap();
    fs::write(&path, fixture).unwrap();
    let mut busy = payload.clone();
    busy["fullyIdle"] = false.into();
    stop(&busy);
    let mut wrong_session = payload.clone();
    wrong_session["conversationId"] = IMPORTED.into();
    stop(&wrong_session);
    assert_eq!(lab.meta_at(branch)["turn"], 1);
    let renamed = lab.work.with_file_name("renamed");
    fs::rename(&lab.work, &renamed).unwrap();
    let output = lab
        .command()
        .current_dir(&renamed)
        .args([
            "resume",
            &format!("me/qa@{branch}"),
            "--as",
            "agy",
            "--no-launch",
            "--cwd",
            ".",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let resumed = String::from_utf8(output.stdout).unwrap();
    assert!(
        resumed.contains(&format!("agy --conversation {CAPTURED}"))
            && resumed.contains(renamed.canonicalize().unwrap().to_str().unwrap())
            && resumed.contains(&format!("me/qa@{branch}")),
        "{resumed}"
    );
    let mut moved = payload.clone();
    moved["workspacePaths"] = serde_json::json!([lab.work, renamed]);
    let mut child = lab
        .command()
        .current_dir(&renamed)
        .args(["hooks", "settle", "--runtime", "agy"])
        .env("AGIT_TEST_STOP_SPAWN_FAIL", "1")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    serde_json::to_writer(child.stdin.take().unwrap(), &moved).unwrap();
    assert!(child.wait().unwrap().success());
    let store = agit::domain::store::Store::at(lab.agit_home.join("store"));
    let queue = agit::domain::stop_requests::for_session(&store, "antigravity-cli", CAPTURED);
    let recovered = lab
        .command()
        .current_dir(&renamed)
        .args([
            "hooks",
            "recover",
            queue.directory().file_name().unwrap().to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(recovered.status.success(), "{recovered:?}");
    assert_eq!(lab.meta_at(branch)["turn"], 2);
    fs::rename(&renamed, &lab.work).unwrap();
    let tip = lab.meta_at(branch);
    stop(&payload);
    assert_eq!(lab.meta_at(branch), tip);
    assert_eq!(tip["turn"], 2);
    let second = Lab::new();
    second.run(&["init", "qa"]);
    let clone = agit::domain::repo::Repo::open(second.agit_home.join("repos/me/qa")).unwrap();
    let dictionary = agit::domain::secret_filter::RepositoryDictionary::open(clone.root()).unwrap();
    let marker = "Amber. Here is how to grow tea.";
    dictionary
        .block_add("test marker", zeroize::Zeroizing::new(marker.into()), false)
        .unwrap();
    let protected = dictionary
        .protect_text(marker, &agit::domain::secret_filter::Matcher::empty())
        .unwrap()
        .text;
    assert!(!protected.contains(marker));
    let interrupted = concat!(
        "{\"step_index\":7,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"<USER_REQUEST>\\nDescribe how to grow tea.\\n</USER_REQUEST>\"}\n",
        "{\"step_index\":8,\"source\":\"SYSTEM\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"Background tasks stopped on restart.\"}\n",
        "{\"step_index\":9,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"<USER_REQUEST>\\nInclude the marker.\\n</USER_REQUEST>\"}\n",
        "{\"step_index\":10,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"Amber. Here is how to grow tea.\"}\n",
    );
    let missing = "{{AGIT_SECRET_V1:00000000-0000-4000-8000-000000000001:sec_00000000000000000000000000000001}}";
    let interrupted = interrupted.replace(marker, &format!("{protected} {missing}"));
    fs::write(&path, format!("{fixture}{interrupted}")).unwrap();
    stop(&payload);
    assert_eq!(lab.meta_at(branch)["turn"], 3);
    let events = adapter.parse(&interrupted).unwrap().events;
    assert!(events.iter().any(
        |event| event.kind == agit::adapter::EventKind::UserInterjection
            && event.text.as_deref() == Some("Include the marker.")
    ));

    second.run(&["setup", "--runtime", "agy"]);
    clone
        .git(&[
            "fetch",
            repo.root().to_str().unwrap(),
            &format!("refs/heads/{branch}:refs/heads/{branch}"),
        ])
        .unwrap();
    let launch = second
        .command()
        .args([
            "resume",
            &format!("me/qa@{branch}"),
            "--as",
            "agy",
            "--no-launch",
        ])
        .output()
        .unwrap();
    assert!(launch.status.success(), "{launch:?}");
    let diagnostic = String::from_utf8(launch.stderr).unwrap();
    assert!(diagnostic.contains("no local dictionary entry"));
    let prepared = String::from_utf8(launch.stdout).unwrap();
    assert!(!prepared.contains(marker) && !diagnostic.contains(marker));
    let ticket = prepared
        .split_once("AGIT_AGY_HANDOFF=")
        .unwrap()
        .1
        .split(';')
        .next()
        .unwrap()
        .trim_matches('\'');
    let new_path = second
        .home
        .join(".gemini/antigravity-cli/brain")
        .join(IMPORTED)
        .join(".system_generated/logs/transcript.jsonl");
    let start = |cwd: &std::path::Path| {
        let mut child = second
            .command()
            .args(["hooks", "ingest", "--runtime", "agy"])
            .env("AGIT_AGY_HANDOFF", ticket)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(child.stdin.take().unwrap(), &serde_json::json!({"conversationId":IMPORTED,"workspacePaths":[cwd],"transcriptPath":new_path,"hookEventName":"SessionStart"})).unwrap();
        serde_json::from_slice::<serde_json::Value>(&child.wait_with_output().unwrap().stdout)
            .unwrap()
    };
    assert!(start(&lab.work)["injectSteps"][0]["userMessage"].is_null());
    let context = start(&second.work);
    assert!(
        context["injectSteps"][0]["userMessage"]
            .as_str()
            .unwrap()
            .contains(&format!("{marker} {missing}"))
    );
    assert!(start(&second.work)["injectSteps"][0]["userMessage"].is_null());
    fs::create_dir_all(new_path.parent().unwrap()).unwrap();
    fs::write(
        new_path,
        fixture.lines().take(4).collect::<Vec<_>>().join("\n") + "\n",
    )
    .unwrap();
    second.run(&["commit", &format!("me/qa@{branch}")]);
    assert_eq!(second.meta_at(branch)["turn"], 4);
    let overview = lab.run(&[]);
    assert!(overview.contains("Antigravity CLI"), "{overview}");
    let folder: serde_json::Value = serde_json::from_str(&lab.run(&["--json"])).unwrap();
    assert_eq!(
        folder["result"]["value"]["recent"][0]["session_id"], CAPTURED,
        "{folder}"
    );
}

/// An Antigravity IDE Stop settles into the enabled project both when no summary database exists
/// and when the summary database records multiple workspace roots, while rejecting a Stop that
/// names a directory outside the indexed workspace set. A wrong implementation that drops IDE
/// workspace evidence before admission or accepts an unindexed wrong folder fails here.
#[test]
fn antigravity_ide_stop_captures_unindexed_and_multi_root_sessions_and_rejects_wrong_folder() {
    let lab = Lab::new();
    let other_work = lab.work.with_file_name("other-work");
    let wrong_work = lab.work.with_file_name("wrong-work");
    fs::create_dir_all(&other_work).unwrap();
    fs::create_dir_all(&wrong_work).unwrap();

    lab.run(&["init", "qa"]);
    let repo = agit::domain::repo::Repo::open(lab.agit_home.join("repos/me/qa")).unwrap();
    let identity = agit::hub::identity::RemoteIdentity::new(HUB, IMPORTED).unwrap();
    agit::hub::identity::pin(&repo, &identity).unwrap();
    let root = lab.work.canonicalize().unwrap();
    let key = hex::encode(Sha256::digest(root.to_string_lossy().as_bytes()));
    let projects = lab.agit_home.join("projects");
    fs::create_dir_all(&projects).unwrap();
    fs::write(
        projects.join(format!("{}.json", &key[..24])),
        serde_json::json!({
            "root": root, "repository": "me/qa", "identity": identity, "account": "me",
            "enabled": true, "auto_upload": true, "history": "none", "excluded": []
        })
        .to_string(),
    )
    .unwrap();

    let fixture = include_str!("fixtures/agy-1.5.20-resumed.jsonl");
    let first_turn = fixture.lines().take(4).collect::<Vec<_>>().join("\n") + "\n";

    // Unindexed Antigravity 2.0 session (no conversation_summaries.db).
    let app_tx = lab
        .home
        .join(".gemini/antigravity/brain")
        .join(CAPTURED)
        .join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(app_tx.parent().unwrap()).unwrap();
    fs::write(&app_tx, &first_turn).unwrap();
    fs::write(app_tx.with_file_name("transcript_full.jsonl"), "full log").unwrap();

    let run_stop = |payload: &serde_json::Value, cwd: &std::path::Path| {
        let mut child = lab
            .command()
            .current_dir(cwd)
            .env("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")
            .args(["hooks", "settle", "--runtime", "antigravity"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        serde_json::to_writer(child.stdin.take().unwrap(), payload).unwrap();
        assert!(child.wait().unwrap().success());
        lab.run(&["project", "recover", "."]);
    };

    run_stop(
        &serde_json::json!({
            "hookEventName": "Stop",
            "fullyIdle": true,
            "conversationId": CAPTURED,
            "transcriptPath": app_tx.with_file_name("transcript_full.jsonl"),
            "workspacePaths": [&lab.work],
            "cwd": &lab.work,
        }),
        &lab.work,
    );
    let status: serde_json::Value = serde_json::from_str(&lab.run(&["status", "--json"])).unwrap();
    let unindexed_item = status["result"]["value"]["sessions"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["session_id"] == CAPTURED)
        .unwrap_or_else(|| panic!("unindexed IDE session was not adopted: {status}"));
    assert_eq!(unindexed_item["runtime"], "antigravity-ide");
    let unindexed_branch = unindexed_item["branch"].as_str().unwrap();
    assert_eq!(lab.meta_at(unindexed_branch)["turn"], 1);

    // Multi-root indexed Antigravity IDE session.
    let ide_root = lab.home.join(".gemini/antigravity-ide");
    let ide_tx = ide_root
        .join("brain")
        .join(IMPORTED)
        .join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(ide_tx.parent().unwrap()).unwrap();
    fs::write(&ide_tx, &first_turn).unwrap();
    fs::write(ide_tx.with_file_name("transcript_full.jsonl"), "full log").unwrap();
    let db = rusqlite::Connection::open(ide_root.join("conversation_summaries.db")).unwrap();
    db.execute_batch("CREATE TABLE conversation_summaries(conversation_id TEXT,workspace_uris TEXT,parent_conversation_id TEXT,title TEXT,last_modified_time TEXT)").unwrap();
    db.execute(
        "INSERT INTO conversation_summaries VALUES(?,?,'','','')",
        [
            IMPORTED,
            &serde_json::json!([
                url::Url::from_directory_path(&other_work).unwrap().as_str(),
                url::Url::from_directory_path(&wrong_work).unwrap().as_str(),
            ])
            .to_string(),
        ],
    )
    .unwrap();

    // Even when targeting the enabled project folder, a Stop whose directory is outside the
    // indexed workspace set must be refused.
    run_stop(
        &serde_json::json!({
            "hookEventName": "Stop",
            "fullyIdle": true,
            "conversationId": IMPORTED,
            "transcriptPath": ide_tx.with_file_name("transcript_full.jsonl"),
            "workspacePaths": [&lab.work],
            "cwd": &lab.work,
        }),
        &lab.work,
    );
    let after_wrong: serde_json::Value =
        serde_json::from_str(&lab.run(&["status", "--json"])).unwrap();
    assert!(
        !after_wrong["result"]["value"]["sessions"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["session_id"] == IMPORTED),
        "Stop for a directory outside indexed workspaces must not be adopted: {after_wrong}"
    );

    // Once the indexed workspace set includes the enabled folder alongside another root, a
    // multi-root Stop whose cwd selects the enabled folder settles.
    db.execute(
        "UPDATE conversation_summaries SET workspace_uris=? WHERE conversation_id=?",
        [
            &serde_json::json!([
                url::Url::from_directory_path(&other_work).unwrap().as_str(),
                url::Url::from_directory_path(&lab.work).unwrap().as_str(),
            ])
            .to_string(),
            IMPORTED,
        ],
    )
    .unwrap();
    run_stop(
        &serde_json::json!({
            "hookEventName": "Stop",
            "fullyIdle": true,
            "conversationId": IMPORTED,
            "transcriptPath": ide_tx.with_file_name("transcript_full.jsonl"),
            "workspacePaths": [&other_work, &lab.work],
            "cwd": &lab.work,
        }),
        &lab.work,
    );
    let after_multi: serde_json::Value =
        serde_json::from_str(&lab.run(&["status", "--json"])).unwrap();
    let multi_item = after_multi["result"]["value"]["sessions"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["session_id"] == IMPORTED)
        .unwrap_or_else(|| panic!("multi-root IDE session was not adopted: {after_multi}"));
    assert_eq!(multi_item["runtime"], "antigravity-ide");
    let multi_branch = multi_item["branch"].as_str().unwrap();
    assert_eq!(lab.meta_at(multi_branch)["turn"], 1);
}
