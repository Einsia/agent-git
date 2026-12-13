//! Discovery of the current process's runtime session.
//!
//! The runtime hands the current transcript's identity to child processes through environment
//! variables; that is more reliable than workspace/CWD, because one directory can host several
//! sessions at once. This module discovers and reads the runtime identity only; it prints no CLI
//! text.

use crate::adapter;
use crate::domain::{link, store::Store};

/// The current session located from the runtime environment variables.
#[derive(Debug, Clone)]
pub struct Current {
    pub runtime: &'static str,
    pub session_id: String,
    pub cwd: Option<String>,
    /// Completed turn count when the transcript parses; None while it is being written or its
    /// format is unknown.
    pub completed_turns: Option<usize>,
    /// The store already holds complete evidence that this session is managed.
    pub managed: bool,
}

/// Environment variables the harness uses to hand a child process the current transcript's id,
/// in lookup order.
///
/// Claude Code exports `CLAUDE_CODE_SESSION_ID`; `CLAUDE_SESSION_ID` is agit's own name for it,
/// carried only by child processes agit starts itself. Both support unmanaged-session safety
/// checks and stale AGIT_SESSION rejection; they select no ordinary command target, except that a
/// bare `agit share` without AGIT_SESSION shares the one conversation they name. The front door's
/// "this conversation" prefers [`FRONT_DOOR_SESSION`], and takes one of these only when it is the
/// single session they name.
pub const ENV_SESSIONS: &[(&str, &str)] = &[
    ("CODEBUDDY_SESSION_ID", "workbuddy"),
    ("HERMES_SESSION_ID", "hermes"),
    ("OPENCLAW_SESSION_ID", "openclaw"),
    ("CLAUDE_CODE_SESSION_ID", "claude-code"),
    ("CLAUDE_SESSION_ID", "claude-code"),
    ("CODEX_SESSION_ID", "codex"),
    ("CODEX_THREAD_ID", "codex"),
    ("OPENCODE_SESSION_ID", "opencode"),
    ("PI_SESSION_ID", "pi"),
    ("ANTIGRAVITY_CONVERSATION_ID", "antigravity-ide"),
];

/// Map a shared environment variable to its specific runtime when companion metadata narrows it.
/// Antigravity CLI and IDE/2.0 share `ANTIGRAVITY_CONVERSATION_ID`; `ANTIGRAVITY_APP_DATA_DIR`
/// disambiguates when pointing at the CLI root.
fn resolve_env_runtime(variable: &'static str, default_runtime: &'static str) -> &'static str {
    if variable == "ANTIGRAVITY_CONVERSATION_ID"
        && let Ok(app_dir) = std::env::var("ANTIGRAVITY_APP_DATA_DIR")
        && let Ok(cli_home) = crate::adapter::antigravity_cli::home()
    {
        let app_path = std::path::Path::new(&app_dir);
        if app_path == cli_home
            || app_path
                .canonicalize()
                .ok()
                .zip(cli_home.canonicalize().ok())
                .is_some_and(|(a, b)| a == b)
        {
            return "antigravity-cli";
        }
    }
    default_runtime
}

/// `<runtime>:<native id>` of the conversation a Claude Code session environment file belongs
/// to, written by the SessionStart hook only into the file of that exact session.
pub const FRONT_DOOR_SESSION: &str = "AGIT_RUNTIME_SESSION";

/// The conversation the front door acts on when none is named: the one the SessionStart hook
/// recorded for this session, else the single one the runtime variables name. A runtime started
/// inside another one inherits the outer one's record and variables, so variables of a second
/// runtime leave the answer open.
pub fn this_conversation() -> Option<(&'static str, String)> {
    let named = named();
    if let Ok(value) = std::env::var(FRONT_DOOR_SESSION)
        && let Some((runtime, id)) = value.split_once(':')
        && !id.trim().is_empty()
        && let Some(&(_, runtime)) = ENV_SESSIONS.iter().find(|(_, r)| *r == runtime)
    {
        return named
            .iter()
            .all(|n| n.runtime == runtime)
            .then(|| (runtime, id.to_string()));
    }
    match named.as_slice() {
        [one] => Some((one.runtime, one.session_id.clone())),
        _ => None,
    }
}

/// The form of `AGIT_SESSION`: `<owner>/<name>@<branch>`.
pub fn encode_env(repo: &str, branch: &str) -> String {
    format!("{repo}@{branch}")
}

/// Decode `AGIT_SESSION`.
pub fn decode_env(value: &str) -> Option<(String, String)> {
    let (repo, branch) = value.split_once('@')?;
    if repo.is_empty() || branch.is_empty() || !repo.contains('/') {
        return None;
    }
    Some((repo.to_string(), branch.to_string()))
}

/// Whether the environment carries a valid AgentGit session identity.
pub fn has_managed_env() -> bool {
    std::env::var("AGIT_SESSION")
        .ok()
        .and_then(|value| decode_env(&value))
        .is_some()
}

/// One runtime session variable and the native session it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    /// The environment variable that carries the identity.
    pub variable: &'static str,
    pub runtime: &'static str,
    pub session_id: String,
}

/// Every distinct session the runtime variables name, in lookup order.
///
/// A runtime that keeps its sessions in files must have that transcript on disk, so a variable
/// holding a deleted id names nothing. A runtime whose sessions live in a database is taken at its
/// variable's word: opening that database, even read-only, can create WAL coordination files, and
/// the callers of this function promise to leave native state untouched.
///
/// A nested runtime inherits its parent's variables, so more than one entry means the environment
/// alone does not say which conversation this process belongs to. Callers report that instead of
/// choosing one; only [`this_conversation`] takes a single entry as the front door's default.
pub fn named() -> Vec<Named> {
    use crate::adapter::native_snapshot::{self, Limits, Unavailable};
    let mut named: Vec<Named> = Vec::new();
    for &(variable, default_runtime) in ENV_SESSIONS {
        let Ok(session_id) = std::env::var(variable) else {
            continue;
        };
        let runtime = resolve_env_runtime(variable, default_runtime);
        if session_id.trim().is_empty()
            || named
                .iter()
                .any(|seen| seen.runtime == runtime && seen.session_id == session_id)
        {
            continue;
        }
        match native_snapshot::lookup_files_without_database(
            runtime,
            &session_id,
            Limits::default(),
        ) {
            Ok(_) | Err(Unavailable::Unsupported) => named.push(Named {
                variable,
                runtime,
                session_id,
            }),
            Err(_) => {}
        }
    }
    named
}

/// The runtime session in the current process environment that resolves to a real transcript.
///
/// A stale environment variable with no transcript is not a live session. The store is read
/// through the read-only `open`, so a protective check never creates `~/.agit`.
pub fn current() -> Option<Current> {
    let store = Store::open().ok().flatten();

    for &(env, default_runtime) in ENV_SESSIONS {
        let Ok(session_id) = std::env::var(env) else {
            continue;
        };
        let runtime = resolve_env_runtime(env, default_runtime);
        if session_id.trim().is_empty() {
            continue;
        }

        let Ok(adapter) = adapter::get(runtime) else {
            continue;
        };
        let Some(path) = adapter.resolve(&session_id, None) else {
            // The environment can hold a deleted id; no transcript means no live session.
            continue;
        };
        if !path.is_file() {
            continue;
        }

        let parsed = adapter.parse_at(&path).ok();
        let (cwd, completed_turns) = match parsed {
            Some(session) => {
                let turns = crate::domain::turn::completed_count(&session);
                (session.cwd, Some(turns))
            }
            None => (None, None),
        };
        let managed = store
            .as_ref()
            .and_then(|s| link::get(s, runtime, &session_id))
            .is_some_and(|link| link::is_managed(&link));

        return Some(Current {
            runtime,
            session_id,
            cwd,
            completed_turns,
            managed,
        });
    }
    None
}

/// The current runtime session when it has not been adopted into AgentGit.
pub fn unmanaged() -> Option<Current> {
    // `AGIT_SESSION` is the identity AgentGit injects itself; even before the runtime's native
    // session id has a complete link written, a managed session started by `run`/`resume`/`new`
    // must not be treated as one that "needs import".
    if has_managed_env() {
        return None;
    }
    current().filter(|session| !session.managed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Claude Code exports `CLAUDE_CODE_SESSION_ID`; child processes agit starts itself carry
    /// `CLAUDE_SESSION_ID`. This pins that both are recognized — otherwise `@` does not resolve
    /// inside a real Claude Code session.
    #[test]
    fn both_claude_session_variables_are_recognized() {
        assert!(ENV_SESSIONS.contains(&("CLAUDE_CODE_SESSION_ID", "claude-code")));
        assert!(ENV_SESSIONS.contains(&("CLAUDE_SESSION_ID", "claude-code")));
    }

    /// Inside Codex the tool shell carries `CODEX_THREAD_ID`, and that thread is the conversation
    /// the front door saves. The SessionStart record names this session even when a variable of
    /// the same runtime is stale; a variable of a second runtime, as in a runtime started inside
    /// another one, leaves the conversation unnamed instead of picking the outer one. Each case
    /// runs in a child process so the variables of the test's own environment take no part.
    #[test]
    fn this_conversation_follows_the_codex_thread_and_the_session_record() {
        const CHILD: &str = "AGIT_RUNTIME_SESSION_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            println!("ANSWER={:?}", this_conversation());
            return;
        }
        const A: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
        const B: &str = "bbbbbbbb-0000-4000-8000-00000000000b";
        let codex_home = tempfile::tempdir().unwrap();
        let day = codex_home.path().join("sessions/2026/10/25");
        std::fs::create_dir_all(&day).unwrap();
        for id in [A, B] {
            std::fs::write(
                day.join(format!("rollout-2026-10-25T00-00-00-{id}.jsonl")),
                "",
            )
            .unwrap();
        }
        let ask = |vars: &[(&str, &str)]| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "infra::runtime_session::tests::this_conversation_follows_the_codex_thread_and_the_session_record",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env_remove(FRONT_DOOR_SESSION);
            for (variable, _) in ENV_SESSIONS {
                command.env_remove(variable);
            }
            command.env("CODEX_HOME", codex_home.path());
            command.envs(vars.iter().copied());
            let output = command.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            stdout
                .lines()
                .find_map(|line| line.strip_prefix("ANSWER=").map(str::to_owned))
                .unwrap_or_else(|| panic!("{stdout}"))
        };
        assert_eq!(
            ask(&[("CODEX_THREAD_ID", A)]),
            format!(r#"Some(("codex", "{A}"))"#)
        );
        let record = format!("codex:{B}");
        assert_eq!(
            ask(&[(FRONT_DOOR_SESSION, &record), ("CODEX_THREAD_ID", A)]),
            format!(r#"Some(("codex", "{B}"))"#)
        );
        assert_eq!(
            ask(&[
                (FRONT_DOOR_SESSION, "claude-code:outer"),
                ("CODEX_THREAD_ID", A)
            ]),
            "None"
        );
    }

    #[test]
    fn session_env_roundtrip() {
        let value = encode_env("me/payments", "refund-fix");
        assert_eq!(value, "me/payments@refund-fix");
        assert_eq!(
            decode_env(&value),
            Some(("me/payments".into(), "refund-fix".into()))
        );
        assert!(decode_env("no-slash@x").is_none());
        assert!(decode_env("a/b@").is_none());
    }

    /// `ANTIGRAVITY_CONVERSATION_ID` identifies the current Antigravity IDE/2.0 conversation only
    /// when its transcript exists on disk, and switches to `antigravity-cli` when
    /// `ANTIGRAVITY_APP_DATA_DIR` points at the CLI root. A stale variable with no transcript
    /// resolves to `None`.
    #[test]
    fn antigravity_conversation_id_routes_by_app_data_dir_and_requires_transcript() {
        const CHILD: &str = "AGIT_ANTIGRAVITY_SESSION_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            println!("ANSWER={:?}", this_conversation());
            return;
        }
        const IDE_ID: &str = "aaaaaaaa-1111-4111-8111-111111111111";
        const CLI_ID: &str = "bbbbbbbb-2222-4222-8222-222222222222";
        const GONE_ID: &str = "cccccccc-3333-4333-8333-333333333333";
        let home = tempfile::tempdir().unwrap();
        for (root, id) in [
            (".gemini/antigravity", IDE_ID),
            (".gemini/antigravity-cli", CLI_ID),
        ] {
            let path = home
                .path()
                .join(root)
                .join("brain")
                .join(id)
                .join(".system_generated/logs/transcript.jsonl");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
        }
        let ask = |vars: &[(&str, &str)]| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "infra::runtime_session::tests::antigravity_conversation_id_routes_by_app_data_dir_and_requires_transcript",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("HOME", home.path())
                .env_remove(FRONT_DOOR_SESSION)
                .env_remove("ANTIGRAVITY_APP_DATA_DIR");
            for (variable, _) in ENV_SESSIONS {
                command.env_remove(variable);
            }
            command.envs(vars.iter().copied());
            let output = command.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            stdout
                .lines()
                .find_map(|line| line.strip_prefix("ANSWER=").map(str::to_owned))
                .unwrap_or_else(|| panic!("{stdout}"))
        };
        let app_dir = home.path().join(".gemini/antigravity");
        let cli_dir = home.path().join(".gemini/antigravity-cli");
        assert_eq!(
            ask(&[
                ("ANTIGRAVITY_CONVERSATION_ID", IDE_ID),
                ("ANTIGRAVITY_APP_DATA_DIR", app_dir.to_str().unwrap()),
            ]),
            format!(r#"Some(("antigravity-ide", "{IDE_ID}"))"#)
        );
        assert_eq!(
            ask(&[
                ("ANTIGRAVITY_CONVERSATION_ID", CLI_ID),
                ("ANTIGRAVITY_APP_DATA_DIR", cli_dir.to_str().unwrap()),
            ]),
            format!(r#"Some(("antigravity-cli", "{CLI_ID}"))"#)
        );
        assert_eq!(ask(&[("ANTIGRAVITY_CONVERSATION_ID", GONE_ID)]), "None");
    }
}
