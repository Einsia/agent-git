//! Codex runs a user hook only after the person has approved that exact command, and an
//! unapproved AgentGit hook saves nothing without any sign of it. Setup must therefore leave an
//! approved hook's command alone, and setup and doctor must repeat what Codex says about the hooks
//! it will not run.
#![cfg(unix)]

#[path = "support/lab_env.rs"]
mod lab_env;

use lab_env::LabEnv;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

/// A Codex whose app server answers `hooks/list` with the result in `hooks-list.json` beside it,
/// in the shape Codex's app-server protocol defines. Its hooks feature is on only where the folder
/// it runs in turns it on in its own `.codex/config.toml`, as a trusted project's configuration does.
const FAKE_CODEX: &str = r#"#!/bin/sh
case "$1" in
features)
  if grep -qx 'hooks = true' .codex/config.toml 2>/dev/null; then echo "hooks stable true"
  else echo "hooks stable false"; fi ;;
app-server)
  while IFS= read -r line; do
    case "$line" in
    *'"id":1,'*) echo '{"id":1,"result":{"codexHome":"/unused"}}' ;;
    *'"id":2,'*) printf '{"id":2,"result":'; tr -d '\n' < "$(dirname "$0")/hooks-list.json"; echo '}' ;;
    esac
  done ;;
esac
"#;

fn executable(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn hook(event: &str, command: &str, enabled: bool, trust: &str) -> serde_json::Value {
    serde_json::json!({
        "key": format!("/h/.codex/hooks.json:{event}:0:0"),
        "eventName": event,
        "handlerType": "command",
        "command": command,
        "source": "user",
        "enabled": enabled,
        "isManaged": false,
        "currentHash": "sha256:0",
        "trustStatus": trust,
    })
}

fn agit(home: &Path, path: &str, args: &[&str]) -> Output {
    run(Path::new(env!("CARGO_BIN_EXE_agit")), home, path, args)
}

fn run(binary: &Path, home: &Path, path: &str, args: &[&str]) -> Output {
    Command::new(binary)
        .args(args)
        .env_clear_local()
        .env("PATH", path)
        .env("HOME", home)
        .env("CODEX_HOME", home.join(".codex"))
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("AGIT_HOME", home.join(".agit"))
        .env("AGIT_HUB_URL", "http://127.0.0.1:1")
        .env("AGIT_TELEMETRY_DISABLED", "1")
        .env("AGIT_SECRETS_KEYSTORE", "file")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("CI", "1")
        .env("NO_COLOR", "1")
        .current_dir(home)
        .output()
        .unwrap()
}

/// A cached installer must fail before replacing approved commands or adding an MCP entry.
/// A link outside the cache still breaks when its target disappears.
#[test]
fn cache_only_setup_leaves_hooks_and_mcp_untouched_and_reports_the_files() {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let home = root.path();
    let cached = home.join("_npx/run/agit");
    std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_agit"), &cached).unwrap();
    let tools = home.join("bin");
    executable(&tools.join("codex"), FAKE_CODEX);
    std::os::unix::fs::symlink(&cached, tools.join("agit")).unwrap();
    let file = home.join(".codex/hooks.json");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let original = r#"{"hooks":{"Stop":[{"hooks":[{"command":"/old/agit hooks settle --runtime codex","type":"command"}]}]}}"#;
    std::fs::write(&file, original).unwrap();
    let out = run(
        &cached,
        home,
        &format!("{}:/usr/bin:/bin", tools.display()),
        &["setup", "--runtime", "codex", "--hooks", "--mcp", "--json"],
    );
    assert!(!out.status.success(), "{out:?}");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    assert!(!home.join(".codex/config.toml").exists());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["ok"], false);
    let files = json["result"]["value"]["files"].as_array().unwrap();
    for name in ["hooks.json", "config.toml"] {
        assert!(
            files.iter().any(|entry| {
                entry["path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with(name))
                    && entry["configured"] == false
                    && entry["reason"]
                        .as_str()
                        .is_some_and(|s| s.contains("cache"))
            }),
            "{json}"
        );
    }
    assert!(json.to_string().contains("npx -y create-agit@latest"));
}

#[test]
fn cached_setup_installs_both_codex_commands_from_the_durable_path_entry() {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let home = root.path();
    let cached = home.join(".cache/pnpm/dlx/run/agit");
    std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_agit"), &cached).unwrap();
    let tools = home.join("bin");
    let installed = tools.join("agit");
    executable(&installed, "#!/bin/sh\nprintf '%s' \"$*\"\n");
    executable(&tools.join("codex"), FAKE_CODEX);
    let out = run(
        &cached,
        home,
        &format!(
            "{}:{}:/usr/bin:/bin",
            cached.parent().unwrap().display(),
            tools.display()
        ),
        &["setup", "--runtime", "codex", "--hooks"],
    );
    assert!(out.status.success(), "{out:?}");
    std::fs::remove_file(&cached).unwrap();
    let doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.join(".codex/hooks.json")).unwrap()).unwrap();
    for (event, action) in [("SessionStart", "ingest"), ("Stop", "settle")] {
        let command = doc["hooks"][event][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        let hook = Command::new("/bin/sh")
            .env_clear_local()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .args(["-c", command])
            .output()
            .unwrap();
        assert!(hook.status.success(), "{command}: {hook:?}");
        assert_eq!(
            hook.stdout,
            format!("hooks {action} --runtime codex").as_bytes()
        );
    }
}

/// Hooks naming the `agit` a shell runs by name stay byte for byte when setup runs from another
/// copy of agit, so Codex keeps its approval of them; an implementation that points them at the
/// copy running setup changes the command Codex approved, and one that takes npx's cached copy
/// ahead of it on PATH for the person's `agit` does the same during an `npx` install. Codex's verdict on the AgentGit hooks
/// (one changed since approval, one disabled) reaches the person through setup and doctor, while
/// another tool's hook that Codex also lists is not reported as AgentGit's. The hooks feature is
/// on only in the folder setup runs in, by that folder's own configuration; asked from anywhere
/// else, Codex would call it off and setup would report nothing of the hooks.
#[test]
fn approved_codex_hooks_survive_setup_and_unapproved_ones_are_reported() {
    // Outside the system temporary directory: an `agit` there is one a cleanup removes, and setup
    // never treats it as the person's own.
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let home = root.path();
    let local_bin = home.join(".local/bin");
    let person_agit = local_bin.join("agit");
    executable(&person_agit, "#!/bin/sh\nexit 0\n");
    let tools = home.join("tools");
    executable(&tools.join("codex"), FAKE_CODEX);
    // An installer run by `npx` puts the copy in npx's cache first on PATH.
    let npx_bin = home.join(".npm/_npx/0/node_modules/.bin");
    executable(&npx_bin.join("agit"), "#!/bin/sh\nexit 0\n");
    let path = format!(
        "{}:{}:{}:/usr/bin:/bin",
        npx_bin.display(),
        local_bin.display(),
        tools.display()
    );

    let ingest = format!("{} hooks ingest --runtime codex", person_agit.display());
    let settle = format!("{} hooks settle --runtime codex", person_agit.display());
    let hooks_file = home.join(".codex/hooks.json");
    let approved = serde_json::to_string_pretty(&serde_json::json!({
        "hooks": {
            "SessionStart": [{"hooks": [{"command": ingest, "type": "command"}]}],
            "Stop": [{"hooks": [{"command": settle, "type": "command"}]}],
        }
    }))
    .unwrap();
    std::fs::create_dir_all(hooks_file.parent().unwrap()).unwrap();
    std::fs::write(&hooks_file, &approved).unwrap();
    // Setup runs in `home`, whose own configuration turns the hooks feature on.
    std::fs::write(
        home.join(".codex/config.toml"),
        "[features]\nhooks = true\n",
    )
    .unwrap();
    std::fs::write(
        tools.join("hooks-list.json"),
        serde_json::to_string(&serde_json::json!({"data": [{
            "cwd": home,
            "hooks": [
                hook("sessionStart", &ingest, true, "modified"),
                hook("stop", &settle, false, "trusted"),
                hook("userPromptSubmit", "/usr/bin/other-tool", true, "untrusted"),
            ],
            "warnings": [],
            "errors": [],
        }]}))
        .unwrap(),
    )
    .unwrap();

    let setup = agit(home, &path, &["setup", "--hooks", "--runtime", "codex"]);
    assert!(setup.status.success(), "{setup:?}");
    assert_eq!(std::fs::read_to_string(&hooks_file).unwrap(), approved);
    let said = String::from_utf8_lossy(&setup.stderr).into_owned()
        + &String::from_utf8_lossy(&setup.stdout);
    for expected in [
        "Codex hooks already configured in ~/.codex/hooks.json",
        "SessionStart: hooks ingest --runtime codex",
        "Stop: hooks settle --runtime codex",
        "/hooks",
    ] {
        assert!(said.contains(expected), "{expected}: {said}");
    }
    assert!(!said.contains("other-tool"), "{said}");
    assert!(!said.contains("hooks native-permission"), "{said}");
    assert!(!said.contains("hooks relay"), "{said}");
    assert!(!said.contains("Updating Codex"), "{said}");

    let doctor = agit(home, &path, &["doctor"]);
    let said = String::from_utf8_lossy(&doctor.stdout).into_owned()
        + &String::from_utf8_lossy(&doctor.stderr);
    let row = said
        .lines()
        .find(|line| line.contains("codex hooks"))
        .unwrap_or_else(|| panic!("{said}"));
    for expected in ["SessionStart", "Stop", "/hooks"] {
        assert!(row.contains(expected), "{expected}: {row}");
    }
}

/// A person who deleted AgentGit's Stop hook keeps the approved SessionStart one, so every hook
/// Codex lists runs while no turn is saved. Doctor names the missing hook and the setup command
/// that adds it back; one that judged only the hooks Codex lists would report them approved.
#[test]
fn doctor_reports_a_deleted_stop_hook() {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let home = root.path();
    let person_agit = home.join(".local/bin/agit");
    executable(&person_agit, "#!/bin/sh\nexit 0\n");
    let tools = home.join("tools");
    executable(&tools.join("codex"), FAKE_CODEX);
    let path = format!(
        "{}:{}:/usr/bin:/bin",
        person_agit.parent().unwrap().display(),
        tools.display()
    );
    let ingest = format!("{} hooks ingest --runtime codex", person_agit.display());
    let hooks_file = home.join(".codex/hooks.json");
    std::fs::create_dir_all(hooks_file.parent().unwrap()).unwrap();
    std::fs::write(
        &hooks_file,
        serde_json::to_string_pretty(&serde_json::json!({
            "hooks": {"SessionStart": [{"hooks": [{"command": ingest, "type": "command"}]}]}
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        tools.join("hooks-list.json"),
        serde_json::to_string(&serde_json::json!({"data": [{
            "cwd": home,
            "hooks": [hook("sessionStart", &ingest, true, "trusted")],
            "warnings": [],
            "errors": [],
        }]}))
        .unwrap(),
    )
    .unwrap();

    let doctor = agit(home, &path, &["doctor"]);
    let said = String::from_utf8_lossy(&doctor.stdout).into_owned()
        + &String::from_utf8_lossy(&doctor.stderr);
    let row = said
        .lines()
        .find(|line| line.contains("codex hooks"))
        .unwrap_or_else(|| panic!("{said}"));
    assert!(row.contains("no AgentGit Stop hook"), "{row}");
    assert!(row.contains("agit setup --runtime codex --hooks"), "{row}");
    assert!(!row.contains("approved and enabled"), "{row}");
}
