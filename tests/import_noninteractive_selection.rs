//! A discovered native transcript is a candidate, not permission to adopt it.

#[path = "support/lab_env.rs"]
mod lab_env;

use lab_env::LabEnv;
use std::{collections::BTreeMap, fs, path::PathBuf, process::Command};

const HUB: &str = "http://127.0.0.1:1";

struct Lab {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    store: PathBuf,
    work: PathBuf,
    sources: Vec<(String, PathBuf)>,
}

#[cfg(windows)]
fn ordinary_windows_path(path: &std::path::Path) -> PathBuf {
    let path = path.to_str().unwrap();
    if let Some(share) = path.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{share}"))
    } else {
        PathBuf::from(path.strip_prefix(r"\\?\").unwrap_or(path))
    }
}

fn powershell_retry_script(tail: &str) -> String {
    format!(
        r#"$ErrorActionPreference = 'Stop';
$fixture = ConvertFrom-Json -InputObject ([Environment]::GetEnvironmentVariable('AGIT_IMPORT_TEST_ENV', 'Process'));
foreach ($name in [Environment]::GetEnvironmentVariables('Process').Keys) {{
    [Environment]::SetEnvironmentVariable($name, $null, 'Process');
}}
foreach ($property in $fixture.PSObject.Properties) {{
    [Environment]::SetEnvironmentVariable($property.Name, [string]$property.Value, 'Process');
}}
if ([Environment]::GetEnvironmentVariable('AGIT_IMPORT_TEST_HOST_ONLY', 'Process') -or [Environment]::GetEnvironmentVariable('AGIT_SESSION', 'Process')) {{
    throw 'the native retry inherited host-only context';
}}
[Console]::Out.WriteLine('SYNTHETIC-RETRY-HOST-READY');
& $env:AGIT_IMPORT_TEST_BINARY import {tail};
exit $LASTEXITCODE"#
    )
}

impl Lab {
    fn new(count: usize) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let store = tmp.path().join("agit");
        let work = tmp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let work = work.canonicalize().unwrap();
        #[cfg(windows)]
        let work = ordinary_windows_path(&work);
        let project = home
            .join(".claude/projects")
            .join(agit::adapter::claude_code::slug_for(&work));
        fs::create_dir_all(&project).unwrap();
        let sources = (0..count)
            .map(|i| {
                let id = format!("aaaaaaaa-0000-4000-8000-{i:012}");
                let path = project.join(format!("{id}.jsonl"));
                let content = [
                    serde_json::json!({"type":"user", "sessionId":id, "cwd":work,
                        "uuid":format!("{id}-user"), "message":{"role":"user", "content":format!("SYNTHETIC-CANDIDATE-{i}")}}),
                    serde_json::json!({"type":"assistant", "sessionId":id, "cwd":work,
                        "uuid":format!("{id}-assistant"), "message":{"role":"assistant", "content":"SYNTHETIC-ANSWER"}}),
                ]
                .map(|record| format!("{record}\n"))
                .concat();
                fs::write(&path, content).unwrap();
                (id, path)
            })
            .collect();
        agit::infra::credentials::save_at(
            &store.join("credentials").join(format!(
                "{}.json",
                agit::infra::config::hub_host_key(HUB).unwrap()
            )),
            &agit::infra::credentials::HubCredential {
                account_id: None,
                username: "me".into(),
                email: None,
                hub: Some(HUB.into()),
                access_token: "synthetic".into(),
                refresh_token: "synthetic".into(),
                access_expires_at: "2099-01-01T00:00:00Z".into(),
                refresh_expires_at: "2099-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
        let lab = Self {
            _tmp: tmp,
            home,
            store,
            work,
            sources,
        };
        let init = lab.command().args(["init", "qa"]).output().unwrap();
        assert!(init.status.success(), "{init:?}");
        lab
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command
            .env_clear_local()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("AGIT_HOME", &self.store)
            .env("AGIT_HUB_URL", HUB)
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(windows) { "os" } else { "file" },
            )
            .env("GIT_CONFIG_GLOBAL", self.home.join("empty-gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("CI", "1")
            .env("NO_COLOR", "1")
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

    fn state(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        for root in [self.store.join("repos"), self.store.join("store")] {
            if root.exists() {
                for entry in walkdir::WalkDir::new(&root) {
                    let entry = entry.unwrap();
                    if entry.file_type().is_file() {
                        files.insert(entry.path().to_owned(), fs::read(entry.path()).unwrap());
                    }
                }
            }
        }
        for (_, path) in &self.sources {
            files.insert(path.clone(), fs::read(path).unwrap());
        }
        files
    }

    fn retry(&self, template: &str, id: &str, runtime: &str) -> std::process::Output {
        let tail = template
            .replace("<session-id>", id)
            .replace("<runtime>", runtime);
        let command = self.command();
        let mut environment: Vec<_> = command
            .get_envs()
            .filter_map(|(key, value)| value.map(|v| (key.to_owned(), v.to_owned())))
            .collect();
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_agit"));
        #[cfg(windows)]
        let binary = ordinary_windows_path(&binary);
        environment.push(("AGIT_IMPORT_TEST_BINARY".into(), binary.into_os_string()));
        let mut shell = if cfg!(windows) {
            let mut shell = Command::new("powershell");
            shell
                .stdin(std::process::Stdio::piped())
                .args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg(powershell_retry_script(&tail));
            let fixture: BTreeMap<_, _> = environment
                .iter()
                .map(|(key, value)| (key.to_str().unwrap(), value.to_str().unwrap()))
                .collect();
            // The shell initializes in its host context; only the fixture environment reaches
            // the native child, so an existing session identity cannot select another target.
            shell
                .env(
                    "AGIT_IMPORT_TEST_ENV",
                    serde_json::to_string(&fixture).unwrap(),
                )
                .env("AGIT_IMPORT_TEST_HOST_ONLY", "SYNTHETIC-HOST-CONTEXT")
                .env("AGIT_SESSION", "SYNTHETIC-HOST-SESSION");
            shell
        } else {
            let mut shell = Command::new("sh");
            shell
                .arg("-c")
                .arg(format!("exec \"$1\" import {tail}"))
                .arg("import-retry")
                .arg(env!("CARGO_BIN_EXE_agit"));
            shell.env_clear_local().envs(environment);
            shell
        };
        let output = shell.current_dir(&self.work).output().unwrap();
        if cfg!(windows) {
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("SYNTHETIC-RETRY-HOST-READY"),
                "PowerShell did not reach the isolated native retry: {output:?}"
            );
        }
        output
    }
}

#[cfg(windows)]
impl Drop for Lab {
    fn drop(&mut self) {
        use agit::domain::secret_filter::KeyStore;

        if let Ok(bytes) = fs::read(self.store.join("secret-filter/vault.json"))
            && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let Some(id) = value["vault_id"].as_str()
        {
            let _ = agit::domain::secret_filter::OsKeyStore.delete(id);
        }
    }
}

#[test]
fn fallback_candidates_share_activity_order_across_runtimes_without_adoption() {
    let mut lab = Lab::new(2);
    let codex_id = "cccccccc-0000-4000-8000-000000000001";
    let codex = lab.home.join(".codex/sessions/rollout-recency.jsonl");
    fs::create_dir_all(codex.parent().unwrap()).unwrap();
    fs::write(
        &codex,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "session_meta", "payload": {"id": codex_id, "cwd": lab.work}
            })
        ),
    )
    .unwrap();
    for (path, seconds) in [
        (&lab.sources[0].1, 300),
        (&codex, 200),
        (&lab.sources[1].1, 100),
    ] {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + seconds),
            )
            .unwrap();
    }
    lab.sources.push((codex_id.into(), codex));
    let expected = [&lab.sources[0].0, &lab.sources[2].0, &lab.sources[1].0];
    for adopted in [false, true] {
        if adopted {
            for (index, (id, _)) in lab.sources.iter().enumerate() {
                let runtime = if index == 2 { "codex" } else { "claude-code" };
                let mut link = agit::domain::link::Link::new(runtime, id, Some(&lab.work));
                link.owner = Some("me".into());
                link.agent = Some("qa".into());
                link.branch = Some(format!("line-{index}"));
                agit::domain::link::write(
                    &agit::domain::store::Store::at(lab.store.join("store")),
                    &link,
                )
                .unwrap();
            }
        }
        let before = lab.state();
        for flags in [
            vec![],
            vec!["--quiet"],
            vec!["--json", "--json-version", "1"],
            vec!["--json", "--json-version", "2"],
        ] {
            let output = lab
                .command()
                .env("CODEX_HOME", lab.home.join(".codex"))
                .args(&flags)
                .args(if adopted {
                    vec!["resume", "--no-launch"]
                } else {
                    vec!["import", "--link-only"]
                })
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(8), "{output:?}");
            let text = if flags.contains(&"--json") {
                assert!(output.stderr.is_empty(), "{output:?}");
                let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(value["exit_code"], 8);
                value["diagnostics"]["stderr"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| row["message"].as_str().unwrap())
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                assert!(output.stdout.is_empty(), "{output:?}");
                String::from_utf8(output.stderr).unwrap()
            };
            let positions: Vec<_> = if adopted {
                ["line-0", "line-2", "line-1"]
                    .iter()
                    .map(|id| {
                        text.find(id).unwrap_or_else(|| {
                            panic!("missing candidate {id:?}; flags={flags:?}: {text}")
                        })
                    })
                    .collect()
            } else {
                expected
                    .iter()
                    .map(|id| {
                        text.find(id.as_str()).unwrap_or_else(|| {
                            panic!("missing candidate {id:?}; flags={flags:?}: {text}")
                        })
                    })
                    .collect()
            };
            assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{text}");
            assert_eq!(lab.state(), before);
        }
    }
}

#[test]
fn all_noninteractive_candidates_are_actionable_without_adoption() {
    for count in [1, 2, 17] {
        let lab = Lab::new(count);
        let before = lab.state();
        let output = lab
            .command()
            .args(["import", "--into", "me/qa@work"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(8), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        for (id, _) in &lab.sources {
            assert!(stderr.contains(id), "candidate {id} missing: {stderr}");
        }
        assert!(stderr.contains("agit import <session-id> --into me/qa@work"));
        assert_eq!(lab.state(), before);
    }
}

fn write_pi(dir: &std::path::Path, id: &str, cwd: &std::path::Path, prefix: &str) {
    fs::create_dir_all(dir).unwrap();
    let header = serde_json::json!({"type":"session","version":3,"id":id,"cwd":cwd});
    fs::write(
        dir.join(format!("2026-12-15T06-50-32-855Z_{id}.jsonl")),
        format!("{prefix}{header}\n"),
    )
    .unwrap();
}

#[test]
fn pi_ambiguous_full_id_never_links_a_longer_prefix_match() {
    let lab = Lab::new(0);
    let pi = lab.home.join(".pi/agent/sessions/--work--");
    let omp = lab.home.join(".omp/agent/sessions/plain-slug");
    write_pi(&pi, "shared", &lab.work, "");
    write_pi(&omp, "shared", &lab.work, "");
    write_pi(&omp, "shared-long", &lab.work, "");
    let before = lab.state();
    for runtime in ["pi", "omp"] {
        let result = lab
            .command()
            .args(["import", "shared", "--from", runtime, "--link-only"])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(8), "{result:?}");
        let text = String::from_utf8(result.stderr).unwrap();
        assert!(text.contains("matches 2 sessions"), "{text}");
        assert!(text.contains("PI_CODING_AGENT_DIR"), "{text}");
        assert_eq!(lab.state(), before);
    }
}

#[test]
fn pi_overlapping_roots_list_and_resolve_a_file_once() {
    let lab = Lab::new(0);
    let pi = lab.home.join(".pi/agent/sessions/--work--");
    write_pi(&pi, "unique", &lab.work, "");
    let listed = lab
        .command()
        .env("PI_CODING_AGENT_SESSION_DIR", &pi)
        .args(["import", "--from", "pi", "--into", "me/qa@work"])
        .output()
        .unwrap();
    let text = String::from_utf8(listed.stderr).unwrap();
    assert_eq!(text.matches("unique").count(), 1, "{text}");
    let result = lab
        .command()
        .env("PI_CODING_AGENT_SESSION_DIR", &pi)
        .args(["import", "unique", "--from", "pi", "--link-only"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(lab.store.join("store/pi/unique.json").exists());
}

#[cfg(unix)]
#[test]
fn pi_lineage_sees_one_source_when_omp_aliases_the_agent_directory() {
    let lab = Lab::new(0);
    let pi = lab.home.join(".pi/agent");
    write_pi(&pi.join("sessions/--work--"), "unique", &lab.work, "");
    fs::create_dir_all(lab.home.join(".omp")).unwrap();
    std::os::unix::fs::symlink(&pi, lab.home.join(".omp/agent")).unwrap();

    let before = lab.state();
    let args = ["import", "unique", "--from", "pi", "--into", "me/qa@work"];
    let preview = lab
        .command()
        .args(args)
        .arg("--propose-lineage")
        .output()
        .unwrap();
    assert!(preview.status.success(), "{preview:?}");
    let choice = lab.command().args(args).output().unwrap();
    assert_eq!(choice.status.code(), Some(8), "{choice:?}");
    assert!(
        String::from_utf8_lossy(&choice.stderr).contains("--independent"),
        "{choice:?}"
    );
    assert_eq!(lab.state(), before);
}

#[test]
fn pi_and_omp_share_links_and_list_only_the_headers_project() {
    let lab = Lab::new(0);
    let omp = lab.home.join(".omp/agent");
    let project = omp.join("sessions/plain-slug");
    let pi = lab.home.join(".pi/agent/sessions/--work--");
    let title = "{\"type\":\"title\",\"v\":1,\"title\":\"Sample\"}\n";
    write_pi(&pi, "pi-here", &lab.work, "");
    write_pi(&project, "omp-here", &lab.work, title);
    write_pi(&project, "omp-elsewhere", &lab.home, title);
    write_pi(
        &project,
        "late-header",
        &lab.work,
        "{\"type\":\"message\"}\n",
    );
    let listed = lab
        .command()
        .args(["import", "--from", "pi", "--into", "me/qa@work"])
        .output()
        .unwrap();
    assert_eq!(listed.status.code(), Some(8), "{listed:?}");
    let text = String::from_utf8(listed.stderr).unwrap();
    for id in ["pi-here", "omp-here"] {
        assert_eq!(text.matches(id).count(), 1, "{text}");
    }
    assert!(
        !text.contains("omp-elsewhere") && !text.contains("late-header"),
        "{text}"
    );

    for (runtime, id) in [
        ("pi", "pi-here"),
        ("omp", "omp-here"),
        ("pi", "omp-elsewhere"),
    ] {
        let mut cmd = lab.command();
        if id == "omp-elsewhere" {
            cmd.env("PI_CODING_AGENT_DIR", &omp);
        }
        let result = cmd
            .args(["import", id, "--from", runtime, "--link-only"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(
            lab.store
                .join("store/pi")
                .join(format!("{id}.json"))
                .exists()
        );
    }
}

#[test]
fn workbuddy_candidates_defer_content_until_selected_identity_validation() {
    let mut lab = Lab::new(0);
    let id = "filename-candidate";
    let project = lab
        .home
        .join(".workbuddy-ai/projects")
        .join(agit::adapter::workbuddy::slug_for(&lab.work));
    fs::create_dir_all(&project).unwrap();
    let path = project.join(format!("{id}.jsonl"));
    let mut record = serde_json::json!({
        "type":"message", "role":"user", "sessionId":"recorded-identity", "cwd":lab.work,
        "id":"message-id", "content":[{"type":"input_text", "text":"SYNTHETIC-UNREAD-CONTENT"}]
    });
    fs::write(&path, format!("{record}\n")).unwrap();
    lab.sources.push((id.into(), path.clone()));
    let before = lab.state();

    let listed = lab
        .command()
        .args(["import", "--from", "workbuddy", "--into", "me/qa@work"])
        .output()
        .unwrap();
    assert_eq!(listed.status.code(), Some(8), "{listed:?}");
    assert!(listed.stdout.is_empty(), "{listed:?}");
    let stderr = String::from_utf8(listed.stderr).unwrap();
    assert!(stderr.contains(id), "{stderr}");
    assert!(!stderr.contains("SYNTHETIC-UNREAD-CONTENT"), "{stderr}");
    assert_eq!(lab.state(), before);

    let selected = lab
        .command()
        .args(["import", id, "--from", "workbuddy", "--into", "me/qa@work"])
        .output()
        .unwrap();
    assert!(!selected.status.success(), "{selected:?}");
    let stderr = String::from_utf8(selected.stderr).unwrap();
    assert!(stderr.contains("unavailable: stored_evidence"), "{stderr}");
    assert_eq!(lab.state(), before);

    record["sessionId"] = id.into();
    fs::write(&path, format!("{record}\n")).unwrap();
    let before = lab.state();
    let matching = lab
        .command()
        .args([
            "import",
            id,
            "--from",
            "workbuddy",
            "--into",
            "me/qa@work",
            "--propose-lineage",
        ])
        .output()
        .unwrap();
    assert!(matching.status.success(), "{matching:?}");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&matching.stdout),
        String::from_utf8_lossy(&matching.stderr)
    );
    assert!(!text.contains("stored_evidence"), "{text}");
    assert_eq!(lab.state(), before);
}

#[test]
fn an_ambiguous_explicit_prefix_requires_selection_without_stdout_or_adoption() {
    let lab = Lab::new(2);
    let before = lab.state();
    for quiet in [false, true] {
        for mode in [
            vec!["--link-only"],
            vec!["--into", "me/qa@work", "--independent"],
        ] {
            let mut command = lab.command();
            if quiet {
                command.arg("--quiet");
            }
            let output = command
                .args(["import", "aaaaaaaa", "--from", "claude-code"])
                .args(mode)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(8), "{output:?}");
            assert!(output.stdout.is_empty(), "{output:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(stderr.contains("matches 2 sessions"), "{stderr}");
            for (id, _) in &lab.sources {
                assert!(stderr.contains(id), "candidate {id} missing: {stderr}");
            }
            assert!(stderr.contains("give a longer prefix"), "{stderr}");
            assert_eq!(lab.state(), before);
        }
    }
}

#[test]
fn a_missing_explicit_native_id_is_a_reference_error_without_adoption() {
    for count in [0, 2] {
        let lab = Lab::new(count);
        let before = lab.state();
        for quiet in [false, true] {
            for mode in [
                vec!["--link-only"],
                vec!["--into", "me/qa@work", "--independent"],
            ] {
                let mut command = lab.command();
                if quiet {
                    command.arg("--quiet");
                }
                let output = command
                    .args(["import", "missing-native-session", "--from", "claude-code"])
                    .args(mode)
                    .output()
                    .unwrap();
                assert_eq!(output.status.code(), Some(3), "{output:?}");
                assert!(output.stdout.is_empty(), "{output:?}");
                let stderr = String::from_utf8(output.stderr).unwrap();
                assert!(
                    stderr.contains("no session named `missing-native-session`"),
                    "{stderr}"
                );
                assert_eq!(lab.state(), before);
            }
        }
    }
}

/// A conversation its runtime lists but agit can't read is named, by id, with what is wrong, and
/// nothing is adopted. OpenCode lists the sessions here: one whose record agit can't turn into a
/// transcript, as for a storage format it doesn't read, and one it reads but can't write its copy
/// of, because agit's cache folder is blocked. Carried on, the import opens the transcript file
/// that was never written and fails with the system's bare "No such file or directory", which
/// names neither the conversation nor the cause; told alike, a cache this computer can fix reads
/// as a wait for another agit. `agit save` shows these lines for the conversation.
#[test]
fn a_listed_conversation_agit_cannot_read_is_named_without_adoption() {
    let lab = Lab::new(0);
    let data = lab.home.join(".local/share/opencode");
    fs::create_dir_all(&data).unwrap();
    let database = rusqlite::Connection::open(data.join("opencode.db")).unwrap();
    database
        .execute_batch(
            "CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT NOT NULL);
             CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, parent_id TEXT, directory TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, version TEXT NOT NULL);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, time_created INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL, time_created INTEGER NOT NULL, data TEXT NOT NULL);",
        )
        .unwrap();
    // Listed like any session, but its version is not text, so no transcript can be made of it.
    database
        .execute(
            "INSERT INTO session VALUES ('ses_unreadable', 'global', NULL, ?1, 200, 250, X'00')",
            [lab.work.to_str().unwrap()],
        )
        .unwrap();
    database
        .execute(
            "INSERT INTO session VALUES ('ses_readable', 'global', NULL, ?1, 300, 350, '1.18.13')",
            [lab.work.to_str().unwrap()],
        )
        .unwrap();
    drop(database);
    let import = |id: &str| {
        lab.command()
            .args([
                "import",
                id,
                "--from",
                "opencode",
                "--into",
                "me/qa@work",
                "--independent",
            ])
            .output()
            .unwrap()
    };
    let before = lab.state();
    let output = import("ses_unreadable");
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(
            "agit can't read OpenCode conversation ses_unreadable: it's listed, but its record can't be opened."
        ) && !stderr.contains("os error"),
        "{stderr}"
    );
    assert_eq!(lab.state(), before);

    // A file where agit's cache folder belongs: the record reads, its copy can't be written.
    let cache = lab.store.join("cache/opencode");
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    fs::write(&cache, "not a folder").unwrap();
    let before = lab.state();
    let output = import("ses_readable");
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(&format!(
            "agit can't save OpenCode conversation ses_readable: it couldn't write its copy to {}",
            cache.display()
        )) && !stderr.contains("format"),
        "{stderr}"
    );
    assert_eq!(lab.state(), before);
}

#[cfg(any(unix, all(windows, target_env = "msvc")))]
#[test]
fn a_missing_explicit_native_id_has_the_same_reference_error_in_json() {
    for count in [0, 2] {
        let lab = Lab::new(count);
        let before = lab.state();
        for version in ["1", "2"] {
            for mode in [
                vec!["--link-only"],
                vec!["--into", "me/qa@work", "--independent"],
            ] {
                let output = lab
                    .command()
                    .args([
                        "--json",
                        "--json-version",
                        version,
                        "import",
                        "missing-native-session",
                        "--from",
                        "claude-code",
                    ])
                    .args(mode)
                    .output()
                    .unwrap();
                assert_eq!(output.status.code(), Some(3), "{output:?}");
                assert!(output.stderr.is_empty(), "{output:?}");
                let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(value["schema_version"], version.parse::<u32>().unwrap());
                assert_eq!(value["exit_code"], 3);
                assert_eq!(value["ok"], false);
                assert_eq!(
                    value["result"],
                    serde_json::json!({"format":"empty", "kind":"import"})
                );
                assert_eq!(value.get("fix").is_some(), version == "2");
                assert!(
                    value["diagnostics"]["stderr"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|row| row["level"] == "error"
                            && row["message"]
                                .as_str()
                                .unwrap()
                                .contains("no session named `missing-native-session`")),
                    "{value}"
                );
                assert_eq!(lab.state(), before);
            }
        }
    }
}

#[test]
fn ambiguous_prefix_diagnostics_keep_the_candidate_limit() {
    let lab = Lab::new(9);
    let before = lab.state();
    let output = lab
        .command()
        .args(["import", "aaaaaaaa", "--from", "claude-code", "--link-only"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("matches 9 sessions"), "{stderr}");
    let listed = lab
        .sources
        .iter()
        .filter(|(id, _)| stderr.contains(id))
        .count();
    assert_eq!(listed, 8, "{stderr}");
    assert_eq!(lab.state(), before);
}

#[cfg(any(unix, all(windows, target_env = "msvc")))]
#[test]
fn ambiguous_prefix_json_keeps_candidates_in_diagnostics_and_requires_selection() {
    let lab = Lab::new(2);
    let before = lab.state();
    for version in ["1", "2"] {
        for mode in [
            vec!["--link-only"],
            vec!["--into", "me/qa@work", "--independent"],
        ] {
            let output = lab
                .command()
                .args([
                    "--json",
                    "--json-version",
                    version,
                    "import",
                    "aaaaaaaa",
                    "--from",
                    "claude-code",
                ])
                .args(mode)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(8), "{output:?}");
            assert!(output.stderr.is_empty(), "{output:?}");
            let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value["schema_version"], version.parse::<u32>().unwrap());
            assert_eq!(value["exit_code"], 8);
            assert_eq!(value["ok"], false);
            assert_eq!(
                value["result"],
                serde_json::json!({"format":"empty", "kind":"import"})
            );
            assert_eq!(value.get("fix").is_some(), version == "2");
            let diagnostics = value["diagnostics"]["stderr"].as_array().unwrap();
            for (id, _) in &lab.sources {
                assert!(
                    diagnostics
                        .iter()
                        .any(|row| row["message"].as_str().unwrap().contains(id)),
                    "{value}"
                );
            }
            assert!(
                diagnostics.iter().any(|row| row["level"] == "error"
                    && row["message"]
                        .as_str()
                        .unwrap()
                        .contains("matches 2 sessions")),
                "{value}"
            );
            assert_eq!(lab.state(), before);
        }
    }
}

#[test]
fn a_longer_or_exact_native_id_selects_only_the_named_source() {
    for exact in [false, true] {
        let mut lab = Lab::new(2);
        let selected = "aaaaaaaa-0000-4000-8000-111111111111";
        let (old_id, old_path) = &lab.sources[1];
        let text = fs::read_to_string(old_path)
            .unwrap()
            .replace(old_id, selected);
        let path = old_path.with_file_name(format!("{selected}.jsonl"));
        fs::write(&path, text).unwrap();
        fs::remove_file(old_path).unwrap();
        lab.sources[1] = (selected.into(), path);
        let before = lab.state();
        let selector = if exact { selected } else { &selected[..25] };
        let output = lab
            .command()
            .args(["import", selector, "--from", "claude-code", "--link-only"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let link_path = lab
            .store
            .join("store/claude-code")
            .join(format!("{selected}.json"));
        let link = agit::domain::link::get(
            &agit::domain::store::Store::at(lab.store.join("store")),
            "claude-code",
            selected,
        )
        .unwrap();
        assert_eq!(link.session_id, selected);
        assert_eq!(link.source, "claude-code");
        let mut after = lab.state();
        assert!(after.remove(&link_path).is_some());
        assert_eq!(
            after.remove(&link_path.with_extension("json.lock")),
            Some(Vec::new())
        );
        assert_eq!(after, before);
    }
}

#[test]
fn no_candidates_is_an_empty_result() {
    let lab = Lab::new(0);
    let before = lab.state();
    let output = lab
        .command()
        .args(["import", "--into", "me/qa@work"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("no unadopted sessions")
    );
    assert_eq!(lab.state(), before);
}

#[test]
fn an_explicit_native_id_still_selects_only_that_transcript() {
    let lab = Lab::new(2);
    let output = lab
        .command()
        .args([
            "import",
            &lab.sources[1].0,
            "--into",
            "me/qa@work",
            "--independent",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let linked = lab.store.join("store/claude-code");
    assert!(!linked.join(format!("{}.json", lab.sources[0].0)).exists());
    assert!(linked.join(format!("{}.json", lab.sources[1].0)).exists());
    let output = lab
        .command()
        .args(["log", "me/qa@work", "--oneline"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("SYNTHETIC-CANDIDATE-1"), "{stdout}");
    assert!(!stdout.contains("SYNTHETIC-CANDIDATE-0"), "{stdout}");
}

/// A historical import authors each turn commit when that turn happened and commits it at import
/// time, and `--milestone-turn` puts the milestone on the named turn alone. Keeping the import
/// time as the author date makes `show` report yesterday's session as just recorded; ignoring the
/// turn puts the milestone on the last one; checking the turn only after writing leaves a branch
/// behind for a refused import; reporting success when a repeated import lands nothing drops the
/// named milestone silently.
#[test]
fn a_historical_import_dates_its_turns_and_places_the_milestone_on_the_named_turn() {
    let lab = Lab::new(1);
    let (id, path) = &lab.sources[0];
    let record = |kind: &str, uuid: &str, content: &str, at: &str| {
        let role = if kind == "user" { "user" } else { "assistant" };
        format!(
            "{}\n",
            serde_json::json!({"type":kind, "sessionId":id, "cwd":lab.work, "uuid":uuid,
                "timestamp":at, "message":{"role":role, "content":content}})
        )
    };
    let first_end = "2026-09-28T13:40:00.000Z";
    let second_end = "2026-09-28T13:53:55.000Z";
    fs::write(
        path,
        [
            record(
                "user",
                "u1",
                "Build the deliverable",
                "2026-09-28T13:38:48.000Z",
            ),
            record("assistant", "a1", "Built reconstruction.pptx", first_end),
            record("user", "u2", "Polish the notes", "2026-09-28T13:50:00.000Z"),
            record("assistant", "a2", "Notes polished", second_end),
        ]
        .concat(),
    )
    .unwrap();
    let import = |turn: &str| {
        lab.command()
            .args(["import", id, "--into", "me/qa@dated", "--independent"])
            .args(["--milestone", "deliverable", "--milestone-turn", turn])
            .output()
            .unwrap()
    };
    let repo = lab.store.join("repos/me/qa");
    let branch_exists = || {
        Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-parse", "--verify", "--quiet", "refs/heads/dated"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap()
            .status
            .success()
    };

    let refused = import("3");
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("turn #3"),
        "{refused:?}"
    );
    assert!(!branch_exists(), "a refused milestone turn lands nothing");

    let imported = import("1");
    assert!(imported.status.success(), "{imported:?}");
    let epoch = |at: &str| {
        chrono::DateTime::parse_from_rfc3339(at)
            .unwrap()
            .timestamp()
    };
    let log = target_git(
        &lab,
        &repo,
        &[
            "log",
            "--reverse",
            "--format=%at %ct %s",
            "-n",
            "2",
            "dated",
        ],
    );
    let turns: Vec<(i64, i64)> = log
        .lines()
        .map(|line| {
            let mut fields = line.split(' ');
            let authored = fields.next().unwrap().parse().unwrap();
            let committed = fields.next().unwrap().parse().unwrap();
            (authored, committed)
        })
        .collect();
    assert_eq!(
        turns.iter().map(|turn| turn.0).collect::<Vec<_>>(),
        [epoch(first_end), epoch(second_end)],
        "{log}"
    );
    assert!(turns.iter().all(|turn| turn.1 > epoch(second_end)), "{log}");
    let milestone = |rev: &str| -> Option<String> {
        serde_json::from_str::<agit::domain::meta::Meta>(&target_git(
            &lab,
            &repo,
            &["show", &format!("{rev}:session/meta.json")],
        ))
        .unwrap()
        .milestone
    };
    assert_eq!(milestone("dated~1").as_deref(), Some("deliverable"));
    assert_eq!(milestone("dated"), None);

    let settled = import("2");
    assert!(
        !settled.status.success()
            && String::from_utf8_lossy(&settled.stderr).contains("nothing new to settle"),
        "a named milestone turn is refused when the import lands nothing: {settled:?}"
    );

    let shown = lab
        .command()
        .args(["show", "me/qa@dated"])
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&shown.stdout);
    assert!(shown.contains("imported"), "{shown}");
}

/// Importing a session other than the one the runtime variable names is allowed — nested runtimes
/// and earlier conversations are legitimate — but it is never silent: a JSON warning names both
/// identities, and with automatic pushing on that import stays local. Importing the conversation
/// the variable names carries no warning and pushes as usual. A guard that refuses fails the first
/// import; one that warns whenever a variable is set, or compares nothing, fails the second; one
/// that only warns lets the first import reach the automatic push.
#[test]
fn importing_another_session_than_the_current_one_warns_with_both_ids() {
    let lab = Lab::new(2);
    let (current, other) = (&lab.sources[0].0, &lab.sources[1].0);
    let configured = lab
        .command()
        .args(["config", "push.auto", "true"])
        .output()
        .unwrap();
    assert!(configured.status.success(), "{configured:?}");
    let import = |session: &str, branch: &str| {
        let output = lab
            .command()
            .env("CLAUDE_CODE_SESSION_ID", current)
            .args([
                "--json",
                "import",
                session,
                "--from",
                "claude-code",
                "--into",
                &format!("me/qa@{branch}"),
                "--independent",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        value["diagnostics"]["stderr"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["level"] == "warning")
            .filter_map(|row| row["message"].as_str().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    let names_both =
        |message: &String| message.contains(current.as_str()) && message.contains(other.as_str());

    let warnings = import(other, "work");
    assert!(warnings.iter().any(names_both), "{warnings:?}");
    assert!(
        warnings
            .iter()
            .any(|message| message.contains("not pushed automatically")),
        "{warnings:?}"
    );
    assert!(
        !warnings
            .iter()
            .any(|message| message.contains("automatic push failed")),
        "{warnings:?}"
    );
    assert!(
        lab.store
            .join(format!("store/claude-code/{other}.json"))
            .exists()
    );

    let warnings = import(current, "own");
    assert!(!warnings.iter().any(names_both), "{warnings:?}");
    assert!(
        warnings
            .iter()
            .any(|message| message.contains("automatic push failed")),
        "{warnings:?}"
    );
}

#[test]
fn a_link_only_retry_preserves_its_mode_without_inventing_a_target() {
    let lab = Lab::new(1);
    let before = lab.state();
    let output = lab
        .command()
        .args(["import", "--link-only"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("agit import <session-id> --from <runtime> --link-only"),
        "{stderr}"
    );
    assert!(!stderr.contains("--into"), "{stderr}");
    assert_eq!(lab.state(), before);
}

#[test]
fn retry_templates_preserve_known_options_and_request_only_missing_target_parts() {
    let lab = Lab::new(1);
    let before = lab.state();
    for (args, expected) in [
        (
            vec!["import", "-b", "work"],
            "agit import <session-id> -b work --from <runtime> --into <owner/repo>",
        ),
        (
            vec!["import", "--repo", "me/qa"],
            "agit import <session-id> --into me/qa --from <runtime> -b <branch>",
        ),
        (
            vec!["import", "-n", "qa"],
            "agit import <session-id> -n qa --from <runtime> --into <owner/repo>@<branch>",
        ),
        (
            vec![
                "import",
                "-n",
                "qa",
                "-b",
                "work",
                "--from",
                "cc",
                "--onto",
                "me/qa@base",
                "--privacy",
            ],
            "agit import <session-id> -n qa -b work --from cc --onto me/qa@base --privacy",
        ),
    ] {
        let output = lab.command().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(8), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.lines().last().unwrap().ends_with(expected),
            "{stderr}"
        );
    }
    assert_eq!(lab.state(), before);
}

#[test]
fn candidates_respect_the_runtime_preserved_in_the_retry_template() {
    let lab = Lab::new(1);
    let before = lab.state();
    let output = lab
        .command()
        .args(["import", "--into", "me/qa@work", "--from", "codex"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("no unadopted sessions")
    );
    assert!(
        !String::from_utf8(output.stderr)
            .unwrap()
            .contains(&lab.sources[0].0)
    );

    let output = lab
        .command()
        .args(["import", "--into", "me/qa@work", "--from", "cc"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(&lab.sources[0].0), "{stderr}");
    assert!(stderr.contains("--into me/qa@work --from cc"), "{stderr}");

    let output = lab
        .command()
        .args(["import", "--into", "me/qa@work", "--from", "not-a-runtime"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(lab.state(), before);
}

#[test]
fn an_existing_link_excludes_only_its_own_runtime_identity() {
    let lab = Lab::new(2);
    for (runtime, id) in [
        ("codex", &lab.sources[0].0),
        ("claude-code", &lab.sources[1].0),
    ] {
        let path = lab
            .store
            .join("store")
            .join(runtime)
            .join(format!("{id}.json"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "{}\n").unwrap();
    }
    let before = lab.state();
    let output = lab
        .command()
        .args(["import", "--into", "me/qa@work", "--from", "cc"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(&lab.sources[0].0), "{stderr}");
    assert!(!stderr.contains(&lab.sources[1].0), "{stderr}");
    assert_eq!(lab.state(), before);
}

#[test]
fn filling_the_runtime_and_id_from_the_candidate_table_selects_only_that_source() {
    for runtime in ["claude-code", "codex"] {
        let mut lab = Lab::new(1);
        let id = lab.sources[0].0.clone();
        let directory = lab.home.join(".codex/sessions/2026/09/08");
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!("rollout-2026-09-08T00-00-00-{id}.jsonl"));
        fs::write(&path, [
            serde_json::json!({"type":"session_meta", "payload":{"id":id,"cwd":lab.work}}),
            serde_json::json!({"type":"response_item", "payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"SYNTHETIC-CODEX"}]}}),
        ].map(|record| format!("{record}\n")).concat()).unwrap();
        lab.sources.push((id.clone(), path));
        let before = lab.state();
        let output = lab
            .command()
            .args(["import", "--link-only"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(8), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("claude-code") && stderr.contains("codex"),
            "{stderr}"
        );
        assert_eq!(stderr.matches(&id).count(), 2, "{stderr}");
        assert_eq!(lab.state(), before);
        let template = stderr
            .lines()
            .find_map(|line| line.split_once("agit import ").map(|(_, rest)| rest))
            .unwrap();
        assert!(template.contains("--from <runtime>"), "{template}");
        let output = lab.retry(template, &id, runtime);
        assert!(output.status.success(), "{output:?}");
        for candidate_runtime in ["claude-code", "codex"] {
            assert_eq!(
                lab.store
                    .join("store")
                    .join(candidate_runtime)
                    .join(format!("{id}.json"))
                    .exists(),
                candidate_runtime == runtime,
                "retry did not select {runtime}: {output:?}"
            );
        }
    }
}

#[test]
fn the_retry_template_preserves_shell_sensitive_known_arguments() {
    for (branch, separate_branch) in [
        ("work;literal'\u{2018}\u{2019}\u{201a}\u{201b}branch", false),
        ("@branch", true),
    ] {
        let lab = Lab::new(2);
        let destination = format!("me/qa@{branch}");
        let mut command = lab.command();
        if separate_branch {
            command.args(["import", "--into", "me/qa", "-b", branch]);
        } else {
            command.args(["import", "--into", &destination]);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(8), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        let template = stderr
            .lines()
            .find_map(|line| line.split_once("agit import ").map(|(_, rest)| rest))
            .unwrap();
        let output = lab.retry(
            &format!("{template} --independent"),
            &lab.sources[1].0,
            "claude-code",
        );
        assert!(output.status.success(), "{output:?}");
        let link: serde_json::Value = serde_json::from_slice(
            &fs::read(
                lab.store
                    .join("store/claude-code")
                    .join(format!("{}.json", lab.sources[1].0)),
            )
            .unwrap_or_else(|error| panic!("retry produced no readable link: {error}; {output:?}")),
        )
        .unwrap();
        assert_eq!(link["branch"], branch);
        assert!(
            !lab.store
                .join("store/claude-code")
                .join(format!("{}.json", lab.sources[0].0))
                .exists()
        );
    }
}

#[test]
fn an_explicit_independent_decision_survives_the_no_id_retry() {
    let lab = Lab::new(2);
    let before = lab.state();
    let output = lab
        .command()
        .args(["import", "--into", "me/qa@work", "--independent"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    let template = stderr
        .lines()
        .find_map(|line| line.split_once("agit import ").map(|(_, rest)| rest))
        .unwrap();
    assert!(template.ends_with("--independent"), "{template}");
    assert_eq!(lab.state(), before);
    let retry = lab.retry(template, &lab.sources[1].0, "claude-code");
    assert!(retry.status.success(), "{retry:?}");
    let directory = lab.store.join("store/claude-code");
    assert!(
        directory
            .join(format!("{}.json", lab.sources[1].0))
            .exists()
    );
    assert!(
        !directory
            .join(format!("{}.json", lab.sources[0].0))
            .exists()
    );
}

fn target_selection_state(lab: &Lab) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut result = BTreeMap::new();
    for root in [
        lab.store.join("repos"),
        lab.store.join("store"),
        lab.store.join("secret-filter"),
        lab.home.join(".claude"),
    ] {
        if root.exists() {
            for entry in walkdir::WalkDir::new(root) {
                let entry = entry.unwrap();
                let bytes = entry
                    .file_type()
                    .is_file()
                    .then(|| fs::read(entry.path()).unwrap());
                result.insert(entry.path().to_owned(), bytes);
            }
        }
    }
    result
}

fn target_git(lab: &Lab, repo: &std::path::Path, args: &[&str]) -> String {
    let environment = lab.command();
    let mut command = Command::new("git");
    command.env_clear_local();
    for (key, value) in environment.get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        }
    }
    let output = command
        .args(["-c", "commit.gpgsign=false", "-C"])
        .arg(repo)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn competing_checkout(lab: &Lab) -> PathBuf {
    let path = lab.store.join("repos/other/qa");
    fs::create_dir_all(path.join("session")).unwrap();
    target_git(lab, &path, &["init", "-q", "--initial-branch=main"]);
    fs::write(
        path.join("session/meta.json"),
        "{\"layout\":\"v1\",\"line\":\"file\",\"kind\":\"file\"}\n",
    )
    .unwrap();
    target_git(lab, &path, &["add", "."]);
    target_git(
        lab,
        &path,
        &[
            "-c",
            "user.name=Synthetic",
            "-c",
            "user.email=synthetic@example.test",
            "commit",
            "-qm",
            "synthetic competitor",
        ],
    );
    path
}

/// Selection failures cannot adopt a link, create a privacy copy or touch either checkout.
#[test]
fn legacy_import_target_refusals_precede_adoption_and_privacy_writes() {
    let lab = Lab::new(1);
    let repo = lab.store.join("repos/me/qa");
    competing_checkout(&lab);
    target_git(&lab, &repo, &["branch", "collision", "main"]);
    target_git(&lab, &repo, &["tag", "collision", "main"]);
    let cases = [
        (
            vec!["-n", "qa", "-b", "selected", "--independent"],
            8,
            vec!["me/qa", "other/qa"],
        ),
        (
            vec!["--into", "me/qa@selected", "--onto", "collision"],
            8,
            vec!["branch collision", "tag collision"],
        ),
        (
            vec!["--into", "me/qa@selected", "--onto", "absent"],
            3,
            vec!["not a branch, tag, or commit prefix"],
        ),
        (
            vec!["--into", "me/absent@selected", "--onto", "main"],
            3,
            vec!["requires an existing destination repository"],
        ),
        (vec!["--independent"], 2, vec!["needs a destination agent"]),
    ];
    for (arguments, code, candidates) in cases {
        for privacy in [false, true] {
            for flags in [
                vec![],
                vec!["--quiet"],
                vec!["--json", "--json-version", "1"],
                vec!["--json", "--json-version", "2"],
            ] {
                let before = target_selection_state(&lab);
                let mut command = lab.command();
                command
                    .args(&flags)
                    .args(["import", &lab.sources[0].0, "--from", "claude-code"])
                    .args(&arguments);
                if privacy {
                    command.arg("--privacy");
                }
                let output = command.stdin(std::process::Stdio::null()).output().unwrap();
                assert_eq!(
                    output.status.code(),
                    Some(code),
                    "{arguments:?}: {output:?}"
                );
                assert_eq!(
                    target_selection_state(&lab),
                    before,
                    "target refusal changed source or destination data"
                );
                let diagnostic = if flags.contains(&"--json") {
                    assert!(output.stderr.is_empty(), "{output:?}");
                    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                    assert_eq!(value["ok"], false);
                    assert_eq!(value["exit_code"], code);
                    assert_eq!(
                        value["schema_version"],
                        flags.last().unwrap().parse::<u64>().unwrap()
                    );
                    assert_eq!(value["result"]["format"], "empty");
                    value["diagnostics"]["stderr"].to_string()
                } else {
                    assert!(output.stdout.is_empty(), "{output:?}");
                    String::from_utf8(output.stderr).unwrap()
                };
                for candidate in &candidates {
                    assert!(
                        diagnostic.contains(candidate),
                        "missing {candidate}: {diagnostic}"
                    );
                }
            }
        }
    }
}

/// Invalid branch names cannot create a native copy, adoption claim or destination repository.
#[test]
fn invalid_import_branch_names_precede_all_local_writes() {
    let lab = Lab::new(1);
    for name in ["qa", "absent"] {
        for branch in ["bad.lock", "foo//bar", "HEAD", "-topic", "@{-1}"] {
            for privacy in [false, true] {
                for flags in [
                    vec![],
                    vec!["--quiet"],
                    vec!["--json", "--json-version", "1"],
                    vec!["--json", "--json-version", "2"],
                ] {
                    let before = target_selection_state(&lab);
                    let mut command = lab.command();
                    command
                        .args(&flags)
                        .args([
                            "import",
                            &lab.sources[0].0,
                            "--from",
                            "claude-code",
                            "-n",
                            name,
                            "--independent",
                        ])
                        .arg(format!("--branch={branch}"));
                    if privacy {
                        command.arg("--privacy");
                    }
                    let output = command.stdin(std::process::Stdio::null()).output().unwrap();
                    assert_eq!(output.status.code(), Some(2), "{name}@{branch}: {output:?}");
                    assert_eq!(
                        target_selection_state(&lab),
                        before,
                        "invalid branch selection changed source or destination data"
                    );
                    let diagnostic = if flags.contains(&"--json") {
                        assert!(output.stderr.is_empty(), "{output:?}");
                        let value: serde_json::Value =
                            serde_json::from_slice(&output.stdout).unwrap();
                        assert_eq!(value["ok"], false);
                        assert_eq!(value["exit_code"], 2);
                        assert_eq!(
                            value["schema_version"],
                            flags.last().unwrap().parse::<u64>().unwrap()
                        );
                        assert_eq!(value["result"]["format"], "empty");
                        value["diagnostics"]["stderr"].to_string()
                    } else {
                        assert!(output.stdout.is_empty(), "{output:?}");
                        String::from_utf8(output.stderr).unwrap()
                    };
                    assert!(
                        diagnostic.contains("not a valid Git ref"),
                        "{name}@{branch}: {diagnostic}"
                    );
                }
            }
        }
    }
}

/// Hierarchical branch names remain available even when the destination does not exist yet.
#[test]
fn import_branch_preflight_accepts_hierarchical_names_for_new_repositories() {
    let lab = Lab::new(1);
    let source = fs::read(&lab.sources[0].1).unwrap();
    let output = lab
        .command()
        .args([
            "import",
            &lab.sources[0].0,
            "--from",
            "claude-code",
            "-n",
            "absent",
            "-b",
            "topic/valid",
            "--independent",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let store = agit::domain::store::Store::at(lab.store.join("store"));
    let link = agit::domain::link::get(&store, "claude-code", &lab.sources[0].0).unwrap();
    assert_eq!(
        (
            link.owner.as_deref(),
            link.agent.as_deref(),
            link.branch.as_deref()
        ),
        (Some("me"), Some("absent"), Some("topic/valid"))
    );
    target_git(
        &lab,
        &lab.store.join("repos/me/absent"),
        &["show-ref", "--verify", "refs/heads/topic/valid"],
    );
    assert_eq!(fs::read(&lab.sources[0].1).unwrap(), source);
}

/// An explicit owner disambiguates a name without borrowing another checkout's history.
#[test]
fn legacy_import_consumes_the_explicit_checkout_with_a_competing_name() {
    let lab = Lab::new(1);
    let competitor = competing_checkout(&lab);
    let competitor_refs = target_git(&lab, &competitor, &["show-ref"]);
    let source = fs::read(&lab.sources[0].1).unwrap();
    let output = lab
        .command()
        .args([
            "import",
            &lab.sources[0].0,
            "--from",
            "claude-code",
            "--into",
            "me/qa@selected",
            "--independent",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let store = agit::domain::store::Store::at(lab.store.join("store"));
    let link = agit::domain::link::get(&store, "claude-code", &lab.sources[0].0).unwrap();
    assert_eq!(
        (
            link.owner.as_deref(),
            link.agent.as_deref(),
            link.branch.as_deref()
        ),
        (Some("me"), Some("qa"), Some("selected"))
    );
    target_git(
        &lab,
        &lab.store.join("repos/me/qa"),
        &["show-ref", "--verify", "refs/heads/selected"],
    );
    assert_eq!(
        target_git(&lab, &competitor, &["show-ref"]),
        competitor_refs
    );
    assert_eq!(fs::read(&lab.sources[0].1).unwrap(), source);
}

/// Repository qualifiers and partial selectors cannot be discarded during base selection.
#[test]
fn legacy_import_onto_scope_refusals_preserve_all_source_and_destination_data() {
    let lab = Lab::new(1);
    competing_checkout(&lab);
    let cases = [
        ("other/qa@main", None, 2, "selected destination repository"),
        ("other@main", None, 2, "selected destination repository"),
        ("@", Some("other/qa@main"), 2, "session repository"),
        ("me/qa@@", Some("other/qa@main"), 2, "session repository"),
        ("qa@main", None, 8, "names multiple local repos"),
        ("main#1.1", None, 2, "requires a whole commit"),
        ("main#1..#1", None, 2, "requires a whole commit"),
        ("main:AGENTS.md", None, 2, "requires a whole commit"),
    ];
    for (onto, session, code, diagnostic) in cases {
        for privacy in [false, true] {
            for flags in [
                vec![],
                vec!["--quiet"],
                vec!["--json", "--json-version", "1"],
                vec!["--json", "--json-version", "2"],
            ] {
                let before = target_selection_state(&lab);
                let mut command = lab.command();
                command.args(&flags).args([
                    "import",
                    &lab.sources[0].0,
                    "--from",
                    "claude-code",
                    "--into",
                    "me/qa@selected",
                    "--onto",
                    onto,
                ]);
                if let Some(session) = session {
                    command.env("AGIT_SESSION", session);
                }
                if privacy {
                    command.arg("--privacy");
                }
                let output = command.stdin(std::process::Stdio::null()).output().unwrap();
                assert_eq!(output.status.code(), Some(code), "{onto}: {output:?}");
                assert_eq!(target_selection_state(&lab), before);
                let text = if flags.contains(&"--json") {
                    assert!(output.stderr.is_empty(), "{output:?}");
                    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                    assert_eq!(value["ok"], false);
                    assert_eq!(value["exit_code"], code);
                    assert_eq!(value["result"]["format"], "empty");
                    value["diagnostics"]["stderr"].to_string()
                } else {
                    assert!(output.stdout.is_empty(), "{output:?}");
                    String::from_utf8(output.stderr).unwrap()
                };
                assert!(text.contains(diagnostic), "{onto}: {text}");
                if code == 8 {
                    assert!(
                        text.contains("me/qa") && text.contains("other/qa"),
                        "{text}"
                    );
                }
            }
        }
    }
}

/// Same-repository qualifiers and historic whole commits retain their selected lineage.
#[test]
fn legacy_import_onto_accepts_qualified_session_and_historic_commit_targets() {
    let lab = Lab::new(1);
    let repo = lab.store.join("repos/me/qa");
    let source = fs::read(&lab.sources[0].1).unwrap();
    let seed = lab
        .command()
        .args([
            "import",
            &lab.sources[0].0,
            "--from",
            "claude-code",
            "--into",
            "me/qa@seed",
            "--independent",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(seed.status.success(), "{seed:?}");
    let main = target_git(&lab, &repo, &["rev-parse", "main"]);
    let seed = target_git(&lab, &repo, &["rev-parse", "seed"]);
    let cases = [
        ("main", None, main.as_str()),
        ("me/qa@main", None, main.as_str()),
        ("qa@main", None, main.as_str()),
        ("@", Some("me/qa@main"), main.as_str()),
        ("seed~0", None, seed.as_str()),
        ("seed#1", None, seed.as_str()),
        ("me/qa@seed#1", None, seed.as_str()),
    ];
    for (i, (onto, session, expected)) in cases.into_iter().enumerate() {
        let branch = format!("positive-{i}");
        let mut command = lab.command();
        command.args([
            "-y",
            "import",
            &lab.sources[0].0,
            "--from",
            "claude-code",
            "--into",
            &format!("me/qa@{branch}"),
            "--onto",
            onto,
        ]);
        if let Some(session) = session {
            command.env("AGIT_SESSION", session);
        }
        let output = command.stdin(std::process::Stdio::null()).output().unwrap();
        assert!(output.status.success(), "{onto}: {output:?}");
        let history = target_git(&lab, &repo, &["rev-list", "--first-parent", &branch]);
        assert!(
            history.lines().any(|oid| oid == expected),
            "{onto}: {history}"
        );
        let store = agit::domain::store::Store::at(lab.store.join("store"));
        let link = agit::domain::link::get(&store, "claude-code", &lab.sources[0].0).unwrap();
        assert_eq!(
            (
                link.owner.as_deref(),
                link.agent.as_deref(),
                link.branch.as_deref()
            ),
            (Some("me"), Some("qa"), Some(branch.as_str()))
        );
        assert_eq!(fs::read(&lab.sources[0].1).unwrap(), source);
    }
}

/// Import applies explicit blocks before allows and preserves the native transcript.
#[test]
fn device_policy_precedence_applies_during_import() {
    use std::io::Write;
    use std::process::Stdio;

    let lab = Lab::new(1);
    let entropy = "Qz7mXv9LpZ4tNc8WjF3bHy6sVd1aGe5uKr2dF";
    let provider = "ghp_R7kQ2mXv9LpZ4tNc8WjF3bHy6sVd1aGe5uKr";
    let registered = "blue horse battery";
    let preset = "abcdefghijklmnopqrstuvwxyz";
    let protected = "AKIA4X7QZ2M5RT6VW3JH";
    let source = &lab.sources[0].1;
    // The import summary must not truncate an allowed value into a different candidate.
    let content = fs::read_to_string(source).unwrap().replace(
        "SYNTHETIC-CANDIDATE-0",
        &format!("This fixture checks device allowances across imported content and saved history: {entropy} {provider} {registered} {preset} {protected}"),
    );
    fs::write(source, &content).unwrap();
    fs::write(
        lab.store.join(".agit-allow-secrets"),
        format!("{entropy}\n{provider}\n{registered}\n"),
    )
    .unwrap();
    let mut child = lab
        .command()
        .args(["secrets", "add", "fixture", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(registered.as_bytes())
        .unwrap();
    let added = child.wait_with_output().unwrap();
    assert!(added.status.success(), "{added:?}");

    let imported = lab
        .command()
        .args([
            "import",
            &lab.sources[0].0,
            "--from",
            "claude-code",
            "--into",
            "me/qa@allowed",
            "--independent",
        ])
        .output()
        .unwrap();
    assert!(imported.status.success(), "{imported:?}");
    assert_eq!(fs::read_to_string(source).unwrap(), content);
    let repo = lab.store.join("repos/me/qa");
    let ids = target_git(&lab, &repo, &["show", "allowed:LOG"]);
    let log: String = ids
        .lines()
        .map(|id| {
            let path = agit::domain::meta::event_path(id).unwrap();
            target_git(&lab, &repo, &["show", &format!("allowed:{path}")])
        })
        .collect();
    for value in [entropy, provider, preset] {
        assert!(
            log.contains(value),
            "allowed candidate {value} remains literal"
        );
    }
    assert!(!log.contains(registered));
    assert!(!log.contains(protected));
    assert!(log.contains("\u{2039}secret:"));
}

/// Creator authority survives link-only adoption and later committers while observations are
/// protected. A live turn's commit message carries registered values only as placeholders, in
/// its subject and in its milestone line alike, because plain publication sends that message as
/// written. A subject cut from the raw prompt before protection puts a fragment of the value on
/// the branch that no rule matches any more, and a subject cut inside a placeholder shows half of
/// it; a pass over the finished message that rewrote protected text would make the message's
/// milestone differ from the meta's.
#[test]
fn imported_and_live_metadata_remain_publishable() {
    use std::io::Write;
    use std::process::Stdio;

    let lab = Lab::new(1);
    let select_account = |account: &str| {
        let path = lab.store.join("credentials").join(format!(
            "{}.json",
            agit::infra::config::hub_host_key(HUB).unwrap()
        ));
        let mut credential = agit::infra::credentials::load_at(&path).unwrap();
        credential.account_id = Some(account.into());
        agit::infra::credentials::save_at(&path, &credential).unwrap();
    };
    select_account("creator-a");
    let adopt = || {
        let adopted = lab
            .command()
            .args([
                "import",
                &lab.sources[0].0,
                "--from",
                "claude-code",
                "--link-only",
            ])
            .output()
            .unwrap();
        assert!(adopted.status.success(), "{adopted:?}");
        agit::domain::link::get(
            &agit::domain::store::Store::at(lab.store.join("store")),
            "claude-code",
            &lab.sources[0].0,
        )
        .unwrap()
        .session_privacy
        .unwrap()
    };
    let ownership = adopt();
    assert_eq!(ownership.creator.as_deref(), Some("creator-a"));
    assert_eq!(
        ownership.scheme,
        agit::domain::session_privacy::SessionScheme::Plain
    );
    select_account("committer-b");
    assert_eq!(adopt(), ownership);
    let secret = "SYNTHETIC-PRIVATE-ORIGIN";
    let add_rule = |name: &str, value: &str| {
        let mut child = lab
            .command()
            .args(["secrets", "add", name, "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(value.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    add_rule("origin", secret);
    // A relative fragment remains outside preset absolute-path allowances.
    let workspace_fragment = PathBuf::from(lab.work.parent().unwrap().file_name().unwrap())
        .join(lab.work.file_name().unwrap());
    add_rule("workspace", workspace_fragment.to_str().unwrap());
    target_git(&lab, &lab.work, &["init", "-q", "--initial-branch=main"]);
    target_git(
        &lab,
        &lab.work,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit",
            "--allow-empty",
            "-m",
            "Fixture",
        ],
    );
    target_git(
        &lab,
        &lab.work,
        &[
            "remote",
            "add",
            "origin",
            &format!("https://{secret}.example.test/repo.git"),
        ],
    );
    target_git(&lab, &lab.work, &["checkout", "-b", secret]);
    let source = &lab.sources[0].1;
    let mut native = fs::OpenOptions::new().append(true).open(source).unwrap();
    writeln!(
        native,
        "{}",
        serde_json::json!({"type":"custom-title","customTitle":format!("{secret} session")})
    )
    .unwrap();
    let original = fs::read(source).unwrap();
    let imported = lab
        .command()
        .args([
            "import",
            &lab.sources[0].0,
            "--from",
            "claude-code",
            "--into",
            "me/qa@metadata",
            "--independent",
        ])
        .output()
        .unwrap();
    assert!(imported.status.success(), "{imported:?}");
    assert_eq!(fs::read(source).unwrap(), original);
    let repo = lab.store.join("repos/me/qa");
    let metadata = target_git(&lab, &repo, &["show", "metadata:session/meta.json"]);
    assert!(
        !metadata.contains(secret),
        "Code observations must be protected"
    );
    let snapshot: agit::domain::meta::Meta = serde_json::from_str(&metadata).unwrap();
    agit::domain::meta::validate(&snapshot).unwrap();
    assert_eq!(snapshot.session_privacy.as_ref(), Some(&ownership));
    assert_eq!(
        snapshot.committer_account.as_ref().unwrap().account_id,
        "committer-b"
    );
    let birth: agit::domain::meta::Meta = serde_json::from_str(&target_git(
        &lab,
        &repo,
        &["show", "metadata^:session/meta.json"],
    ))
    .unwrap();
    assert_eq!(birth.session, snapshot.session);
    assert_eq!(birth.session_privacy.as_ref(), Some(&ownership));
    // The Hub refuses a claimed session line without a cwd; the birth is born before settlement
    // fills the link, so it must take the transcript's cwd itself.
    assert!(!birth.cwd.is_empty());
    assert_eq!(birth.cwd, snapshot.cwd);
    assert!(!snapshot.cwd.contains(lab.work.to_str().unwrap()));
    assert_eq!(snapshot.runtime, "claude-code");
    assert_eq!(snapshot.turn, Some(1));
    assert!(
        snapshot
            .title
            .as_deref()
            .unwrap()
            .contains("\u{2039}secret:")
    );
    let source_head = target_git(&lab, &lab.work, &["rev-parse", "HEAD"]);

    let mut file = fs::OpenOptions::new().append(true).open(source).unwrap();
    for value in [
        // The registered value crosses the place where the subject is cut.
        serde_json::json!({"type":"user", "sessionId":lab.sources[0].0, "cwd":lab.work, "uuid":"metadata-user-next", "message":{"role":"user", "content":format!("Continue the fixture and keep the origin value {secret} out of every subject")}}),
        serde_json::json!({"type":"assistant", "sessionId":lab.sources[0].0, "cwd":lab.work, "uuid":"metadata-assistant-next", "message":{"role":"assistant", "content":"Fixture complete"}}),
    ] {
        writeln!(file, "{value}").unwrap();
    }
    let live_bytes = fs::read(source).unwrap();
    let milestone_secret = "AKIA4X7QZ2M5RT6VW3JH";
    let milestone = format!("{secret} {milestone_secret}");
    select_account("committer-c");
    add_rule("origin", secret);
    add_rule("workspace", workspace_fragment.to_str().unwrap());
    let committed = lab
        .command()
        .args(["commit", "me/qa@metadata", "--milestone", &milestone])
        .output()
        .unwrap();
    assert!(committed.status.success(), "{committed:?}");
    assert_eq!(fs::read(source).unwrap(), live_bytes);
    let metadata = target_git(&lab, &repo, &["show", "metadata:session/meta.json"]);
    assert!(
        !metadata.contains(secret),
        "Live observations and milestones must be protected"
    );
    let snapshot: agit::domain::meta::Meta = serde_json::from_str(&metadata).unwrap();
    agit::domain::meta::validate(&snapshot).unwrap();
    assert_eq!(snapshot.session_privacy.as_ref(), Some(&ownership));
    assert_eq!(
        snapshot.committer_account.as_ref().unwrap().account_id,
        "committer-c"
    );
    assert!(!metadata.contains(milestone_secret));
    assert_eq!(snapshot.turn, Some(2));
    let protected_milestone = snapshot.milestone.clone().unwrap();
    assert!(protected_milestone.contains("\u{2039}secret:"));
    let message = target_git(
        &lab,
        &repo,
        &[
            "log",
            "-1",
            "--format=%B",
            "--grep=^milestone: ",
            "metadata",
        ],
    );
    let (subject, milestone_line) = (
        message.lines().next().unwrap(),
        message
            .lines()
            .find_map(|line| line.strip_prefix("milestone: "))
            .unwrap(),
    );
    // The subject stops before the placeholder its cut would split.
    assert_eq!(
        subject, "Continue the fixture and keep the origin value…",
        "{message}"
    );
    // The pass over the whole message leaves the protected milestone as the meta holds it.
    assert_eq!(milestone_line, protected_milestone, "{message}");
    for fragment in [&secret[..10], &milestone_secret[..10]] {
        assert!(!message.contains(fragment), "{message}");
    }
    assert_eq!(
        snapshot.cwd_state.as_ref().unwrap().head.as_deref(),
        Some(source_head.trim())
    );
    assert!(
        snapshot
            .cwd_state
            .unwrap()
            .branch
            .unwrap()
            .contains("\u{2039}secret:")
    );
    let repeated = lab
        .command()
        .args([
            "import",
            &lab.sources[0].0,
            "--from",
            "claude-code",
            "--into",
            "me/qa@metadata",
            "--independent",
        ])
        .output()
        .unwrap();
    assert!(repeated.status.success(), "{repeated:?}");
    let repeated: agit::domain::meta::Meta = serde_json::from_str(&target_git(
        &lab,
        &repo,
        &["show", "metadata:session/meta.json"],
    ))
    .unwrap();
    assert_eq!(repeated.session_privacy.as_ref(), Some(&ownership));
    let fresh_work = lab.home.join("fresh-work");
    fs::create_dir_all(&fresh_work).unwrap();
    let fresh = lab
        .command()
        .args([
            "new",
            "me/qa",
            "-b",
            "fresh-owner",
            "--as",
            "claude-code",
            "--no-launch",
            "--directory",
            fresh_work.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(fresh.status.success(), "{fresh:?}");
    let fresh: agit::domain::meta::Meta = serde_json::from_str(&target_git(
        &lab,
        &repo,
        &["show", "fresh-owner:session/meta.json"],
    ))
    .unwrap();
    assert_ne!(fresh.session, repeated.session);
    assert_eq!(
        fresh.session_privacy.unwrap().creator.as_deref(),
        Some("committer-c")
    );
    let resumed = lab
        .command()
        .args(["resume", "me/qa@metadata", "--no-launch", "--json"])
        .output()
        .unwrap();
    assert!(resumed.status.success(), "{resumed:?}");
    let other = lab.home.join("other-checkout");
    target_git(
        &lab,
        &lab.work,
        &["clone", lab.work.to_str().unwrap(), other.to_str().unwrap()],
    );
    target_git(
        &lab,
        &other,
        &[
            "remote",
            "set-url",
            "origin",
            &format!("https://{secret}.example.test/repo.git"),
        ],
    );
    let candidates = lab
        .command()
        .current_dir(&other)
        .args(["resume", "--no-launch", "--json"])
        .output()
        .unwrap();
    assert_eq!(candidates.status.code(), Some(8), "{candidates:?}");
    assert!(
        String::from_utf8_lossy(&candidates.stdout).contains("same-repo  me/qa @ metadata"),
        "{candidates:?}"
    );
}

/// Imported turns reach the session branch only as content the privacy worker protected with
/// the whole policy. While the worker cannot process anything, import commits nothing and says
/// the privacy check is pending; once it can, the same import lands. While the device cannot load
/// its whole policy (here an unreadable legacy vault), import commits nothing either, because a
/// value the user blocked may be left in place. A record larger than one request still lands,
/// with its media payload kept byte for byte and the credential beside it replaced. One whose
/// short strings sit in a large structured tool result lands with that result left out, says so,
/// and still has its credential replaced, and the conversation's next turn settles after it. One
/// that holds only short strings the person typed cannot be divided: it is refused by its size,
/// with the step that ends the wait, and stays off the branch. An implementation that committed what the worker returned unchanged, settled under
/// a partial policy, or could not divide a large record would put the transcript on the branch
/// without the protection the user configured, or never put it there; one that only said
/// "pending" would leave such a conversation waiting with no way out; one that compared the place
/// left out with the live record would refuse every later save as a changed transcript.
#[test]
fn imported_turns_reach_a_branch_only_once_protected_with_the_whole_policy() {
    let lab = Lab::new(5);
    let repo = lab.store.join("repos/me/qa");
    let import = |source: usize, branch: &str| {
        lab.command()
            .args([
                "import",
                &lab.sources[source].0,
                "--from",
                "claude-code",
                "--into",
                &format!("me/qa@{branch}"),
                "--independent",
            ])
            .output()
            .unwrap()
    };
    let has_branch = |branch: &str| {
        Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .output()
            .unwrap()
            .status
            .success()
    };

    // A plain file where the privacy directory belongs keeps the worker from processing anything.
    let privacy = lab.store.join("privacy");
    let aside = lab.store.join("privacy.aside");
    let existed = privacy.exists();
    if existed {
        fs::rename(&privacy, &aside).unwrap();
    }
    fs::write(&privacy, "not a directory").unwrap();
    let blocked = import(0, "pending");
    fs::remove_file(&privacy).unwrap();
    if existed {
        fs::rename(&aside, &privacy).unwrap();
    }
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("privacy check pending"),
        "{blocked:?}"
    );
    assert!(!has_branch("pending"), "{blocked:?}");
    let landed = import(0, "pending");
    assert!(landed.status.success(), "{landed:?}");
    assert!(!target_git(&lab, &repo, &["show", "pending:LOG"]).is_empty());

    let token = "ghp_Z9xY8wV7uT6sR5qP4oN3mL2kJ1iH0gF9eD8c";
    let data = format!(
        "QUdJVE1FRElBTUFSS0VS{}",
        "A".repeat(agit::domain::privacy::projector::MAX_UNIT_BYTES)
    );
    let (id, path) = &lab.sources[2];
    let mut transcript = fs::read_to_string(path).unwrap();
    let first: serde_json::Value =
        serde_json::from_str(transcript.lines().next().unwrap()).unwrap();
    transcript.push_str(&format!(
        "{}\n",
        serde_json::json!({"type":"user", "sessionId":id, "cwd":first["cwd"],
        "uuid":format!("{id}-image"), "message":{"role":"user", "content":[
            {"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":data}},
            {"type":"text", "text":format!("deploy with {token}")}
        ]}})
    ));
    transcript.push_str(&format!(
        "{}\n",
        serde_json::json!({"type":"assistant", "sessionId":id, "cwd":first["cwd"],
        "uuid":format!("{id}-image-answer"), "message":{"role":"assistant", "content":"SYNTHETIC-ANSWER"}})
    ));
    fs::write(path, transcript).unwrap();
    let large = import(2, "large");
    assert!(large.status.success(), "{large:?}");
    // The files on the branch that hold `pattern`.
    let holding = |pattern: &str| {
        let found = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["grep", "-l", "-F", "-e", pattern, "large"])
            .output()
            .unwrap();
        String::from_utf8(found.stdout).unwrap()
    };
    let carriers = holding("QUdJVE1FRElBTUFSS0VS");
    let carrier = carriers
        .lines()
        .next()
        .expect("the record reached the branch");
    let stored = target_git(&lab, &repo, &["show", carrier]);
    assert!(stored.contains(&data), "the media payload changed");
    assert!(
        holding(token).is_empty(),
        "the credential beside the media was not replaced"
    );

    let short = format!("CROWDED-BLOCK {}", "x".repeat(800));
    let blocks: Vec<_> = (0..agit::domain::privacy::projector::MAX_UNIT_BYTES / short.len() + 64)
        .map(|_| serde_json::json!({"type":"text", "text":short}))
        .collect();
    let (id, path) = &lab.sources[3];
    let mut transcript = fs::read_to_string(path).unwrap();
    let first: serde_json::Value =
        serde_json::from_str(transcript.lines().next().unwrap()).unwrap();
    for (role, content) in [
        ("user", serde_json::json!(blocks)),
        ("assistant", serde_json::json!("SYNTHETIC-ANSWER")),
    ] {
        transcript.push_str(&format!(
            "{}\n",
            serde_json::json!({"type":role, "sessionId":id, "cwd":first["cwd"],
            "uuid":format!("{id}-crowded-{role}"), "message":{"role":role, "content":content}})
        ));
    }
    fs::write(path, transcript).unwrap();
    let crowded = import(3, "crowded");
    let said = String::from_utf8_lossy(&crowded.stderr);
    assert!(
        said.contains("privacy check refused a record of")
            && said.contains("agit project drop")
            && !said.contains("tries again"),
        "{crowded:?}"
    );
    let on_branch = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["grep", "-l", "-F", "-e", "CROWDED-BLOCK", "crowded"])
        .output()
        .unwrap();
    assert!(
        on_branch.stdout.is_empty(),
        "the refused record reached the branch"
    );
    // The hint's command works for a conversation imported by hand, which no project captures.
    let dropped = lab
        .command()
        .args(["project", "drop", "me/qa@crowded"])
        .output()
        .unwrap();
    assert!(
        dropped.status.success()
            && String::from_utf8_lossy(&dropped.stdout).contains("will not be uploaded"),
        "{dropped:?}"
    );

    // A line long enough to be protected on its own were it kept, and numbers written as `1e9`,
    // which serde encodes three times as long: the record is over the request bound as written
    // and far over it as sent.
    let patch = [
        "+PATCH-LINE short".to_owned(),
        format!("+PATCH-LINE {}", "y".repeat(4096)),
    ];
    let sizes = vec!["1e9"; agit::domain::privacy::projector::MAX_UNIT_BYTES / 4 + 64].join(",");
    let (id, path) = &lab.sources[4];
    let mut transcript = fs::read_to_string(path).unwrap();
    let first: serde_json::Value =
        serde_json::from_str(transcript.lines().next().unwrap()).unwrap();
    transcript.push_str(&format!(
        "{}\n{}\n{}\n{}\n",
        serde_json::json!({"type":"user", "sessionId":id, "cwd":first["cwd"],
        "uuid":format!("{id}-patch-ask"), "message":{"role":"user", "content":"SYNTHETIC-PATCH-ASK"}}),
        serde_json::json!({"type":"assistant", "sessionId":id, "cwd":first["cwd"],
        "uuid":format!("{id}-patch-call"), "message":{"role":"assistant", "content":[
            {"type":"tool_use", "id":"toolu_patch", "name":"Write", "input":{"file_path":"big.txt"}}
        ]}}),
        serde_json::json!({"type":"user", "sessionId":id, "cwd":first["cwd"],
        "uuid":format!("{id}-patched"), "message":{"role":"user", "content":[
            {"type":"tool_result", "tool_use_id":"toolu_patch", "content":format!("patched with {token}")}
        ]}, "toolUseResult":{"type":"update", "filePath":"big.txt",
            "structuredPatch":[{"oldStart":1, "lines":patch, "sizes":"SIZES"}]}})
        .to_string()
        .replace("\"SIZES\"", &format!("[{sizes}]")),
        serde_json::json!({"type":"assistant", "sessionId":id, "cwd":first["cwd"],
        "uuid":format!("{id}-patched-answer"), "message":{"role":"assistant", "content":"SYNTHETIC-PATCHED"}})
    ));
    fs::write(path, transcript).unwrap();
    let patched = import(4, "patched");
    let said = String::from_utf8_lossy(&patched.stderr);
    assert!(patched.status.success(), "{patched:?}");
    assert!(
        said.contains("largest parts left out of what agit saves and uploads")
            && !said.contains("tries again"),
        "{patched:?}"
    );
    let on_patched = |pattern: &str| {
        let found = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["grep", "-l", "-F", "-e", pattern, "patched"])
            .output()
            .unwrap();
        String::from_utf8(found.stdout).unwrap()
    };
    assert!(
        on_patched("+PATCH-LINE").is_empty(),
        "the left-out patch reached the branch"
    );
    assert!(!on_patched("content omitted: too large").is_empty());
    assert!(
        !on_patched("SYNTHETIC-PATCHED").is_empty(),
        "the turn after it did not settle"
    );
    assert!(
        on_patched(token).is_empty(),
        "the credential in the rest was not replaced"
    );
    let mut transcript = fs::read_to_string(path).unwrap();
    transcript.push_str(&format!(
        "{}\n{}\n",
        serde_json::json!({"type":"user", "sessionId":id, "cwd":first["cwd"],
        "uuid":format!("{id}-after-ask"), "message":{"role":"user", "content":"SYNTHETIC-AFTER-ASK"}}),
        serde_json::json!({"type":"assistant", "sessionId":id, "cwd":first["cwd"],
        "uuid":format!("{id}-after-answer"), "message":{"role":"assistant", "content":"SYNTHETIC-AFTER-ANSWER"}})
    ));
    fs::write(path, transcript).unwrap();
    let next = lab
        .command()
        .args(["commit", "me/qa@patched"])
        .output()
        .unwrap();
    assert!(next.status.success(), "{next:?}");
    assert!(
        !on_patched("SYNTHETIC-AFTER-ANSWER").is_empty(),
        "the turn after a left-out part did not settle"
    );

    let vault = lab.store.join("secret-filter/vault.json");
    fs::create_dir_all(vault.parent().unwrap()).unwrap();
    fs::write(&vault, "not a vault").unwrap();
    let partial = import(1, "partial");
    assert!(
        String::from_utf8_lossy(&partial.stderr).contains("privacy check pending"),
        "{partial:?}"
    );
    assert!(!has_branch("partial"), "{partial:?}");
}

/// A repository created by an import looks for the memory and skills assets in the session's own
/// folder, wherever the command runs, and so does one created from a privacy copy; its main line
/// takes none of them by the yes flag. Discovery finds a session outside the current folder
/// without its cwd, so an import that fell back to the command's folder, or a privacy copy that
/// recorded it as its own, would name that folder's personal memory instead, and one that took
/// what it found would put it on the main line, which the first push publishes.
#[test]
fn an_import_looks_for_main_line_memory_in_the_session_folder_and_takes_none_by_yes() {
    let lab = Lab::new(1);
    let (id, _) = &lab.sources[0];
    fs::write(lab.work.join("AGENTS.md"), "SYNTHETIC-PROJECT-RULES\n").unwrap();
    let elsewhere = lab.home.join("elsewhere");
    fs::create_dir_all(elsewhere.join(".claude/skills/private")).unwrap();
    fs::write(elsewhere.join("CLAUDE.md"), "SYNTHETIC-PERSONAL-MEMORY\n").unwrap();
    fs::write(
        elsewhere.join(".claude/skills/private/SKILL.md"),
        "SYNTHETIC-PERSONAL-SKILL\n",
    )
    .unwrap();
    for (repo, privacy) in [("fresh", None), ("copied", Some("--privacy"))] {
        let import = lab
            .command()
            .current_dir(&elsewhere)
            .args(["import", "--from", "claude-code", "--into"])
            .arg(format!("me/{repo}@line"))
            .args(privacy)
            .args(["--independent", "-y", "--", id])
            .output()
            .unwrap();
        assert!(import.status.success(), "{repo}: {import:?}");
        let said = String::from_utf8_lossy(&import.stdout);
        assert!(said.contains("found AGENTS.md (from "), "{repo}: {said}");
        for name in ["CLAUDE.md", "SKILL.md"] {
            assert!(!said.contains(name), "{repo}: {said}");
        }
        let main = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(lab.store.join("repos/me").join(repo))
                .args(args)
                .output()
                .unwrap()
        };
        // The main line's own AGENTS.md is its scaffold, never the session folder's.
        let rules = main(&["show", "main:AGENTS.md"]);
        assert!(rules.status.success(), "{repo}: no main line: {rules:?}");
        assert!(
            !String::from_utf8_lossy(&rules.stdout).contains("SYNTHETIC-PROJECT-RULES"),
            "{repo}: AGENTS.md was adopted"
        );
        for asset in ["CLAUDE.md", "skills/private/SKILL.md"] {
            assert!(
                !main(&["show", &format!("main:{asset}")]).status.success(),
                "{repo}: {asset} was adopted"
            );
        }
    }
}

/// A lineage choice an import cannot ask for prints commands that work as printed. When the
/// session is claimed on another branch, the report says the claim moves and the printed
/// independent import carries `-y`, so running it verbatim with no terminal imports and moves the
/// claim. The typed action in `--json` names the move and carries no confirmation the caller did
/// not give. A session claimed nowhere prints no `-y`. A suggestion that dropped the confirmation
/// the move needs is refused when run as printed; one that pre-filled it in the typed action
/// would confirm a move nobody read.
#[cfg(unix)]
#[test]
fn a_printed_import_suggestion_runs_as_printed_and_names_a_claim_move() {
    let lab = Lab::new(2);
    let import = |args: &[&str]| lab.command().args(args).output().unwrap();
    let claimed = lab.sources[0].0.clone();
    let first = import(&[
        "import",
        &claimed,
        "--from",
        "claude-code",
        "--into",
        "me/qa@one",
        "--independent",
    ]);
    assert!(first.status.success(), "{first:?}");
    let printed = |output: &std::process::Output| -> String {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        stderr
            .lines()
            .skip_while(|line| *line != "Explicit independent import:")
            .nth(1)
            .unwrap_or_else(|| panic!("no printed independent import:\n{stderr}"))
            .trim()
            .to_owned()
    };

    let asked = import(&[
        "import",
        &claimed,
        "--from",
        "claude-code",
        "--into",
        "me/qa@two",
    ]);
    assert_eq!(asked.status.code(), Some(8), "{asked:?}");
    let stderr = String::from_utf8_lossy(&asked.stderr).into_owned();
    assert!(
        stderr.contains("also moves session") && stderr.contains("from me/qa@one to me/qa@two"),
        "{stderr}"
    );
    let command = printed(&asked);
    assert!(command.contains("'-y'"), "{command}");
    let bin = lab.home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_agit"), bin.join("agit")).unwrap();
    let environment = lab.command();
    let mut shell = Command::new("sh");
    shell.env_clear_local();
    for (name, value) in environment.get_envs() {
        if let Some(value) = value {
            shell.env(name, value);
        }
    }
    let ran = shell
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .arg("-c")
        .arg(&command)
        .current_dir(&lab.work)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(ran.status.success(), "{command}\n{ran:?}");
    let repo = lab.store.join("repos/me/qa");
    target_git(&lab, &repo, &["rev-parse", "--verify", "refs/heads/two"]);
    let store = agit::domain::store::Store::at(lab.store.join("store"));
    let link = agit::domain::link::get(&store, "claude-code", &claimed).unwrap();
    assert_eq!(link.branch.as_deref(), Some("two"));

    let typed = import(&[
        "--json",
        "import",
        &claimed,
        "--from",
        "claude-code",
        "--into",
        "me/qa@three",
    ]);
    let document: serde_json::Value = serde_json::from_slice(&typed.stdout).unwrap();
    let report = &document["result"]["value"];
    assert_eq!(
        report["claim_move"],
        serde_json::json!({"from": "me/qa@two", "to": "me/qa@three"}),
        "{document}"
    );
    let argv = report["independent"]["argv"].as_array().unwrap();
    assert!(!argv.iter().any(|arg| arg == "-y"), "{document}");

    let fresh = import(&[
        "import",
        &lab.sources[1].0,
        "--from",
        "claude-code",
        "--into",
        "me/qa@four",
    ]);
    assert_eq!(fresh.status.code(), Some(8), "{fresh:?}");
    let stderr = String::from_utf8_lossy(&fresh.stderr).into_owned();
    assert!(!stderr.contains("also moves session"), "{stderr}");
    assert!(!printed(&fresh).contains("'-y'"), "{stderr}");
}

/// A single oversized native record leaves the saved Claude Code tip intact.
#[cfg(unix)]
#[test]
fn an_oversized_claude_code_record_does_not_move_the_saved_tip() {
    let lab = Lab::new(1);
    let (id, path) = &lab.sources[0];
    let imported = lab
        .command()
        .args([
            "import",
            id,
            "--from",
            "claude-code",
            "--into",
            "me/qa@long",
            "--independent",
        ])
        .output()
        .unwrap();
    assert!(imported.status.success(), "{imported:?}");
    let repo = lab.store.join("repos/me/qa");
    let tip = || target_git(&lab, &repo, &["rev-parse", "refs/heads/long"]);
    let before = tip();
    // Sparse: past the limit in size without the bytes on disk.
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(agit::domain::storage::MAX_MATERIALIZED_BYTES as u64 + 1)
        .unwrap();
    let refused = lab
        .command()
        .args(["commit", "me/qa@long"])
        .output()
        .unwrap();
    assert!(!refused.status.success(), "{refused:?}");
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        said.contains("Claude Code rollout record exceeds the event size budget"),
        "{refused:?}"
    );
    assert_eq!(tip(), before);
}

/// A bounded import resumes at the saved prefix and keeps a milestone for the unfinished turn.
#[test]
fn claude_code_streamed_import_reuses_the_saved_execution_boundary() {
    use agit::domain::{link, meta, repo::Repo, storage, store::Store};
    let lab = Lab::new(1);
    let (id, path) = &lab.sources[0];
    let execution = |prompt: &str, answer: &str| {
        [
            serde_json::json!({"type":"user","sessionId":id,"cwd":lab.work,"message":{"role":"user","content":prompt}}),
            serde_json::json!({"type":"assistant","sessionId":id,"message":{"role":"assistant","stop_reason":"end_turn","content":answer}}),
        ].map(|row| format!("{row}\n")).concat()
    };
    let first = execution("first request", "first closed reply");
    let second = format!(
        "{first}{}",
        execution("second request", "second closed reply")
    );
    let pending = serde_json::json!({"type":"user","sessionId":id,"message":{"role":"user","content":"unfinished request"}});
    fs::write(path, format!("{second}{pending}\n")).unwrap();
    let import = |extra: &[&str]| {
        lab.command()
            .args([
                "import",
                id,
                "--from=claude-code",
                "--into=me/qa@stream",
                "--max-executions=1",
                "--yes",
            ])
            .args(extra)
            .output()
            .unwrap()
    };
    let repo = Repo::at(lab.store.join("repos/me/qa"));
    let store = Store::at(lab.store.join("store"));
    let claim = || {
        link::get(&store, "claude-code", id)
            .unwrap()
            .native_checkpoint
            .unwrap()
    };
    let turn = || meta::read_at_ref(&repo, "refs/heads/stream").unwrap().turn;
    let started = import(&[
        "--independent",
        "--milestone",
        "Name the first request",
        "--milestone-turn",
        "1",
    ]);
    assert!(started.status.success(), "{started:?}");
    assert_eq!(turn(), Some(1));
    assert_eq!(claim().bytes, first.len() as u64);
    assert_eq!(
        meta::read_at_ref(&repo, "refs/heads/stream")
            .unwrap()
            .milestone
            .as_deref(),
        Some("Name the first request")
    );
    let continued = import(&["--milestone", "Name the pending request"]);
    assert!(continued.status.success(), "{continued:?}");
    assert_eq!(turn(), Some(2));
    assert_eq!(claim().bytes, second.len() as u64);
    let (log, _) = storage::materialize_pair_at(repo.root(), "refs/heads/stream").unwrap();
    assert!(log.contains("first closed reply") && log.contains("second closed reply"));
    assert!(!log.contains("unfinished request"));
    assert!(
        meta::read_at_ref(&repo, "refs/heads/stream")
            .unwrap()
            .milestone
            .is_none()
    );
    let reply = serde_json::json!({"type":"assistant","sessionId":id,"message":{"role":"assistant","stop_reason":"end_turn","content":"third closed reply"}});
    let third = format!("{second}{pending}\n{reply}\n");
    fs::write(path, &third).unwrap();
    let finished = import(&[]);
    assert!(finished.status.success(), "{finished:?}");
    assert_eq!(claim().bytes, third.len() as u64);
    assert_eq!(turn(), Some(3));
    assert_eq!(
        meta::read_at_ref(&repo, "refs/heads/stream")
            .unwrap()
            .milestone
            .as_deref(),
        Some("Name the pending request")
    );
}

#[test]
fn a_streamed_codex_checkpoint_survives_a_memory_commit() {
    use agit::commands::{plumbing, worktree};
    use agit::domain::{link, meta, repo::Repo, store::Store};

    let lab = Lab::new(0);
    let id = "aaaaaaaa-0000-4000-8000-000000000001";
    let path = lab
        .home
        .join(".codex/sessions")
        .join(format!("rollout-2026-09-09T00-00-00-{id}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let row = |value: serde_json::Value| format!("{value}\n");
    let execution = |label: &str| {
        [
            row(serde_json::json!({"type":"event_msg","payload":{"type":"task_started"}})),
            row(serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":label}]}})),
            row(serde_json::json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}})),
            row(serde_json::json!({"type":"event_msg","payload":{"type":"task_complete"}})),
        ]
        .concat()
    };
    let first = format!(
        "{}{}",
        row(serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":lab.work}})),
        execution("first request")
    );
    fs::write(&path, &first).unwrap();
    let import = |extra: &[&str]| {
        lab.command()
            .args([
                "import",
                id,
                "--from=codex",
                "--into=me/qa@stream",
                "--max-executions=1",
                "--yes",
            ])
            .args(extra)
            .output()
            .unwrap()
    };
    let initial = import(&["--independent"]);
    assert!(initial.status.success(), "{initial:?}");
    let repo = Repo::at(lab.store.join("repos/me/qa"));
    let store = Store::at(lab.store.join("store"));
    let tip = || target_git(&lab, repo.root(), &["rev-parse", "refs/heads/stream"]);
    let first_tip = tip();
    let checkpoint = || {
        link::get(&store, "codex", id)
            .unwrap()
            .native_checkpoint
            .unwrap()
    };
    assert_eq!(checkpoint().tip, first_tip);
    let mut file = meta::read_at_ref_result(&repo, &first_tip)
        .unwrap()
        .unwrap();
    file.kind = meta::Kind::File;
    file.milestone = None;
    let metadata = meta::to_text(&file).unwrap();
    let checkout = || {
        worktree::existing(&repo, "stream")
            .unwrap()
            .unwrap_or_else(|| repo.clone())
    };
    let tree = plumbing::tree_apply(
        &repo,
        &first_tip,
        &[
            (meta::FILE, Some(&metadata)),
            ("memory/note.md", Some("retained\n")),
        ],
    )
    .unwrap();
    let memory = plumbing::commit_tree(&repo, &tree, &[&first_tip], "Collect memory").unwrap();
    plumbing::update_branch_cas_and_refresh(&checkout(), "stream", &memory, &first_tip, false)
        .unwrap();
    let second = format!("{first}{}", execution("second request"));
    fs::write(&path, &second).unwrap();

    let resumed = import(&[]);
    assert!(resumed.status.success(), "{resumed:?}");
    let second_tip = tip();
    assert_eq!(
        target_git(&lab, repo.root(), &["rev-parse", "refs/heads/stream^"]),
        memory
    );
    assert_eq!(
        target_git(
            &lab,
            repo.root(),
            &["show", "refs/heads/stream:memory/note.md"]
        ),
        "retained"
    );
    assert_eq!(checkpoint().tip, second_tip);
    assert_eq!(checkpoint().bytes, second.len() as u64);
    assert_eq!(meta::read_at_ref(&repo, &second_tip).unwrap().turn, Some(2));

    let mut file = meta::read_at_ref_result(&repo, &second_tip)
        .unwrap()
        .unwrap();
    file.kind = meta::Kind::File;
    let metadata = meta::to_text(&file).unwrap();
    let changed_tree = plumbing::tree_apply(
        &repo,
        &second_tip,
        &[(meta::FILE, Some(&metadata)), (meta::VIEW_FILE, Some(""))],
    )
    .unwrap();
    let changed =
        plumbing::commit_tree(&repo, &changed_tree, &[&second_tip], "Remove VIEW").unwrap();
    let restored_tree =
        plumbing::tree_apply(&repo, &second_tip, &[(meta::FILE, Some(&metadata))]).unwrap();
    let restored =
        plumbing::commit_tree(&repo, &restored_tree, &[&changed], "Restore VIEW").unwrap();
    plumbing::update_branch_cas_and_refresh(&checkout(), "stream", &restored, &second_tip, false)
        .unwrap();
    fs::write(&path, format!("{second}{}", execution("third request"))).unwrap();
    let refused = import(&[]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("file commit changes saved session storage"),
        "{refused:?}"
    );
    assert_eq!(tip(), restored);
    assert_eq!(checkpoint().tip, second_tip);
}

/// What happens to a session between the commit that becomes the base and the next one.
#[cfg(debug_assertions)]
#[derive(Clone, Copy, Debug)]
enum SinceTheBase {
    Nothing,
    Compacted,
    OmissionChanged,
    SecretAndEntropyAdded,
    StrayEventFile,
    Reverted,
    RewrittenElsewhere,
    SettledPartEdited,
}

#[cfg(debug_assertions)]
impl SinceTheBase {
    /// Whether the next commit must refuse, because the transcript no longer continues what the
    /// branch holds.
    fn refuses(self) -> bool {
        matches!(
            self,
            Self::Reverted | Self::RewrittenElsewhere | Self::SettledPartEdited
        )
    }
}

/// Copies a directory tree, files and folders only, as a store holds them.
#[cfg(debug_assertions)]
fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    for entry in walkdir::WalkDir::new(from) {
        let entry = entry.unwrap();
        let target = to.join(entry.path().strip_prefix(from).unwrap());
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target).unwrap();
        } else if entry.file_type().is_file() {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Runs git in `repo` with the lab's environment and `index` as its index file, and returns its
/// output as it is.
#[cfg(debug_assertions)]
fn git_in(lab: &Lab, repo: &std::path::Path, index: &std::path::Path, args: &[&str]) -> Vec<u8> {
    let environment = lab.command();
    let mut command = Command::new("git");
    command.env_clear_local();
    for (key, value) in environment.get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        }
    }
    let output = command
        .env("GIT_INDEX_FILE", index)
        .args([
            "-c",
            "user.name=Elsewhere",
            "-c",
            "user.email=elsewhere@example.test",
            "-c",
            "commit.gpgsign=false",
        ])
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?} {output:?}");
    output.stdout
}

/// Moves `keep` in `repo` to a child commit made outside agit, whose tree takes `edits`: each path
/// with the bytes it now holds, or `None` to remove it.
#[cfg(debug_assertions)]
fn commit_elsewhere(lab: &Lab, repo: &std::path::Path, edits: &[(String, Option<Vec<u8>>)]) {
    let index = lab.home.join("elsewhere-index");
    let git = |args: &[&str]| {
        String::from_utf8(git_in(lab, repo, &index, args))
            .unwrap()
            .trim()
            .to_owned()
    };
    git(&["read-tree", "keep"]);
    for (number, (path, bytes)) in edits.iter().enumerate() {
        if let Some(bytes) = bytes {
            let body = lab.home.join(format!("elsewhere-{number}"));
            fs::write(&body, bytes).unwrap();
            let blob = git(&["hash-object", "-w", body.to_str().unwrap()]);
            git(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},{path}"),
            ]);
        } else {
            git(&["update-index", "--force-remove", path]);
        }
    }
    let tree = git(&["write-tree"]);
    let commit = git(&["commit-tree", &tree, "-p", "keep", "-m", "made elsewhere"]);
    if target_git(lab, repo, &["rev-parse", "--abbrev-ref", "HEAD"]) == "keep" {
        target_git(lab, repo, &["reset", "-q", "--hard", &commit]);
    } else {
        target_git(lab, repo, &["update-ref", "refs/heads/keep", &commit]);
    }
}

/// A commit that builds only what is new onto its base, keeping the base's event files and, with
/// a verified checkpoint, reading no settled event, does what a commit that reads, compares and
/// writes everything again does, for the same store and transcript.
///
/// It builds the same tree after a plain next turn, after one whose settled part was compacted,
/// after the tool and attachment settings or the computer's secrets and `privacy.entropy` changed
/// since the base, and when a commit made elsewhere put an event file on the branch that its LOG
/// does not list. It refuses the same way, leaving the branch where it was, after a revert, after a
/// commit made elsewhere changed a settled record, and when the transcript's settled part was
/// edited.
///
/// Keeping every event file of the base keeps that unlisted one, and so does keeping a file the
/// base holds without asking whether this snapshot lists it; leaving out a listed event the base
/// lacks loses the new turn's records. A view that starts at the transcript's beginning rather than
/// at a compaction in the settled part holds records the full path leaves out of it. Taking the
/// settled part without the checkpoint verifying, or with only its tip or only its hash checked,
/// settles onto history the transcript doesn't continue.
#[cfg(debug_assertions)]
#[test]
fn a_commit_building_only_what_is_new_does_what_a_full_rewrite_does() {
    use std::io::Write as _;

    const SECRET: &str = "SETTLED-CANARY-9vQ2xT7mK4pLw8";
    const ENTROPY: &str = "Qz7mXv9LpZ4tNc8WjF3bHy6sVd1aGe5uKr2dF";
    for case in [
        SinceTheBase::Nothing,
        SinceTheBase::Compacted,
        SinceTheBase::OmissionChanged,
        SinceTheBase::SecretAndEntropyAdded,
        SinceTheBase::StrayEventFile,
        SinceTheBase::Reverted,
        SinceTheBase::RewrittenElsewhere,
        SinceTheBase::SettledPartEdited,
    ] {
        let lab = Lab::new(1);
        let (id, path) = lab.sources[0].clone();
        let repo = lab.store.join("repos/me/qa");
        let record = |uuid: &str, role: &str, content: serde_json::Value| {
            format!(
                "{}\n",
                serde_json::json!({"type":role, "sessionId":id, "cwd":lab.work,
                    "uuid":format!("{id}-{uuid}"), "message":{"role":role, "content":content}})
            )
        };
        let settled = [
            record(
                "first-ask",
                "user",
                serde_json::json!(format!("SYNTHETIC-FIRST-ASK {SECRET} {ENTROPY}")),
            ),
            record(
                "first-answer",
                "assistant",
                serde_json::json!("SYNTHETIC-FIRST-ANSWER"),
            ),
            if matches!(case, SinceTheBase::Compacted) {
                // The conversation was compacted inside its settled part, so the view starts
                // there.
                [
                    serde_json::json!({"type":"system", "subtype":"compact_boundary",
                        "sessionId":id, "cwd":lab.work, "uuid":format!("{id}-boundary"),
                        "compactMetadata":{"trigger":"auto"}}),
                    serde_json::json!({"type":"user", "isCompactSummary":true, "sessionId":id,
                        "cwd":lab.work, "uuid":format!("{id}-summary"),
                        "message":{"role":"user", "content":"SYNTHETIC-COMPACT-SUMMARY"}}),
                ]
                .map(|record| format!("{record}\n"))
                .concat()
            } else {
                String::new()
            },
            record(
                "second-ask",
                "user",
                serde_json::json!("SYNTHETIC-SECOND-ASK"),
            ),
            record(
                "second-call",
                "assistant",
                serde_json::json!([{"type":"tool_use", "id":"toolu_keep", "name":"Bash",
                    "input":{"command":"SYNTHETIC-SHELL-COMMAND"}}]),
            ),
            record(
                "second-result",
                "user",
                serde_json::json!([{"type":"tool_result", "tool_use_id":"toolu_keep",
                    "content":"SYNTHETIC-SHELL-RESULT"}]),
            ),
            record(
                "second-answer",
                "assistant",
                serde_json::json!("SYNTHETIC-SECOND-ANSWER"),
            ),
        ]
        .concat();
        fs::write(&path, &settled).unwrap();
        let imported = lab
            .command()
            .args([
                "import",
                &id,
                "--from",
                "claude-code",
                "--into",
                "me/qa@keep",
                "--independent",
            ])
            .output()
            .unwrap();
        assert!(imported.status.success(), "{case:?} {imported:?}");

        let run = |args: &[&str]| {
            let output = lab.command().args(args).output().unwrap();
            assert!(output.status.success(), "{case:?} {args:?} {output:?}");
        };
        let blob = |spec: &str| {
            git_in(
                &lab,
                &repo,
                &lab.home.join("read-index"),
                &["cat-file", "blob", spec],
            )
        };
        let holding =
            |pattern: &str| target_git(&lab, &repo, &["grep", "-l", "-F", "-e", pattern, "keep"]);
        let mut stray = None;
        let mut transcript = settled.clone();
        match case {
            SinceTheBase::Nothing | SinceTheBase::Compacted => {}
            SinceTheBase::OmissionChanged => {
                run(&[
                    "privacy", "policy", "tool", "--omit", "true", "--repo", "me/qa",
                ]);
                run(&["privacy", "policy", "attachment", "omit", "--repo", "me/qa"]);
            }
            SinceTheBase::SecretAndEntropyAdded => {
                let mut child = lab
                    .command()
                    .args(["secrets", "add", "canary", "--stdin"])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(SECRET.as_bytes())
                    .unwrap();
                let added = child.wait_with_output().unwrap();
                assert!(added.status.success(), "{added:?}");
                run(&[
                    "config",
                    agit::infra::config::PRIVACY_ENTROPY_KEY,
                    "replace",
                ]);
            }
            SinceTheBase::StrayEventFile => {
                let content = "{\"stray\":\"SYNTHETIC-STRAY-EVENT\"}";
                let file = agit::domain::meta::event_path(
                    &agit::domain::storage::canonical_event_id(content),
                )
                .unwrap();
                commit_elsewhere(&lab, &repo, &[(file.clone(), Some(content.into()))]);
                stray = Some(file);
            }
            SinceTheBase::Reverted => run(&["revert", "me/qa@keep#1"]),
            SinceTheBase::RewrittenElsewhere => {
                // The settled answer changes, and the LOG and VIEW name the changed record.
                let found = holding("SYNTHETIC-FIRST-ANSWER");
                let file = found
                    .lines()
                    .filter_map(|line| line.strip_prefix("keep:"))
                    .find(|file| file.starts_with("events/"))
                    .unwrap();
                let old = file.rsplit('/').next().unwrap();
                let changed = String::from_utf8(blob(&format!("keep:{file}")))
                    .unwrap()
                    .replace("SYNTHETIC-FIRST-ANSWER", "SYNTHETIC-OTHER-ANSWER");
                let new = agit::domain::storage::canonical_event_id(&changed);
                let sequence = |name: &str| {
                    String::from_utf8(blob(&format!("keep:{name}")))
                        .unwrap()
                        .replace(old, &new)
                        .into_bytes()
                };
                commit_elsewhere(
                    &lab,
                    &repo,
                    &[
                        (file.to_owned(), None),
                        (
                            agit::domain::meta::event_path(&new).unwrap(),
                            Some(changed.into_bytes()),
                        ),
                        ("LOG".into(), Some(sequence("LOG"))),
                        ("VIEW".into(), Some(sequence("VIEW"))),
                    ],
                );
            }
            SinceTheBase::SettledPartEdited => {
                transcript = settled.replace("SYNTHETIC-SECOND-ANSWER", "SYNTHETIC-SECOND-ANSWEX");
            }
        }

        let next = [
            record(
                "third-ask",
                "user",
                serde_json::json!(format!("SYNTHETIC-THIRD-ASK {SECRET} {ENTROPY}")),
            ),
            record(
                "third-answer",
                "assistant",
                serde_json::json!("SYNTHETIC-THIRD-ANSWER"),
            ),
        ]
        .concat();
        fs::write(&path, format!("{transcript}{next}")).unwrap();
        let base = target_git(&lab, &repo, &["rev-parse", "keep"]);
        let tree_of = |repo: &std::path::Path| target_git(&lab, repo, &["ls-tree", "-r", "keep"]);
        if let Some(stray) = &stray {
            assert!(tree_of(&repo).contains(stray.as_str()), "{case:?}");
        }

        // Both commits run from the same store at the same path: the rewrite in the store as it
        // stands, the other in the copy taken before, moved back into place.
        let before = lab.store.with_extension("before");
        copy_tree(&lab.store, &before);
        let commit = |rewrite: bool| {
            let mut command = lab.command();
            if rewrite {
                command.env("AGIT_TEST_REWRITE_SNAPSHOT", "1");
            }
            let output = command.args(["commit", "me/qa@keep"]).output().unwrap();
            if case.refuses() {
                assert!(
                    !output.status.success(),
                    "{case:?} rewrite={rewrite} {output:?}"
                );
                assert_eq!(
                    target_git(&lab, &repo, &["rev-parse", "keep"]),
                    base,
                    "{case:?}"
                );
            } else {
                assert!(
                    output.status.success(),
                    "{case:?} rewrite={rewrite} {output:?}"
                );
                assert_eq!(
                    target_git(&lab, &repo, &["rev-parse", "keep^"]),
                    base,
                    "{case:?}"
                );
            }
            output
        };
        let rewrite = commit(true);
        let rewritten = tree_of(&repo);
        fs::rename(&lab.store, lab.store.with_extension("rewritten")).unwrap();
        fs::rename(&before, &lab.store).unwrap();
        // A value this commit replaces for the first time gets a random token, which the privacy
        // dictionary then holds; the second run starts from the dictionary the rewrite left, so
        // the same value gets the same token in both.
        fs::remove_dir_all(lab.store.join("privacy")).unwrap();
        copy_tree(
            &lab.store.with_extension("rewritten").join("privacy"),
            &lab.store.join("privacy"),
        );
        let built = commit(false);
        if case.refuses() {
            assert_eq!(
                (built.status.code(), &built.stderr),
                (rewrite.status.code(), &rewrite.stderr),
                "{case:?}: {built:?} {rewrite:?}"
            );
            continue;
        }
        let kept = tree_of(&repo);

        let lines = |text: &str| {
            text.lines()
                .map(str::to_owned)
                .collect::<std::collections::BTreeSet<_>>()
        };
        let (kept_lines, rewritten_lines) = (lines(&kept), lines(&rewritten));
        // An event file that differs is shown from the repository that holds it.
        let differing = |ours: &std::collections::BTreeSet<String>,
                         theirs: &std::collections::BTreeSet<String>,
                         repo: &std::path::Path| {
            ours.difference(theirs)
                .map(|line| {
                    let path = line.split('\t').nth(1).unwrap();
                    if path.starts_with("events/") {
                        let body = target_git(&lab, repo, &["show", &format!("keep:{path}")]);
                        format!("{line}\n{body}")
                    } else {
                        line.clone()
                    }
                })
                .collect::<Vec<_>>()
        };
        assert!(
            kept_lines == rewritten_lines,
            "{case:?}: only when built incrementally {:#?}, only when rewritten {:#?}",
            differing(&kept_lines, &rewritten_lines, &repo),
            differing(
                &rewritten_lines,
                &kept_lines,
                &lab.store.with_extension("rewritten").join("repos/me/qa")
            ),
        );
        if let Some(stray) = &stray {
            assert!(!kept.contains(stray.as_str()), "{case:?}");
        }
        holding("SYNTHETIC-THIRD-ANSWER");
        if matches!(case, SinceTheBase::Compacted) {
            let count = |name: &str| {
                target_git(&lab, &repo, &["show", &format!("keep:{name}")])
                    .lines()
                    .count()
            };
            assert!(
                count("VIEW") < count("LOG"),
                "the view does not start at the compaction"
            );
        }
        if matches!(case, SinceTheBase::SecretAndEntropyAdded) {
            for file in holding("SYNTHETIC-THIRD-ASK").lines() {
                let stored = target_git(&lab, &repo, &["show", file]);
                assert!(
                    !stored.contains(SECRET) && !stored.contains(ENTROPY),
                    "the new turn kept a value the settings now replace: {stored}"
                );
            }
        }
    }
}
