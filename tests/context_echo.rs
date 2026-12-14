//! Target notices describe verified CLI selections without becoming part of exported data.

#[path = "support/lab_env.rs"]
mod lab_env;

#[path = "support/codex_config_fixture.rs"]
mod codex_config_fixture;

use agit::domain::{meta, repo::Repo, storage, transcript};
use lab_env::LabEnv;
use serde_json::Value;
use sha2::{Digest, Sha256};
#[cfg(any(unix, all(windows, target_env = "msvc")))]
use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const REPO: &str = "alice/context";
const SELECTED: &str = "alice/context@selected";
const NEWEST: &str = "alice/context@newest";
const RUNTIME_ID: &str = "aaaaaaaa-0000-4000-8000-000000000001";

struct Lab {
    temporary: tempfile::TempDir,
    home: PathBuf,
    store: PathBuf,
    work: PathBuf,
    repo: Repo,
    first_sha: String,
    selected_sha: String,
    first_raw: String,
    second_raw: String,
}

impl Lab {
    fn new() -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path().join("home");
        let store = temporary.path().join("agit");
        let work = temporary.path().join("work");
        for path in [&home, &work, &temporary.path().join("empty-git-template")] {
            fs::create_dir_all(path).unwrap();
        }
        let mut lab = Self {
            repo: Repo::at(store.join("repos").join(REPO)),
            temporary,
            home,
            store,
            work: work.canonicalize().unwrap(),
            first_sha: String::new(),
            selected_sha: String::new(),
            first_raw: native_turn("SELECTED-FIRST"),
            second_raw: native_turn("SELECTED-SECOND"),
        };
        lab.initialize(&lab.repo);
        lab.git(&lab.repo, &["switch", "-q", "-c", "selected", "main"]);
        lab.first_sha = lab.settle(
            &lab.repo,
            1,
            &lab.first_raw,
            &lab.first_raw,
            "SELECTED-FIRST",
            "2020-01-01T00:00:00Z",
        );
        lab.selected_sha = lab.settle(
            &lab.repo,
            2,
            &format!("{}{}", lab.first_raw, lab.second_raw),
            &lab.second_raw,
            "SELECTED-SECOND",
            "2021-01-01T00:00:00Z",
        );
        lab.git(&lab.repo, &["switch", "-q", "-c", "newest", "main"]);
        let newest = native_turn("UNSELECTED-NEWEST");
        lab.settle(
            &lab.repo,
            1,
            &newest,
            &newest,
            "UNSELECTED-NEWEST",
            "2030-01-01T00:00:00Z",
        );
        lab.pin_and_adopt_newest();
        lab
    }

    fn isolated(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear_local()
            .env("PATH", codex_config_fixture::path())
            .env("HOME", &self.home)
            .env("AGIT_HOME", &self.store)
            .env("AGIT_HUB_URL", "http://127.0.0.1:1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(windows) { "os" } else { "file" },
            )
            .env("CI", "1")
            .env("NO_COLOR", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env(
                "GIT_TEMPLATE_DIR",
                self.temporary.path().join("empty-git-template"),
            )
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Context echo fixture")
            .env("GIT_AUTHOR_EMAIL", "context-echo@example.test")
            .env("GIT_COMMITTER_NAME", "Context echo fixture")
            .env("GIT_COMMITTER_EMAIL", "context-echo@example.test")
            .current_dir(&self.work);
        #[cfg(windows)]
        {
            for name in ["SystemRoot", "WINDIR", "TEMP", "TMP", "ComSpec"] {
                if let Some(value) = std::env::var_os(name) {
                    command.env(name, value);
                }
            }
            command.env("USERPROFILE", &self.home);
        }
        command
    }

    fn command(&self, session: Option<&str>, args: &[&str]) -> Command {
        let mut command = self.isolated(env!("CARGO_BIN_EXE_agit"));
        command.args(args);
        if let Some(session) = session {
            command.env("AGIT_SESSION", session);
        }
        command
    }

    fn run(&self, session: Option<&str>, args: &[&str]) -> Output {
        self.command(session, args).output().unwrap()
    }

    fn git(&self, repo: &Repo, args: &[&str]) -> String {
        success(
            self.isolated("git")
                .args(["-c", "commit.gpgsign=false", "-C"])
                .arg(repo.root())
                .args(args)
                .output()
                .unwrap(),
        )
    }

    fn initialize(&self, repo: &Repo) {
        fs::create_dir_all(repo.root()).unwrap();
        self.git(repo, &["init", "--initial-branch=main"]);
        meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
        fs::write(repo.root().join("AGENTS.md"), "shared base\n").unwrap();
        self.git(repo, &["add", "--all"]);
        self.git(repo, &["commit", "-qm", "initialize shared files"]);
    }

    fn settle(
        &self,
        repo: &Repo,
        turn: u32,
        raw_log: &str,
        raw_view: &str,
        marker: &str,
        date: &str,
    ) -> String {
        let claim = format!("agit-{}", "a".repeat(40));
        let log = transcript::wrap_lines(raw_log, "claude-code", &claim);
        let view = transcript::wrap_lines(raw_view, "claude-code", &claim);
        storage::write_snapshot(repo.root(), &log, &view).unwrap();
        let mut snapshot = meta::Meta::new(
            claim,
            "claude-code".to_owned(),
            self.work.to_string_lossy().into_owned(),
        );
        snapshot.turn = Some(turn);
        meta::write(repo.root(), &snapshot).unwrap();
        fs::write(repo.root().join("AGENTS.md"), format!("{marker}\n")).unwrap();
        fs::write(
            repo.root().join("payload.txt"),
            format!("{marker}\n\tspaces  \n\n"),
        )
        .unwrap();
        self.git(repo, &["add", "--all"]);
        success(
            self.isolated("git")
                .args(["-c", "commit.gpgsign=false", "-C"])
                .arg(repo.root())
                .args(["commit", "-qm", marker])
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date)
                .output()
                .unwrap(),
        );
        self.git(repo, &["rev-parse", "HEAD"]).trim().to_owned()
    }

    fn other_repo(&self) -> (Repo, String) {
        let repo = Repo::at(self.store.join("repos/bob/other"));
        self.initialize(&repo);
        self.git(&repo, &["switch", "-q", "-c", "topic", "main"]);
        let raw = native_turn("OTHER-REPOSITORY");
        let sha = self.settle(
            &repo,
            1,
            &raw,
            &raw,
            "OTHER-REPOSITORY",
            "2022-01-01T00:00:00Z",
        );
        (repo, sha)
    }

    fn pin_and_adopt_newest(&self) {
        let digest = hex::encode(Sha256::digest(self.work.to_string_lossy().as_bytes()));
        let workspaces = self.store.join("workspaces");
        fs::create_dir_all(&workspaces).unwrap();
        fs::write(
            workspaces.join(format!("{}.json", &digest[..16])),
            serde_json::to_vec(&serde_json::json!({
                "dir": self.work,
                "repo": REPO,
                "pinned": "newest",
            }))
            .unwrap(),
        )
        .unwrap();
        let links = self.store.join("store/codex");
        fs::create_dir_all(&links).unwrap();
        fs::write(
            links.join(format!("{RUNTIME_ID}.json")),
            serde_json::to_vec(&serde_json::json!({
                "cwd": self.work,
                "owner": "alice",
                "agent": "context",
                "branch": "newest",
            }))
            .unwrap(),
        )
        .unwrap();
    }
}

#[cfg(windows)]
impl Drop for Lab {
    fn drop(&mut self) {
        use agit::domain::secret_filter::KeyStore;

        if let Ok(bytes) = fs::read(self.store.join("secret-filter/vault.json"))
            && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
            && let Some(id) = value["vault_id"].as_str()
        {
            let _ = agit::domain::secret_filter::OsKeyStore.delete(id);
        }
    }
}

fn native_turn(marker: &str) -> String {
    [
        serde_json::json!({"type":"user","message":{"role":"user","content":marker}}),
        serde_json::json!({"type":"assistant","message":{"role":"assistant","content":format!("REPLY-{marker}")}}),
    ]
    .map(|value| format!("{value}\n"))
    .concat()
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn notice(output: Output, expected: &str) -> String {
    let text = success(output);
    assert_eq!(text.lines().next(), Some(expected), "{text}");
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("target: "))
            .count(),
        1,
        "{text}"
    );
    text
}

fn failed_without_notice(output: Output) {
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(!output.stderr.is_empty(), "{output:?}");
}

#[test]
fn qualified_reads_echo_the_explicit_branch_despite_conflicting_environment() {
    let lab = Lab::new();
    let _other = lab.other_repo();
    for session in [None, Some("malformed"), Some("bob/other@topic")] {
        for command in ["log", "show", "view"] {
            let output = lab
                .command(session, &[command, SELECTED])
                .env("CODEX_SESSION_ID", RUNTIME_ID)
                .output()
                .unwrap();
            let text = notice(
                output,
                "target: alice/context@selected (via explicit arguments)",
            );
            assert!(text.contains("SELECTED-SECOND"), "{command}: {text}");
            assert!(!text.contains("UNSELECTED-NEWEST"), "{command}: {text}");
            assert!(!text.contains("OTHER-REPOSITORY"), "{command}: {text}");
        }
    }
}

#[test]
fn omitted_and_at_reads_echo_environment_over_workspace_pin_and_recency() {
    let lab = Lab::new();
    for command in ["log", "show", "view"] {
        for target in [None, Some("@")] {
            let mut args = vec![command];
            args.extend(target);
            let text = notice(
                lab.run(Some(SELECTED), &args),
                "target: alice/context@selected (via AGIT_SESSION)",
            );
            assert!(text.contains("SELECTED-SECOND"), "{args:?}: {text}");
            assert!(!text.contains("UNSELECTED-NEWEST"), "{args:?}: {text}");
        }
    }
}

#[test]
fn unqualified_branch_reads_disclose_the_environment_repository_dependency() {
    let lab = Lab::new();
    for command in ["log", "show", "view"] {
        let text = notice(
            lab.run(Some(NEWEST), &[command, "selected"]),
            "target: alice/context@selected (via explicit arguments + AGIT_SESSION)",
        );
        assert!(text.contains("SELECTED-SECOND"), "{command}: {text}");
        assert!(!text.contains("UNSELECTED-NEWEST"), "{command}: {text}");
    }
}

#[test]
fn missing_malformed_and_stale_environment_never_acquire_a_fallback_target() {
    let lab = Lab::new();
    for session in [
        None,
        Some(""),
        Some("malformed"),
        Some("alice/context@absent"),
        Some("alice/missing@selected"),
    ] {
        for command in ["log", "show", "view"] {
            for target in [None, Some("@")] {
                let mut args = vec![command];
                args.extend(target);
                let output = lab.run(session, &args);
                if command == "log" && session == Some("alice/missing@selected") {
                    assert_eq!(
                        output.status.code(),
                        Some(agit::ExitCode::Ref.as_i32()),
                        "{args:?}: {output:?}"
                    );
                    assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
                } else {
                    failed_without_notice(output);
                }
            }
        }
    }
    for session in [None, Some("malformed"), Some(SELECTED)] {
        for command in ["log", "show", "view"] {
            for target in [None, Some("@")] {
                let mut args = vec![command];
                args.extend(target);
                let output = lab
                    .command(session, &args)
                    .env("CODEX_SESSION_ID", RUNTIME_ID)
                    .output()
                    .unwrap();
                if session == Some(SELECTED) {
                    assert!(
                        String::from_utf8_lossy(&output.stderr).contains("stale target"),
                        "{output:?}"
                    );
                }
                failed_without_notice(output);
            }
        }
    }
}

#[test]
fn historical_notices_identify_the_selected_commit_and_invalid_refs_emit_nothing() {
    let lab = Lab::new();
    let expected = format!(
        "target: alice/context@{} (via explicit arguments)",
        lab.first_sha
    );
    for command in ["log", "show", "view"] {
        let text = notice(
            lab.run(Some(NEWEST), &[command, "alice/context@selected~1"]),
            &expected,
        );
        assert!(text.contains("SELECTED-FIRST"), "{command}: {text}");
        assert!(!text.contains("SELECTED-SECOND"), "{command}: {text}");
        for target in ["alice/context@absent", "alice/context@selected~99"] {
            failed_without_notice(lab.run(Some(SELECTED), &[command, target]));
        }
    }
    failed_without_notice(lab.run(Some(SELECTED), &["show", "alice/context@selected#99.1"]));
}

#[test]
fn raw_event_file_and_export_modes_preserve_their_exact_payload_bytes() {
    let lab = Lab::new();
    let log = format!("{}{}", lab.first_raw, lab.second_raw);
    let event = format!("{}\n", lab.second_raw.lines().nth(1).unwrap());
    let path = b"SELECTED-SECOND\n\tspaces  \n\n";
    for (args, expected) in [
        (vec!["show", SELECTED, "--raw"], lab.second_raw.as_bytes()),
        (vec!["show", "@", "--raw"], lab.second_raw.as_bytes()),
        (
            vec!["show", SELECTED, "--raw", "--log-only"],
            log.as_bytes(),
        ),
        (
            vec!["show", "alice/context@selected#1", "--raw"],
            lab.first_raw.as_bytes(),
        ),
        (vec!["show", "alice/context@selected#2.2"], event.as_bytes()),
        (
            vec!["show", "alice/context@selected#2.2", "--raw"],
            event.as_bytes(),
        ),
        (
            vec!["show", "alice/context@selected:payload.txt"],
            path.as_slice(),
        ),
        (vec!["export", SELECTED], log.as_bytes()),
        (vec!["export", "@", "--format", "jsonl"], log.as_bytes()),
        (vec!["export", SELECTED, "-o", "-"], log.as_bytes()),
        (
            vec!["export", SELECTED, "--view-only"],
            lab.second_raw.as_bytes(),
        ),
    ] {
        let output = lab.run(Some(SELECTED), &args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(output.stdout, expected, "{args:?}");
    }
    assert!(!lab.work.join("-").exists());
}

#[test]
fn a_local_export_qualifier_keeps_the_named_repository_in_every_presentation() {
    let lab = Lab::new();
    let (other, _) = lab.other_repo();
    let original = lab.git(&lab.repo, &["show-ref"]);
    let selected = lab.git(&other, &["show-ref"]);
    let expected = native_turn("OTHER-REPOSITORY");
    for flags in [
        vec![],
        vec!["--quiet"],
        vec!["--json", "--json-version", "1"],
        vec!["--json", "--json-version", "2"],
    ] {
        let mut args = flags.clone();
        args.extend(["export", "other@topic"]);
        let output = lab.run(Some(SELECTED), &args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        if flags.contains(&"--json") {
            let mut qualified = flags;
            qualified.extend(["export", "bob/other@topic"]);
            let reference = lab.run(Some(SELECTED), &qualified);
            assert!(reference.status.success(), "{reference:?}");
            let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
            let reference: Value = serde_json::from_slice(&reference.stdout).unwrap();
            assert_eq!(actual["result"], reference["result"]);
            assert!(actual["result"].to_string().contains("OTHER-REPOSITORY"));
            assert!(!actual["result"].to_string().contains("SELECTED-FIRST"));
        } else {
            assert_eq!(output.stdout, expected.as_bytes());
        }
        assert_eq!(lab.git(&lab.repo, &["show-ref"]), original);
        assert_eq!(lab.git(&other, &["show-ref"]), selected);
    }
}

#[test]
fn local_scan_qualifiers_resolve_before_comparing_repository_scope() {
    let lab = Lab::new();
    let (other, _) = lab.other_repo();
    let original = lab.git(&lab.repo, &["show-ref"]);
    let selected = lab.git(&other, &["show-ref"]);
    notice(
        lab.run(Some(SELECTED), &["scan", "other@topic", "--secrets"]),
        "target: repo=bob/other (via explicit arguments)",
    );
    notice(
        lab.run(
            Some(SELECTED),
            &["scan", "other@topic", "bob/other@topic", "--secrets"],
        ),
        "target: repo=bob/other (via explicit arguments)",
    );
    let refused = lab.run(
        Some(SELECTED),
        &["scan", "other@topic", SELECTED, "--secrets"],
    );
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    assert!(refused.stdout.is_empty(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("all scan targets must belong"),
        "{refused:?}"
    );
    assert_eq!(lab.git(&lab.repo, &["show-ref"]), original);
    assert_eq!(lab.git(&other, &["show-ref"]), selected);
}

#[test]
fn local_show_qualifiers_read_the_named_checkout_in_every_presentation() {
    let lab = Lab::new();
    let (other, _) = lab.other_repo();
    let original = lab.git(&lab.repo, &["show-ref"]);
    let selected = lab.git(&other, &["show-ref"]);
    for flags in [
        vec![],
        vec!["--quiet"],
        vec!["--json", "--json-version", "1"],
        vec!["--json", "--json-version", "2"],
    ] {
        let mut args = flags.clone();
        args.extend(["show", "other@topic", "--raw"]);
        let output = lab.run(Some(SELECTED), &args);
        assert!(output.status.success(), "{output:?}");
        if flags.contains(&"--json") {
            let mut qualified = flags;
            qualified.extend(["show", "bob/other@topic", "--raw"]);
            let reference = lab.run(Some(SELECTED), &qualified);
            assert!(reference.status.success(), "{reference:?}");
            let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
            let reference: Value = serde_json::from_slice(&reference.stdout).unwrap();
            assert_eq!(actual["result"], reference["result"]);
            assert!(actual["result"].to_string().contains("OTHER-REPOSITORY"));
            assert!(!actual["result"].to_string().contains("SELECTED-SECOND"));
        } else {
            assert_eq!(output.stdout, native_turn("OTHER-REPOSITORY").as_bytes());
        }
        assert_eq!(lab.git(&lab.repo, &["show-ref"]), original);
        assert_eq!(lab.git(&other, &["show-ref"]), selected);
    }
}

#[test]
fn local_resume_qualifiers_materialize_only_the_named_checkout() {
    let lab = Lab::new();
    let (other, _) = lab.other_repo();
    let original = lab.git(&lab.repo, &["show-ref"]);
    let selected = lab.git(&other, &["show-ref"]);
    notice(
        lab.run(
            Some(SELECTED),
            &["resume", "other@topic", "--no-launch", "--as", "codex"],
        ),
        "target: bob/other@topic (via explicit arguments)",
    );
    let store = agit::domain::store::Store::at(lab.store.join("store"));
    let installed = agit::domain::link::list(&store)
        .into_iter()
        .filter(|link| link.branch.as_deref() == Some("topic"))
        .collect::<Vec<_>>();
    assert_eq!(installed.len(), 1, "{installed:?}");
    assert_eq!(installed[0].owner.as_deref(), Some("bob"));
    assert_eq!(installed[0].agent.as_deref(), Some("other"));
    assert_eq!(installed[0].source, "codex");
    let suffix = format!("-{}.jsonl", installed[0].session_id);
    let carriers = walkdir::WalkDir::new(lab.home.join(".codex/sessions"))
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| {
            entry.file_type().is_file() && entry.file_name().to_string_lossy().ends_with(&suffix)
        })
        .map(walkdir::DirEntry::into_path)
        .collect::<Vec<_>>();
    assert_eq!(carriers.len(), 1, "{carriers:?}");
    let native = fs::read_to_string(&carriers[0]).unwrap();
    assert!(native.contains("OTHER-REPOSITORY"), "{native}");
    assert!(!native.contains("SELECTED-SECOND"), "{native}");
    assert_eq!(lab.git(&lab.repo, &["show-ref"]), original);
    assert_eq!(lab.git(&other, &["show-ref"]), selected);
}

#[test]
fn local_cherry_pick_sources_do_not_borrow_the_target_repository() {
    let lab = Lab::new();
    let (other, _) = lab.other_repo();
    lab.git(&lab.repo, &["branch", "topic", "selected"]);
    let other_refs = lab.git(&other, &["show-ref"]);
    let newest = lab.git(&lab.repo, &["rev-parse", "newest"]);
    success(lab.run(Some(SELECTED), &["cherry-pick", "other@topic#1"]));
    let view = storage::materialize_at(lab.repo.root(), "selected", meta::VIEW_FILE).unwrap();
    assert!(view.contains("OTHER-REPOSITORY"), "{view}");
    assert!(view.contains("SELECTED-SECOND"), "{view}");
    assert!(!view.contains("SELECTED-FIRST"), "{view}");
    assert_eq!(lab.git(&other, &["show-ref"]), other_refs);
    assert_eq!(lab.git(&lab.repo, &["rev-parse", "newest"]), newest);
    assert_eq!(
        lab.git(&lab.repo, &["rev-parse", "topic"]).trim(),
        lab.selected_sha
    );
}

#[test]
fn local_revert_refs_select_the_named_repository_and_preserve_sibling_branches() {
    for sibling in [false, true] {
        let lab = Lab::new();
        let (other, source_sha) = lab.other_repo();
        lab.git(&lab.repo, &["branch", "topic", "selected"]);
        let original = lab.git(&lab.repo, &["show-ref"]);
        if sibling {
            lab.git(&other, &["branch", "sibling", "topic"]);
        }
        let mut args = vec!["revert", "other@topic#1"];
        if sibling {
            args.extend(["--into", "sibling"]);
        }
        success(lab.run(Some(SELECTED), &args));
        let target = if sibling { "sibling" } else { "topic" };
        let view = storage::materialize_at(other.root(), target, meta::VIEW_FILE).unwrap();
        let log = storage::materialize_at(other.root(), target, meta::LOG_FILE).unwrap();
        assert!(!view.contains("OTHER-REPOSITORY"), "{view}");
        assert!(log.contains("OTHER-REPOSITORY"), "{log}");
        assert_eq!(lab.git(&lab.repo, &["show-ref"]), original);
        if sibling {
            assert_eq!(lab.git(&other, &["rev-parse", "topic"]).trim(), source_sha);
        }
    }
}

#[test]
fn revert_rejects_foreign_repo_coordinates_before_changing_either_view() {
    let lab = Lab::new();
    let (other, _) = lab.other_repo();
    lab.git(&lab.repo, &["branch", "topic", "selected"]);
    let original = lab.git(&lab.repo, &["show-ref"]);
    let selected = lab.git(&other, &["show-ref"]);
    for flags in [
        vec![],
        vec!["--quiet"],
        vec!["--json", "--json-version", "1"],
        vec!["--json", "--json-version", "2"],
    ] {
        for targets in [
            vec!["other@topic#1", "--into", SELECTED],
            vec!["context@selected#2", "other@topic#1"],
        ] {
            let mut args = flags.clone();
            args.push("revert");
            args.extend(targets);
            let output = lab.run(Some(SELECTED), &args);
            assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
            let diagnostic = if flags.contains(&"--json") {
                assert!(output.stderr.is_empty(), "{output:?}");
                let value: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(value["ok"], false);
                assert_eq!(value["exit_code"], 2);
                assert_eq!(value["result"]["format"], "empty");
                value["diagnostics"]["stderr"].to_string()
            } else {
                assert!(output.stdout.is_empty(), "{output:?}");
                String::from_utf8(output.stderr).unwrap()
            };
            assert!(diagnostic.contains("all revert references must belong"));
            assert_eq!(lab.git(&lab.repo, &["show-ref"]), original);
            assert_eq!(lab.git(&other, &["show-ref"]), selected);
        }
    }
}

#[test]
fn mcp_subprocess_results_keep_the_tool_payload_without_cli_notices() {
    let lab = Lab::new();
    let rendered = notice(
        lab.run(Some(NEWEST), &["show", SELECTED]),
        "target: alice/context@selected (via explicit arguments)",
    );
    let expected_show = rendered.split_once('\n').unwrap().1;
    let expected_event = format!("{}\n", lab.second_raw.lines().nth(1).unwrap());
    let requests = [
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"context-echo-test","version":"1"}}}),
        serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"show","arguments":{"ref":SELECTED}}}),
        serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"show","arguments":{"ref":"alice/context@selected#2.2"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"view","arguments":{"ref":SELECTED}}}),
    ];
    let mut server = lab
        .command(Some(NEWEST), &["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut input = server.stdin.take().unwrap();
        for request in requests {
            writeln!(input, "{request}").unwrap();
        }
    }
    let output = server.wait_with_output().unwrap();
    assert!(output.stderr.is_empty(), "{output:?}");
    let text = success(output);
    let replies: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 4, "{text}");
    for (reply, id) in replies.iter().zip(1..=4) {
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], id);
        assert!(reply.get("error").is_none(), "{reply}");
    }
    assert_eq!(replies[1]["result"]["content"][0]["text"], expected_show);
    assert_eq!(replies[2]["result"]["content"][0]["text"], expected_event);
    let view: Value =
        serde_json::from_str(replies[3]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(view.is_array(), "{view}");
    assert_eq!(
        view.as_array().unwrap().len(),
        lab.second_raw.lines().count()
    );
    assert!(view.to_string().contains("SELECTED-SECOND"), "{view}");
    assert!(!text.contains("target: "), "{text}");
}

#[cfg(any(unix, all(windows, target_env = "msvc")))]
#[test]
fn json_versions_keep_one_closed_envelope_without_a_human_notice() {
    let lab = Lab::new();
    let _other = lab.other_repo();
    for version in ["1", "2"] {
        for command_args in [
            vec!["log", SELECTED],
            vec!["show", SELECTED],
            vec!["view", SELECTED],
            vec!["view", SELECTED, "--json"],
            vec!["show", SELECTED, "--raw"],
            vec!["show", "alice/context@selected#2.2"],
            vec!["show", "alice/context@selected:payload.txt"],
            vec!["export", SELECTED],
            vec!["diff", "alice/context@selected..bob/other@topic", "--view"],
            vec!["diff", "alice/context@selected..bob/other@topic", "--turns"],
            vec!["diff", "alice/context@selected~1..selected", "--files"],
        ] {
            let mut args = vec!["--json", "--json-version", version];
            args.extend(command_args.iter().copied());
            let output = lab.run(Some(NEWEST), &args);
            assert!(output.status.success(), "{args:?}: {output:?}");
            assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
            let value: Value = serde_json::from_slice(&output.stdout)
                .unwrap_or_else(|error| panic!("{args:?}: {error}: {output:?}"));
            assert_eq!(value["schema"], "cli-output");
            assert_eq!(value["schema_version"], version.parse::<u32>().unwrap());
            assert_eq!(value["command"], command_args[0]);
            assert_eq!(value["ok"], true);
            assert_eq!(value["exit_code"], 0);
            let mut keys: BTreeSet<&str> = [
                "schema",
                "schema_version",
                "command",
                "ok",
                "exit_code",
                "result",
                "diagnostics",
            ]
            .into_iter()
            .collect();
            if version == "2" {
                keys.insert("fix");
            }
            assert_eq!(
                value
                    .as_object()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
                    .collect::<BTreeSet<_>>(),
                keys
            );
            assert!(
                !String::from_utf8_lossy(&output.stdout).contains("target: "),
                "{args:?}: {value}"
            );
        }
        for command in ["log", "show", "view"] {
            let output = lab.run(
                Some(SELECTED),
                &[
                    "--json",
                    "--json-version",
                    version,
                    command,
                    "alice/context@absent",
                ],
            );
            assert!(!output.status.success(), "{output:?}");
            assert!(output.stderr.is_empty(), "{output:?}");
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value["ok"], false);
            assert_eq!(value["result"]["format"], "empty");
            assert!(
                !String::from_utf8_lossy(&output.stdout).contains("target: "),
                "{value}"
            );
        }
    }
}

#[test]
fn quiet_flag_and_environment_remove_only_the_new_notice_from_read_output() {
    let lab = Lab::new();
    for args in [
        vec!["log", SELECTED],
        vec!["show", SELECTED],
        vec!["view", SELECTED],
        vec!["diff", "alice/context@selected~1..selected", "--view"],
        vec!["diff", "alice/context@selected~1..selected", "--turns"],
    ] {
        let human = success(lab.run(Some(NEWEST), &args));
        assert!(human.starts_with("target: "), "{args:?}: {human}");
        let body = human.split_once('\n').unwrap().1;
        let mut quiet_args = vec!["-q"];
        quiet_args.extend(args.iter().copied());
        let flag = success(lab.run(Some(NEWEST), &quiet_args));
        assert_eq!(flag, body, "{quiet_args:?}");
        for quiet in ["", "1"] {
            let env = success(
                lab.command(Some(NEWEST), &args)
                    .env("AGIT_QUIET", quiet)
                    .output()
                    .unwrap(),
            );
            assert_eq!(env, body, "AGIT_QUIET={quiet:?}: {args:?}");
        }
    }
}

#[test]
fn cross_repository_diff_reports_both_verified_points_before_the_report() {
    let lab = Lab::new();
    let (_other, other_sha) = lab.other_repo();
    let expected = format!(
        "target: left=alice/context@{} (via explicit arguments); right=bob/other@{other_sha} (via explicit arguments)",
        lab.selected_sha,
    );
    for mode in ["--view", "--turns"] {
        let text = notice(
            lab.run(
                Some(NEWEST),
                &["diff", "alice/context@selected..bob/other@topic", mode],
            ),
            &expected,
        );
        assert!(
            text.contains(if mode == "--view" {
                "removed"
            } else {
                "B side"
            }),
            "{text}"
        );
        for range in [
            "alice/context@selected..bob/other@absent",
            "alice/context@selected..bob/missing@topic",
        ] {
            failed_without_notice(lab.run(Some(SELECTED), &["diff", range, mode]));
        }
    }
}

#[test]
fn file_diff_keeps_git_patch_bytes_at_the_explicit_historical_points() {
    let lab = Lab::new();
    let expected = lab.git(
        &lab.repo,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            &lab.first_sha,
            &lab.selected_sha,
            "--",
            ".",
            ":(exclude)session",
            ":(exclude)LOG",
            ":(exclude)VIEW",
            ":(exclude)events",
        ],
    );
    assert!(
        expected.contains("-SELECTED-FIRST") && expected.contains("+SELECTED-SECOND"),
        "{expected}"
    );
    let output = lab.run(
        Some(NEWEST),
        &["diff", "alice/context@selected~1..selected", "--files"],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, expected.trim_end().as_bytes());
}

/// A bare `agit branch` lists the repository the lab's folder is bound to and says so, while a
/// change in the same folder is refused, and a folder bound to nothing gets the agent repos named:
/// a listing that ignored the binding, or a rename that took it, fails here. Every refusal names
/// `--repo`, never the session-branch form the command doesn't take.
#[test]
fn a_bare_branch_lists_the_folders_repository_and_every_change_still_names_one() {
    let lab = Lab::new();
    let listed = notice(
        lab.run(None, &["branch"]),
        &format!("target: {REPO} (via this folder)"),
    );
    assert!(listed.contains("selected"), "{listed}");

    let renamed = lab.run(None, &["branch", "rename", "selected", "renamed"]);
    assert_eq!(renamed.status.code(), Some(4), "{renamed:?}");
    let said = String::from_utf8(renamed.stderr).unwrap();
    assert!(said.contains("no agent repo named"), "{said}");
    assert!(said.contains("--repo <owner>/<repo>"), "{said}");
    assert!(!said.contains("@<branch>"), "{said}");

    let unbound = lab.temporary.path().join("unbound");
    fs::create_dir_all(&unbound).unwrap();
    let elsewhere = lab
        .command(None, &["branch"])
        .current_dir(&unbound)
        .output()
        .unwrap();
    assert_eq!(elsewhere.status.code(), Some(4), "{elsewhere:?}");
    let said = String::from_utf8(elsewhere.stderr).unwrap();
    assert!(
        said.contains("no agent repo named, and this folder doesn’t save to one"),
        "{said}"
    );
    assert!(said.contains(&format!("  {REPO}\n")), "{said}");
    assert!(!said.contains("@<branch>"), "{said}");
}

#[test]
fn branch_and_tag_notices_match_the_repository_and_refs_actually_changed() {
    let lab = Lab::new();
    let (other, other_sha) = lab.other_repo();
    notice(
        lab.run(Some("bob/other@topic"), &["branch", "--repo", REPO]),
        "target: alice/context (via explicit arguments)",
    );
    notice(
        lab.run(Some(SELECTED), &["branch"]),
        "target: alice/context (via AGIT_SESSION)",
    );
    lab.git(&lab.repo, &["branch", "rename-me", "selected"]);
    notice(
        lab.run(
            Some("bob/other@topic"),
            &["branch", "--repo", REPO, "rename", "rename-me", "renamed"],
        ),
        "target: alice/context@rename-me (via explicit arguments)",
    );
    notice(
        lab.run(
            Some(SELECTED),
            &["branch", "rename", "renamed", "renamed-env"],
        ),
        "target: alice/context@renamed (via explicit arguments + AGIT_SESSION)",
    );
    assert_eq!(
        lab.git(&lab.repo, &["rev-parse", "refs/heads/renamed-env"])
            .trim(),
        lab.selected_sha
    );
    assert!(!lab.repo.has_ref("refs/heads/rename-me"));
    assert!(!lab.repo.has_ref("refs/heads/renamed"));
    assert_eq!(
        lab.git(&other, &["rev-parse", "refs/heads/topic"]).trim(),
        other_sha
    );
    assert!(!other.has_ref("refs/heads/renamed-env"));
    for (tag, session, target, expected) in [
        (
            "echo-mixed",
            NEWEST,
            "selected",
            "target: alice/context@selected (via explicit arguments + AGIT_SESSION)",
        ),
        (
            "echo-explicit",
            "bob/other@topic",
            SELECTED,
            "target: alice/context@selected (via explicit arguments)",
        ),
    ] {
        notice(lab.run(Some(session), &["tag", tag, target]), expected);
        assert_eq!(
            lab.git(
                &lab.repo,
                &["rev-parse", &format!("refs/tags/{tag}^{{commit}}")]
            )
            .trim(),
            lab.selected_sha
        );
        assert!(!other.has_ref(&format!("refs/tags/{tag}")));
    }
    failed_without_notice(lab.run(Some(SELECTED), &["tag", "must-not-exist", "absent"]));
    assert!(!lab.repo.has_ref("refs/tags/must-not-exist"));
}

#[test]
fn run_selector_refusals_precede_fork_consent_in_every_presentation_mode() {
    let lab = Lab::new();
    let refs_before = lab.git(&lab.repo, &["show-ref"]);
    let link_path = lab.store.join(format!("store/codex/{RUNTIME_ID}.json"));
    let link_before = fs::read(&link_path).unwrap();
    for (selector, expected, mode) in [
        ("absent", agit::ExitCode::Ref, "human"),
        ("absent", agit::ExitCode::Ref, "json1"),
        ("selected~99", agit::ExitCode::Ref, "flag"),
        ("selected#99", agit::ExitCode::Ref, "empty"),
        ("selected#1..2", agit::ExitCode::Usage, "one"),
        ("selected:payload.txt", agit::ExitCode::Usage, "protocol"),
        ("selected~1", agit::ExitCode::Interactive, "human"),
        ("selected~1", agit::ExitCode::Interactive, "json2"),
    ] {
        if mode.starts_with("json") && !cfg!(any(unix, all(windows, target_env = "msvc"))) {
            continue;
        }
        for name_fork in [false, true] {
            if name_fork && expected == agit::ExitCode::Interactive {
                continue;
            }
            let mut args = Vec::new();
            if mode == "flag" {
                args.push("--quiet");
            }
            if let Some(version) = mode.strip_prefix("json") {
                args.extend(["--json", "--json-version", version]);
            }
            args.extend(["run", selector, "--no-launch"]);
            if name_fork {
                args.extend(["-b", "must-not-exist"]);
            }
            let mut command = lab.command(Some(SELECTED), &args);
            match mode {
                "empty" => {
                    command.env("AGIT_QUIET", "");
                }
                "one" => {
                    command.env("AGIT_QUIET", "1");
                }
                "protocol" => {
                    command.env("AGIT_PROTOCOL_CHILD", "1");
                }
                _ => {}
            }
            let output = command.output().unwrap();
            assert_eq!(
                output.status.code(),
                Some(expected.as_i32()),
                "{mode}: {args:?}: {output:?}"
            );
            let diagnostic = if mode.starts_with("json") {
                assert!(output.stderr.is_empty(), "{output:?}");
                let document: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(document["ok"], false);
                assert_eq!(document["exit_code"], expected.as_i32());
                document["diagnostics"].to_string()
            } else {
                if expected != agit::ExitCode::Interactive {
                    assert!(output.stdout.is_empty(), "{output:?}");
                }
                String::from_utf8(output.stderr).unwrap()
            };
            assert_eq!(
                diagnostic.contains("non-interactive runs must pass -b"),
                expected == agit::ExitCode::Interactive,
                "{mode}: {args:?}: {diagnostic}"
            );
            assert_eq!(lab.git(&lab.repo, &["show-ref"]), refs_before);
            assert_eq!(fs::read(&link_path).unwrap(), link_before);
            assert_eq!(
                agit::domain::link::list(&agit::domain::store::Store::at(lab.store.join("store")))
                    .len(),
                1
            );
        }
    }
}

#[test]
fn historical_fork_with_prepared_resume_emits_only_its_verified_source_notice() {
    let lab = Lab::new();
    let text = notice(
        lab.run(
            Some(SELECTED),
            &[
                "fork",
                "@#1",
                "-b",
                "historic-fork",
                "--resume",
                "--no-launch",
                "--as",
                "codex",
            ],
        ),
        &format!("target: alice/context@{} (via AGIT_SESSION)", lab.first_sha),
    );
    assert!(text.contains("historic-fork"), "{text}");
    assert_eq!(
        lab.git(&lab.repo, &["rev-parse", "refs/heads/historic-fork^"])
            .trim(),
        lab.first_sha
    );
    assert_eq!(
        lab.git(&lab.repo, &["rev-parse", "refs/heads/selected"])
            .trim(),
        lab.selected_sha
    );
    let view =
        storage::materialize_at(lab.repo.root(), "refs/heads/historic-fork", meta::VIEW_FILE)
            .unwrap();
    assert!(view.contains("SELECTED-FIRST"), "{view}");
    assert!(!view.contains("SELECTED-SECOND"), "{view}");
    let store = agit::domain::store::Store::at(lab.store.join("store"));
    let installed = agit::domain::link::list(&store)
        .into_iter()
        .filter(|link| link.branch.as_deref() == Some("historic-fork"))
        .collect::<Vec<_>>();
    assert_eq!(installed.len(), 1, "{installed:?}");
    assert_eq!(installed[0].source, "codex");
    assert_eq!(installed[0].owner.as_deref(), Some("alice"));
    assert_eq!(installed[0].agent.as_deref(), Some("context"));
}

#[test]
fn merge_recon_reports_source_and_destination_only_after_both_resolve() {
    let lab = Lab::new();
    let before = lab.git(&lab.repo, &["show-ref"]);
    for (session, source, into, expected) in [
        (
            None,
            NEWEST,
            SELECTED,
            "target: into=alice/context@selected (via explicit arguments); from=alice/context@newest (via explicit arguments)",
        ),
        (
            Some(SELECTED),
            "newest",
            "selected",
            "target: into=alice/context@selected (via explicit arguments + AGIT_SESSION); from=alice/context@newest (via explicit arguments + AGIT_SESSION)",
        ),
    ] {
        let text = notice(
            lab.run(session, &["merge", source, "--into", into, "--dry-run"]),
            expected,
        );
        assert!(text.contains("no lock taken, no agent started"), "{text}");
    }
    for (source, into) in [
        ("alice/context@absent", SELECTED),
        (NEWEST, "alice/context@absent"),
    ] {
        failed_without_notice(lab.run(
            Some(SELECTED),
            &["merge", source, "--into", into, "--dry-run"],
        ));
    }
    assert_eq!(lab.git(&lab.repo, &["show-ref"]), before);
}

/// A scan of a named branch checks what its push would send, says so, and leaves out evidence on
/// a branch that push doesn't carry; the repository named alone, or `--all`, checks every branch.
#[test]
fn scan_notice_reports_its_scope_and_finds_evidence_where_that_scope_reaches() {
    let lab = Lab::new();
    notice(
        lab.run(Some(NEWEST), &["scan", SELECTED, "--secrets"]),
        "target: repo=alice/context (via explicit arguments)",
    );
    let synthetic_key = "AKIA4X7QZ2M5RT6VW3JH";
    lab.git(
        &lab.repo,
        &[
            "commit",
            "--allow-empty",
            "-qm",
            &format!("synthetic scan fixture {synthetic_key}"),
        ],
    );
    assert!(
        !lab.git(&lab.repo, &["log", "refs/heads/selected", "--format=%B"])
            .contains(synthetic_key)
    );
    // `selected`'s push sends it and main, which don't hold the commit on `newest`.
    let output = lab.run(Some(NEWEST), &["scan", SELECTED, "--secrets"]);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some("target: repo=alice/context (via explicit arguments)")
    );
    assert!(
        lines.next().is_some_and(|line| line.starts_with(
            "Scanned what `agit push alice/context@selected` would send: selected and main, "
        )),
        "{text}"
    );
    assert!(!text.contains("aws-access-token"), "{text}");
    // `newest`'s push, the repository named alone and `--all` all reach it.
    for (args, scope) in [
        (
            vec!["scan", NEWEST, "--secrets"],
            "Scanned what `agit push alice/context@newest` would send: newest and main, ",
        ),
        (
            vec!["scan", REPO, "--secrets"],
            "Scanned all of alice/context: ",
        ),
        (
            vec!["scan", SELECTED, "--secrets", "--all"],
            "Scanned all of alice/context: ",
        ),
    ] {
        let output = lab.run(Some(NEWEST), &args);
        assert!(!output.status.success(), "{args:?}: {output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(scope), "{args:?}: {text}");
        assert!(text.contains("aws-access-token"), "{args:?}: {text}");
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("target: "))
                .count(),
            1,
            "{text}"
        );
    }
    failed_without_notice(lab.run(
        Some(NEWEST),
        &["scan", SELECTED, "alice/context@absent", "--secrets"],
    ));
}

/// With no target, a memory command that writes names the way it takes one: `--into`, or
/// AGIT_SESSION. The session-target error every other command shares names a positional
/// `<owner>/<repo>@<branch>`, which `memory` refuses as an unexpected argument (and which
/// `distill` would read as a file name). What the error names must be accepted by the same
/// command, so the test follows it. It also names the conversation this folder saved to as a
/// target to copy: a session's branch name is long, and nothing else in the terminal shows it.
#[test]
fn a_memory_command_without_a_target_names_the_form_it_takes() {
    let lab = Lab::new();
    for args in [vec!["memory", "sync"], vec!["distill"]] {
        let refused = lab.run(None, &args);
        assert!(!refused.status.success(), "{args:?}: {refused:?}");
        assert!(refused.stdout.is_empty(), "{args:?}: {refused:?}");
        let said = String::from_utf8(refused.stderr).unwrap();
        assert!(
            said.contains("no explicit session target"),
            "{args:?}: {said}"
        );
        assert!(
            said.contains("--into <owner>/<repo>@<branch>"),
            "{args:?}: {said}"
        );
        assert!(said.contains("AGIT_SESSION="), "{args:?}: {said}");
        assert!(
            said.contains(
                "this folder's conversations, newest first: `--into alice/context@newest`"
            ),
            "{args:?}: {said}"
        );
    }

    // The two ways the error names both work.
    let mut named = vec!["memory", "status", "--into", SELECTED];
    notice(
        lab.run(None, &named),
        "target: alice/context@selected (via explicit arguments)",
    );
    named.truncate(2);
    notice(
        lab.run(Some(SELECTED), &named),
        "target: alice/context@selected (via AGIT_SESSION)",
    );
}

/// Without a target, `memory status` and `diff`, which only read, take the folder's only
/// conversation and name it on their first line. With two, and no terminal to ask at, they pick
/// neither and list both. Taking the newest of two unasked would show another conversation's
/// memory as this one's; refusing the folder's only one leaves the person typing its branch. An
/// AGIT_SESSION that is refused, as malformed or as stale against the runtime's own claim, is a
/// target the person gave: the folder's conversation does not stand in for it.
#[test]
fn memory_status_and_diff_read_the_folders_only_conversation() {
    let lab = Lab::new();
    for args in [vec!["memory", "status"], vec!["memory", "diff"]] {
        notice(
            lab.run(None, &args),
            "target: alice/context@newest (via this folder)",
        );
        for given in ["malformed", ""] {
            let malformed = lab.run(Some(given), &args);
            assert!(
                !malformed.status.success(),
                "{args:?} {given:?}: {malformed:?}"
            );
            assert!(
                malformed.stdout.is_empty(),
                "{args:?} {given:?}: {malformed:?}"
            );
        }
        // The runtime's own claim is on `newest`; AGIT_SESSION naming `selected` is stale.
        let stale = lab
            .command(Some(SELECTED), &args)
            .env("CODEX_THREAD_ID", RUNTIME_ID)
            .output()
            .unwrap();
        assert!(!stale.status.success(), "{args:?}: {stale:?}");
        assert!(stale.stdout.is_empty(), "{args:?}: {stale:?}");
        assert!(
            String::from_utf8_lossy(&stale.stderr).contains("refusing the stale target"),
            "{args:?}: {stale:?}"
        );
    }
    fs::write(
        lab.store
            .join("store/codex")
            .join("aaaaaaaa-0000-4000-8000-000000000002.json"),
        serde_json::to_vec(&serde_json::json!({
            "cwd": lab.work,
            "owner": "alice",
            "agent": "context",
            "branch": "selected",
        }))
        .unwrap(),
    )
    .unwrap();
    for args in [vec!["memory", "status"], vec!["memory", "diff"]] {
        let refused = lab.run(None, &args);
        assert!(!refused.status.success(), "{args:?}: {refused:?}");
        assert!(refused.stdout.is_empty(), "{args:?}: {refused:?}");
        let said = String::from_utf8(refused.stderr).unwrap();
        for named in [
            "`--into alice/context@newest`",
            "`--into alice/context@selected`",
        ] {
            assert!(said.contains(named), "{args:?}: {named}: {said}");
        }
    }
}

/// Links five more conversations to the lab's folder, on branches made from main, each newer
/// than the one before, the lab's own `newest` link the oldest of them all.
fn six_conversations(lab: &Lab) -> Vec<String> {
    let mut branches = vec!["newest".to_owned()];
    let links = lab.store.join("store/codex");
    let start = std::time::SystemTime::now();
    std::fs::File::options()
        .write(true)
        .open(links.join(format!("{RUNTIME_ID}.json")))
        .unwrap()
        .set_modified(start - std::time::Duration::from_secs(60))
        .unwrap();
    for n in 1..=5 {
        let branch = format!("more-{n}");
        lab.git(&lab.repo, &["branch", &branch, "main"]);
        let link = links.join(format!("aaaaaaaa-0000-4000-8000-00000000001{n}.json"));
        fs::write(
            &link,
            serde_json::to_vec(&serde_json::json!({
                "cwd": lab.work, "owner": "alice", "agent": "context", "branch": branch,
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&link)
            .unwrap()
            .set_modified(start - std::time::Duration::from_secs(60 - n * 10))
            .unwrap();
        branches.push(branch);
    }
    branches
}

/// With more conversations in the folder than the refusal names, it names the newest and says
/// how many more there are; at a terminal, the question offers every one of them, the oldest
/// included. A question built from the shortened list leaves the oldest unreachable however the
/// person moves through it.
#[test]
fn every_conversation_of_a_crowded_folder_can_be_chosen() {
    let lab = Lab::new();
    let branches = six_conversations(&lab);
    let refused = lab.run(None, &["memory", "status"]);
    assert!(!refused.status.success(), "{refused:?}");
    let said = String::from_utf8(refused.stderr).unwrap();
    assert!(said.contains("`--into alice/context@more-5`"), "{said}");
    assert!(said.contains(", and 1 more"), "{said}");
    assert!(!said.contains("`--into alice/context@newest`"), "{said}");

    #[cfg(all(unix, feature = "rc"))]
    {
        let shown = lab.cancel_at_terminal(&["memory", "status"], "alice/context@newest");
        for branch in &branches {
            assert!(
                shown.contains(&format!("alice/context@{branch}")),
                "{branch}: {shown}"
            );
        }
    }
    #[cfg(not(all(unix, feature = "rc")))]
    let _ = branches;
}

#[cfg(all(unix, feature = "rc"))]
impl Lab {
    /// Runs agit at a terminal in the lab's folder with the lab's environment, presses Esc once
    /// the screen shows `shown`, and returns everything the terminal showed.
    fn cancel_at_terminal(&self, args: &[&str], shown: &str) -> String {
        use std::io::{Read as _, Write as _};
        let template = self.command(None, args);
        let mut command = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in template.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command.env("TERM", "xterm-256color");
        command.cwd(&self.work);
        command.args(args);
        let pty = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 40,
                cols: 200,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut reader = pty.master.try_clone_reader().unwrap();
        let mut writer = pty.master.take_writer().unwrap();
        let screen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let shared = std::sync::Arc::clone(&screen);
        let output = std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            while let Ok(read) = reader.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                shared.lock().unwrap().extend_from_slice(&chunk[..read]);
            }
        });
        let mut child = pty.slave.spawn_command(command).unwrap();
        drop(pty.slave);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut pressed = false;
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            let now = String::from_utf8_lossy(&screen.lock().unwrap()).into_owned();
            if !pressed && now.contains(shown) {
                writer.write_all(b"\x1b").unwrap();
                writer.flush().unwrap();
                pressed = true;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                panic!("no exit within a minute: {now}");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(writer);
        drop(pty.master);
        output.join().unwrap();
        let shown = String::from_utf8_lossy(&screen.lock().unwrap()).into_owned();
        assert!(pressed, "the question never showed: {shown}");
        shown
    }
}

/// A memory command given a branch this clone doesn't hold says so and where to run it, before
/// git's own refusal of the missing ref, which names neither, can reach the person. Nothing is
/// written.
#[test]
fn a_memory_command_on_a_branch_this_clone_lacks_says_so() {
    let lab = Lab::new();
    let before = lab.git(&lab.repo, &["show-ref"]);
    for args in [
        vec!["memory", "status", "--into", "alice/context@elsewhere"],
        vec!["memory", "diff", "--into", "alice/context@elsewhere"],
        vec!["distill", "--into", "alice/context@elsewhere", "-y"],
    ] {
        let refused = lab.run(None, &args);
        assert!(!refused.status.success(), "{args:?}: {refused:?}");
        let said = String::from_utf8(refused.stderr).unwrap();
        for expected in [
            "`elsewhere` is not in this clone of alice/context",
            "→ run this on the computer that holds that session",
        ] {
            assert!(said.contains(expected), "{args:?}: {expected}: {said}");
        }
        assert!(
            !said.contains("Needed a single revision"),
            "{args:?}: {said}"
        );
    }
    assert_eq!(lab.git(&lab.repo, &["show-ref"]), before);
}

#[test]
fn no_op_distillation_names_the_source_branch_and_main_destination() {
    let lab = Lab::new();
    let before = lab.git(&lab.repo, &["show-ref"]);
    for args in [
        vec!["memory", "distill", "--into", SELECTED, "-y"],
        vec!["distill", "--into", SELECTED, "-y"],
    ] {
        let text = notice(
            lab.run(Some(NEWEST), &args),
            "target: from=alice/context@selected (via explicit arguments); into=alice/context@main (via explicit arguments)",
        );
        assert!(text.contains("nothing to distill"), "{text}");
    }
    assert_eq!(lab.git(&lab.repo, &["show-ref"]), before);
}
