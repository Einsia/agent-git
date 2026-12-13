//! `agit hooks` — the entry point for runtime hooks (a hidden subcommand).
//!
//! Runtime hooks use separate actions for session discovery, settlement and inbox delivery:
//!
//! * **`ingest` (SessionStart)**: a session starts or switches. It is the **only authoritative
//!   answer** to "which session is running now", see below.
//! * **`settle` (Stop)**: a turn ended, so settle it.
//! * **`relay` (asynchronous SessionStart)**: deliver the owner's queued messages while the
//!   native process owns this session. Staying in its child-process tree lets Claude verify
//!   the relay's authority ([`crate::rc::claude_inbox`]).
//!
//! Ordinary hook failures stay quiet. Archive settlement errors return failure so lost evidence
//! cannot be acknowledged as saved. `ingest` may return one valid SessionStart JSON response;
//! sessions that are none of agit's business produce no output.
//!
//! # Why SessionStart is authoritative and `AGIT_SESSION` is not
//!
//! `agit new` / `resume` injects `AGIT_SESSION=<owner>/<name>@<branch>` when it starts the runtime.
//! That variable is **process-level**: after the user runs `/resume` or `/clear` inside the claude
//! / codex TUI, the process is the same and so is the variable, while **the actual session has
//! changed**. Settling by it writes session B's content into session A's history — that is data
//! corruption, not a user-experience problem.
//!
//! The two switch paths have different shapes:
//!
//! * `/clear` mints a new session id and a new transcript file on the spot, wholly independent of
//!   the old one;
//! * `/resume` mints no new id: it returns to the id of **the session being resumed** and keeps
//!   appending to that session's original file;
//! * both switches fire SessionStart, with `source` being `clear` / `resume` respectively;
//! * the payload carries the **new** `session_id` and `transcript_path`.
//!
//! So locating always goes through the payload's `session_id` → store link → branch. That path is
//! equally immune to switch paths we did not anticipate, because it asks "which session did the
//! turn just now happen in", not "who was this process started for".
//!
//! # Fixing the in-session environment variable in the same pass
//!
//! claude-code injects `CLAUDE_ENV_FILE` when it runs a SessionStart hook, pointing at
//! `~/.claude/session-env/<session_id>/sessionstart-hook-<n>.sh`; the shell fragment written there
//! is read as the **session environment**, and every tool call after it carries that environment —
//! once a session has been switched, the `AGIT_SESSION` read inside the session is the value
//! written here. Each hook writes its own file and all of them are concatenated, so writing our own
//! does not fight another hook's.
//!
//! So an agent typing `agit commit` by hand inside the session resolves correctly too — leave this
//! half unfixed and the stale value from step 2 keeps lying to the user's face.
//!
//! # Why the action is a subcommand and not an empty argument list
//!
//! `setup --hooks` writes `agit hooks ingest` into settings.json, so the action has to parse as a
//! subcommand: a struct taking no arguments turns every SessionStart into
//! `error: unexpected argument 'ingest'` + exit code 2, silently swallowed by the harness.
//! `ingest` is the default action, so a bare `agit hooks` stays equivalent and an existing
//! settings.json needs no rewrite.

use super::CmdResult;
use super::project::SignIn;
use crate::ExitCode;
use crate::domain::{link, link::Link, store::Store, workspace};
use clap::{Args as ClapArgs, Subcommand};
use std::io::Read as _;

mod stop_input;

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub action: Option<Action>,

    /// Which runtime is calling (default: inferred from the payload's transcript path).
    #[arg(long, value_name = "runtime", global = true)]
    pub runtime: Option<String>,
}

#[derive(Subcommand)]
pub enum Action {
    /// SessionStart: record which session is running now (reads the hook JSON on stdin).
    Ingest,
    /// Stop: settle the turn that just ended, located by the payload's session_id.
    Settle {
        /// Wait, bounded, until the transcript holds the stopped turn's reply.
        #[arg(long, hide = true)]
        await_reply: bool,
    },
    /// Recover the pending ordinary Stops in a queue named by `agit status`.
    Recover { queue: String },
    /// Process ordinary Stop requests without holding the native hook open.
    #[command(hide = true)]
    DrainStops { queue: String },
    /// Deliver a Claude Code session's queued workspace messages while that session runs.
    #[command(hide = true)]
    Relay {
        /// The Claude Code session whose messages to deliver.
        #[arg(long, value_name = "id")]
        session: Option<String>,
    },
    /// Register the calling native Claude Code process for shared control.
    #[command(hide = true)]
    NativeControl {
        #[arg(long)]
        session: String,
        #[arg(long)]
        generation: String,
        /// The newest record the plugin saw this process append to the conversation.
        #[arg(long)]
        leaf: Option<String>,
    },
    /// The conversation's lease for the registered terminal above this process, without
    /// registering it again.
    #[command(hide = true)]
    NativeLease {
        #[arg(long)]
        session: String,
        /// The newest record the plugin saw this process append to the conversation.
        #[arg(long)]
        leaf: Option<String>,
    },
    /// Wait for a shared approval without charging the native hook's execution budget.
    #[command(hide = true)]
    NativeApproval {
        #[arg(long)]
        session: String,
        #[arg(long)]
        generation: String,
        #[arg(long)]
        id: String,
    },
    /// PermissionRequest: offer a native Claude Code permission ask to shared control and print
    /// the answer given there; print nothing to leave the ask to the terminal.
    #[command(hide = true)]
    NativePermission,
    /// Spool native lifecycle metadata while its control channel is disconnected.
    #[command(hide = true)]
    NativeEvents {
        #[arg(long)]
        session: String,
        #[arg(long)]
        generation: String,
    },
    /// Accepted from native plugins that report a turn the person aborted before any output. It
    /// records nothing: that turn waits for a later turn's cut or an explicit publication, like
    /// any interrupt.
    #[command(hide = true)]
    NativeComplete {
        #[arg(long)]
        session: String,
        #[arg(long)]
        generation: String,
        #[arg(long)]
        turn: String,
        #[arg(long)]
        reason: String,
    },
}

pub fn run(args: Args) -> CmdResult {
    let runtime = args.runtime.clone();
    match args.action.unwrap_or(Action::Ingest) {
        Action::Ingest => ingest(runtime.as_deref()),
        Action::Settle { await_reply } => settle(runtime.as_deref(), await_reply),
        Action::Recover { queue } | Action::DrainStops { queue } => {
            let finished = super::stop_requests::drain(&queue)?;
            Ok(if finished {
                ExitCode::Ok
            } else {
                ExitCode::Precondition
            })
        }
        // The binary handles this before telemetry, Git setup or helper processes start.
        Action::Relay { .. } => Ok(ExitCode::Ok),
        #[cfg(unix)]
        Action::NativeControl {
            session,
            generation,
            leaf,
        } => {
            let registration = match crate::rc::native_claude::register(&session, &generation) {
                // Another process still writes the conversation: a definite answer, so the
                // terminal keeps holding its input instead of taking agit for unreachable. The
                // plugin asks again every few seconds while it waits, so each refusal also tells
                // the daemons this terminal loaded the conversation: the session start's
                // announcement is made once, and a daemon that missed it would never release its
                // own writer. The announcement is the session start's own; it grants nothing
                // that one doesn't. The daemon's line says what the terminal waits for.
                Err(error) if error.is::<crate::rc::native_claude::NotCurrentWriter>() => {
                    let lease = crate::rc::native_claude::announce_waiting_terminal(&session);
                    println!(
                        "{}",
                        serde_json::json!({ "refused": "not_current_writer", "lease": lease.json() })
                    );
                    return Ok(ExitCode::Ok);
                }
                registration => registration?,
            };
            // Registration is also this terminal's request for the conversation's lease.
            let lease = terminal_lease(&registration, leaf.as_deref()).json();
            println!(
                "{}",
                serde_json::json!({
                    "registration": registration,
                    "descriptor": registration.descriptor,
                    "lease": lease,
                })
            );
            Ok(ExitCode::Ok)
        }
        #[cfg(unix)]
        Action::NativeLease { session, leaf } => {
            // The daemon's own headless writer reports the record its turn ended on: a terminal
            // taking the conversation over must continue from it.
            if crate::rc::harness::settlement_is_delegated() {
                if let Some(leaf) = leaf
                    .as_deref()
                    .filter(|leaf| crate::rc::native_inbox::valid_id(leaf))
                {
                    crate::rc::native_claude::report_writer_leaf(&session, leaf);
                }
                let free = crate::rc::native_claude::Announced::Free;
                println!("{}", serde_json::json!({ "lease": free.json() }));
                return Ok(ExitCode::Ok);
            }
            // Only the registered terminal above this process may ask for its lease.
            let lease = crate::rc::native_claude::ancestor_registration(&session)
                .map(|registration| terminal_lease(&registration, leaf.as_deref()))
                .unwrap_or(crate::rc::native_claude::Announced::Unknown);
            println!("{}", serde_json::json!({ "lease": lease.json() }));
            Ok(ExitCode::Ok)
        }
        #[cfg(not(unix))]
        Action::NativeLease { .. } => {
            anyhow::bail!("Native Claude Code shared control is not supported on this platform")
        }
        #[cfg(not(unix))]
        Action::NativeControl { .. } => {
            anyhow::bail!("Native Claude Code shared control is not supported on this platform")
        }
        #[cfg(unix)]
        Action::NativeApproval {
            session,
            generation,
            id,
        } => {
            let reply = crate::rc::native_claude::wait_approval(&session, &generation, &id)?;
            println!("{}", serde_json::to_string(&reply)?);
            Ok(ExitCode::Ok)
        }
        #[cfg(not(unix))]
        Action::NativeApproval { .. } => {
            anyhow::bail!("Native Claude Code shared control is not supported on this platform")
        }
        Action::NativePermission => {
            native_permission();
            Ok(ExitCode::Ok)
        }
        #[cfg(unix)]
        Action::NativeEvents {
            session,
            generation,
        } => {
            let reply = crate::rc::native_claude::event_queue::exchange(&session, &generation)?;
            println!("{}", serde_json::to_string(&reply)?);
            Ok(ExitCode::Ok)
        }
        #[cfg(not(unix))]
        Action::NativeEvents { .. } => {
            anyhow::bail!("Native Claude Code shared control is not supported on this platform")
        }
        Action::NativeComplete { .. } => Ok(ExitCode::Ok),
    }
}

// ── payload ───────────────────────────────────────────────────────────

/// SessionStart's `source`.
///
/// The shared entry reasons cover Claude Code and Codex; Claude also reports native forks.
/// Anything unrecognized becomes `Other` — when a value we have never seen appears, the safe
/// behavior is "register without claiming", not guessing startup and claiming a branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Startup,
    Resume,
    Clear,
    Fork,
    Compact,
    Other,
}

impl Source {
    fn parse(s: Option<&str>) -> Source {
        match s {
            Some("startup") => Source::Startup,
            Some("resume") => Source::Resume,
            Some("clear") => Source::Clear,
            Some("fork") => Source::Fork,
            Some("compact") => Source::Compact,
            _ => Source::Other,
        }
    }
}

/// A permission ask's answer from shared control, as the PermissionRequest hook output; nothing
/// when shared control gives none, so a failure never turns into an answer the person did not
/// give. A payload over the bound does not parse, and so decides nothing.
fn native_permission() {
    #[cfg(unix)]
    {
        const PAYLOAD_LIMIT: u64 = 4 * 1024 * 1024;
        let mut buf = String::new();
        if std::io::stdin()
            .take(PAYLOAD_LIMIT)
            .read_to_string(&mut buf)
            .is_ok()
            && let Ok(payload) = serde_json::from_str(&buf)
            && let Some(decision) = crate::rc::native_claude::permission::decide(&payload)
        {
            println!(
                "{}",
                serde_json::json!({"hookSpecificOutput":
                    {"hookEventName":"PermissionRequest","decision":decision}})
            );
        }
    }
}

/// The few facts the hook gets from stdin.
struct Event {
    session_id: String,
    cwd: Option<String>,
    transcript_path: Option<String>,
    source: Source,
    session_title: Option<String>,
    hook_event_name: Option<String>,
    #[cfg(unix)]
    permission_mode: Option<String>,
    /// The prompt that opened the turn a Stop ended, as Claude Code names it in the payload and
    /// in that prompt's own record (`promptId`).
    prompt_id: Option<String>,
    /// Whether the extension that runs this settlement shows the line it prints when the turn
    /// isn't saved ([`super::settle_failures`]).
    shows_notice: bool,
}

fn parse_event(buf: &str) -> Option<Event> {
    let v: serde_json::Value = serde_json::from_str(buf).ok()?;
    let sid = v.get("session_id")?.as_str()?.to_string();
    if sid.is_empty() {
        return None;
    }
    let get = |k: &str| {
        v.get(k)
            .and_then(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    };
    Some(Event {
        session_id: sid,
        cwd: get("cwd"),
        transcript_path: get("transcript_path"),
        source: Source::parse(v.get("source").and_then(|s| s.as_str())),
        session_title: get("session_title"),
        hook_event_name: get("hook_event_name"),
        #[cfg(unix)]
        permission_mode: get("permission_mode"),
        prompt_id: get("prompt_id"),
        shows_notice: v.get("shows_notice").and_then(serde_json::Value::as_bool) == Some(true),
    })
}

/// Consume the relay credential while the binary still owns a single-threaded environment.
///
/// # Safety
/// Must run before any threads or helper processes start.
pub unsafe fn relay_entry(raw_args: &[std::ffi::OsString]) -> Option<i32> {
    if raw_args.get(1).is_none_or(|arg| arg != "hooks")
        || raw_args.get(2).is_none_or(|arg| arg != "relay")
    {
        return None;
    }
    #[cfg(unix)]
    // SAFETY: the binary calls this before its normal startup path.
    let credentials = unsafe { crate::rc::claude_inbox::Credentials::take_env() };
    use clap::Parser as _;
    if let Ok(cli) = super::Cli::try_parse_from(raw_args)
        && let Some(super::Commands::Hooks(args)) = cli.command
        && let Some(Action::Relay { session }) = args.action
    {
        let session = session.or_else(|| {
            read_event(args.runtime.as_deref())
                .filter(|event| starts_inbox_relay(args.runtime.as_deref(), event))
                .map(|event| event.session_id)
        });
        #[cfg(unix)]
        if let (Some(session), Some(credentials)) = (session, credentials) {
            let _ = crate::rc::claude_inbox::run_relay(&session, credentials);
        }
        #[cfg(not(unix))]
        let _ = session;
    }
    Some(0)
}

/// The relay is ready before a turn ends and remains available when the live mode changes.
fn starts_inbox_relay(runtime: Option<&str>, event: &Event) -> bool {
    runtime_of(runtime, event.transcript_path.as_deref()) == "claude-code"
        && event.hook_event_name.as_deref() == Some("SessionStart")
}

fn read_payload() -> Option<String> {
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf).ok()?;
    Some(buf)
}

fn read_event(runtime: Option<&str>) -> Option<Event> {
    event_from(runtime, &read_payload()?)
}

fn event_from(runtime: Option<&str>, buf: &str) -> Option<Event> {
    let normalized = runtime.and_then(|name| crate::adapter::normalize(name).ok());
    if matches!(normalized, Some("antigravity-cli" | "antigravity-ide")) || runtime.is_none() {
        if let Some(event) = antigravity_event_from(normalized, buf) {
            return Some(event);
        }
        if matches!(normalized, Some("antigravity-cli" | "antigravity-ide")) {
            return None;
        }
    }
    let mut event = parse_event(buf)?;
    match runtime.and_then(|runtime| crate::adapter::normalize(runtime).ok()) {
        Some("workbuddy") if event.cwd.is_none() => {
            event.cwd = std::env::var("CODEBUDDY_PROJECT_DIR")
                .ok()
                .filter(|cwd| !cwd.is_empty());
        }
        Some("hermes") => {
            let value: serde_json::Value = serde_json::from_str(buf).ok()?;
            if value["hook_event_name"] == "on_session_start" {
                event.source = Source::Startup;
            }
        }
        // Gemini names its transcript in the payload; one outside a project's `chats` folder
        // under Gemini's home is not a session of it, and nothing is read from it.
        Some("gemini-cli") => {
            let home = crate::adapter::gemini_cli::home().ok()?;
            if !event.transcript_path.as_deref().is_some_and(|path| {
                crate::adapter::gemini_cli::is_session_file(&home, std::path::Path::new(path))
            }) {
                eprintln!(
                    "agit: the hook names no Gemini CLI session transcript; nothing captured"
                );
                return None;
            }
        }
        // Pi's extension names the session file; one that is not a Pi session file in Pi's
        // sessions folder is not read.
        Some("pi") if !names_pi_session(&event) => {
            eprintln!("agit: the extension names no Pi session file; nothing captured");
            return None;
        }
        _ => {}
    }
    Some(event)
}

/// Whether `event` names a Pi session file agit may read.
fn names_pi_session(event: &Event) -> bool {
    event
        .transcript_path
        .as_deref()
        .is_some_and(|path| crate::adapter::pi::is_session_file(std::path::Path::new(path)))
}

/// Which runtime is calling us.
///
/// An explicit `--runtime` wins; otherwise the transcript path decides — it is a fact the payload
/// carries itself, more reliable than every settings.json remembering to spell a flag right. When
/// Decode a camelCase Antigravity hook payload and route by its verified transcript root.
/// CLI, IDE, and Antigravity 2.0 share `~/.gemini/config/hooks.json`, so the transcript path
/// decides which product adapter owns the session rather than the static hook command flag.
fn antigravity_event_from(explicit: Option<&'static str>, buf: &str) -> Option<Event> {
    let payload: serde_json::Value = serde_json::from_str(buf).ok()?;
    let id = payload["conversationId"].as_str()?;
    let reported = std::path::Path::new(payload["transcriptPath"].as_str()?);
    let stop = match payload.get("hookEventName") {
        Some(name) if name == "Stop" => true,
        Some(name) if name == "SessionStart" => false,
        None => payload.get("executionNum").is_some(),
        _ => return None,
    };
    if stop && payload["fullyIdle"] != true {
        return None;
    }
    let (surface, path) =
        if let Some(path) = crate::adapter::antigravity_cli::hook_transcript(id, reported, stop) {
            ("antigravity-cli", path)
        } else {
            let path = crate::adapter::antigravity_ide::hook_transcript(id, reported, stop)?;
            ("antigravity-ide", path)
        };
    // When no explicit Antigravity runtime flag was passed, only accept genuine Antigravity paths.
    let _ = explicit;
    let workspaces = payload["workspacePaths"].as_array()?;
    let cwd = match workspaces.as_slice() {
        [workspace] => workspace.as_str()?,
        [original, current] if stop && surface == "antigravity-cli" => {
            let original = std::path::Path::new(original.as_str()?);
            let current = current.as_str()?;
            let store = Store::open().ok()??;
            let claim = link::get(&store, "antigravity-cli", id)?;
            (super::stop_requests::indexed_agy_claim(&claim, original)
                && payload["cwd"].as_str().map(std::path::Path::new) == Some(original)
                && matches!(original.try_exists(), Ok(false))
                && std::path::Path::new(current).is_dir())
            .then_some(current)?
        }
        many if many.len() > 1 && surface == "antigravity-ide" => {
            let reported_cwd = payload["cwd"].as_str()?;
            let reported_path = std::path::Path::new(reported_cwd);
            if !reported_path.is_absolute() {
                return None;
            }
            let mut matched = None;
            for entry in many {
                let candidate = entry.as_str()?;
                let candidate_path = std::path::Path::new(candidate);
                if candidate_path.is_absolute() && reported_path.starts_with(candidate_path) {
                    if matched.is_some() {
                        return None;
                    }
                    matched = Some(candidate);
                }
            }
            matched?
        }
        _ => return None,
    };
    if !std::path::Path::new(cwd).is_absolute() {
        return None;
    }
    Some(Event {
        session_id: id.to_owned(),
        cwd: Some(cwd.to_owned()),
        transcript_path: Some(path.to_str()?.to_owned()),
        source: if stop { Source::Other } else { Source::Startup },
        session_title: None,
        hook_event_name: Some(if stop { "Stop" } else { "SessionStart" }.into()),
        #[cfg(unix)]
        permission_mode: None,
        prompt_id: None,
        shows_notice: false,
    })
}

/// nothing answers, treat it as claude-code: it is what installs that hook into a settings.json.
fn runtime_of(explicit: Option<&str>, transcript_path: Option<&str>) -> &'static str {
    let normalized = explicit.and_then(|r| crate::adapter::normalize(r).ok());
    if (normalized.is_none() || matches!(normalized, Some("antigravity-cli" | "antigravity-ide")))
        && let Some(path) = transcript_path
    {
        let p = std::path::Path::new(path);
        if crate::adapter::antigravity_cli::path_id(p).is_some() {
            return "antigravity-cli";
        }
        if crate::adapter::antigravity_ide::path_id(p).is_some() {
            return "antigravity-ide";
        }
    }
    if let Some(n) = normalized {
        return n;
    }
    match transcript_path {
        Some(p) if p.contains("/.codex/") => "codex",
        Some(p) if p.contains("/.gemini/antigravity-cli/") => "antigravity-cli",
        Some(p)
            if p.contains("/.gemini/antigravity-ide/") || p.contains("/.gemini/antigravity/") =>
        {
            "antigravity-ide"
        }
        Some(p) if p.contains("/.gemini/") => "gemini-cli",
        Some(p) if p.contains("/.claude/") => "claude-code",
        _ => "claude-code",
    }
}

/// Whether the hook comes from a side conversation, which agit neither records, announces, nor
/// captures. Codex alone decides when such a conversation closes or expires, and a record agit
/// kept would outlive it.
fn side_conversation(runtime: &str, ev: &Event) -> bool {
    runtime == "codex"
        && crate::adapter::codex::side_conversation(
            ev.transcript_path.as_deref().map(std::path::Path::new),
        )
}

/// The directory the session started in, which decides whether a project captures it.
///
/// A hook's `cwd` follows the session's current directory, so a session started elsewhere that
/// later runs commands inside a project would otherwise be adopted into that project's
/// repository. The transcript's first recorded directory is the start. A session that is only now
/// starting may have no transcript yet, and a runtime that reports no transcript offers nothing
/// better; in those cases the reported directory is the start. Any other event without a recorded
/// directory has no known start and is captured by no project.
fn session_origin(ev: &Event) -> Option<String> {
    if let Some(id) = ev
        .transcript_path
        .as_deref()
        .and_then(|path| crate::adapter::antigravity_cli::path_id(std::path::Path::new(path)))
    {
        let indexed = crate::adapter::antigravity_cli::recorded_workspace(id)?;
        let cwd = std::path::Path::new(ev.cwd.as_deref()?)
            .canonicalize()
            .ok()?;
        return (std::path::Path::new(&indexed).canonicalize().ok()? == cwd).then_some(indexed);
    }
    if let Some((root, id)) = ev.transcript_path.as_deref().and_then(|path| {
        crate::adapter::antigravity_ide::path_root_and_id(std::path::Path::new(path))
    }) {
        let cwd = ev.cwd.as_deref()?;
        let cwd_path = std::path::Path::new(cwd);
        if !cwd_path.is_absolute() {
            return None;
        }
        return match crate::adapter::antigravity_ide::workspace_lookup_at(&root, id) {
            crate::adapter::antigravity::WorkspaceLookup::Indexed(workspaces) => {
                let cwd_canon = cwd_path.canonicalize().ok()?;
                workspaces
                    .iter()
                    .any(|w| w.is_absolute() && w.canonicalize().ok().as_ref() == Some(&cwd_canon))
                    .then(|| cwd.to_owned())
            }
            crate::adapter::antigravity::WorkspaceLookup::ChildSession => None,
            crate::adapter::antigravity::WorkspaceLookup::Unindexed => Some(cwd.to_owned()),
        };
    }
    match ev.transcript_path.as_deref() {
        Some(path) => crate::tui::screens::selector::recorded_cwd(std::path::Path::new(path))
            .or_else(|| {
                matches!(ev.source, Source::Startup | Source::Clear)
                    .then(|| ev.cwd.clone())
                    .flatten()
            }),
        None => ev.cwd.clone(),
    }
}

// ── ingest (SessionStart) ─────────────────────────────────────────────

/// What this SessionStart does with this session.
///
/// A pure function so that **the decision itself** can be asserted on: it has four branches, and in
/// three of them the cost of being wrong is silent data corruption (claiming the wrong branch /
/// not claiming when it should / not clearing a stale environment when it should).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Claim this session id with the branch `AGIT_SESSION` names.
    Claim,
    /// Record existence only (link-only); the binding is left for the user to give explicitly.
    Register,
    /// Touch nothing.
    Nothing,
}

/// * `env_session`: whether `AGIT_SESSION` is present (only a session we started has it).
/// * `known`: whether the store already holds a link for this session id.
/// * `bound`: whether that existing link already has a binding (agent + branch).
pub fn decide(source: Source, env_session: bool, known: bool, bound: bool) -> Decision {
    match source {
        // compact is the same session with its context compacted. The binding does not change —
        // the compact boundary is handled by the VIEW logic at settlement, which already knows it.
        Source::Compact => Decision::Nothing,

        // The session we just started: `AGIT_SESSION` names exactly it, so claim it.
        //
        // **Claim only on startup.** On resume, `AGIT_SESSION` names the session current at
        // launch, while the id in the payload is the **other** session the user just switched to —
        // claiming from it binds two sessions to the same branch.
        Source::Startup if env_session && !bound => Decision::Claim,

        // Already bound (both the fast and the slow resume path write the link before launch):
        // do nothing.
        _ if bound => Decision::Nothing,

        // Everything else — a claude the user started themselves, a new session out of `/clear`,
        // a `/resume` into a session that was never adopted — is registered as awaiting a name.
        // This does not break "adoption is explicit": link-only is precisely the "marked, but not
        // yet under version control" state, and real adoption still takes a name from the user.
        _ if !known => Decision::Register,

        _ => Decision::Nothing,
    }
}

/// Whether this session is any of agit's business.
///
/// A bound directory or injected identity permits registration of a new session. Ingest also
/// checks the exact link for an already adopted session, regardless of its current directory.
///
/// # Why not "register everything"
///
/// "Registering" sounds harmless — a JSON record of a few dozen bytes. But the store is not
/// write-only: stale-environment checks in [`crate::commands::context`] traverse registered
/// links. Registering everything lets the store grow without bound with "the
/// total number of sessions ever started in any directory on this machine", so every command slows
/// down with it and never comes back down.
///
/// The cost grows with the number of links, and under "register everything" that number is the
/// total number of sessions ever started on this machine — it only goes up, never down. So this is
/// not "a bit slower", it is a permanent rise in the floor of every command.
///
/// This is exactly the shape `docs/07_tui.md` §4.1 forbids with "cost must not scale with count".
///
/// # How a session in an unbound directory is seen
///
/// The TUI scans the runtime index itself (`sessions_for(cwd)` in `tui::screens::sessions`); that
/// path does not care about binding, and its answer is complete. Registering fewer links on the
/// hook side costs the user nothing they can see — **discovery** is the index's job, not the
/// store's. The store records only "what the user selected".
pub fn concerns_us(bound: bool, env_session: bool) -> bool {
    bound || env_session
}

fn ingest(runtime: Option<&str>) -> CmdResult {
    // Any failure exits 0 silently. The only stdout allowed here is one complete response the
    // hook harness understands; diagnostics would corrupt that protocol.
    if let Some(response) = ingest_inner(runtime) {
        println!("{response}");
    }
    Ok(ExitCode::Ok)
}

fn ingest_inner(runtime: Option<&str>) -> Option<serde_json::Value> {
    // The supervisor lands its exact native identity. Runtime helper processes
    // inherit its environment but cannot claim its conversation branch.
    if crate::rc::harness::settlement_is_delegated() {
        return None;
    }
    let ev = read_event(runtime)?;
    let rt = runtime_of(runtime, ev.transcript_path.as_deref());
    if rt == "antigravity-cli"
        && let Ok(ticket) = std::env::var(super::resume::AGY_HANDOFF)
    {
        if ev.source != Source::Startup {
            return None;
        }
        let cwd = std::path::Path::new(ev.cwd.as_deref()?);
        return Some(
            match super::resume::accept_agy_handoff(&ticket, &ev.session_id, cwd) {
                Ok(context) => serde_json::json!({"injectSteps": [{"userMessage": context}]}),
                Err(error) => {
                    serde_json::json!({"injectSteps": [{"errorMessage": {"userMessage": format!("AGit did not restore this conversation: {error}")}}]})
                }
            },
        );
    }
    if side_conversation(rt, &ev) {
        return None;
    }
    take_out_memory_sections(rt, &ev);
    let restored = restored_title(rt, &ev);
    let mut response = session_start(rt, &ev);
    if let Some(notice) = announce_terminal(rt, &ev) {
        let response = response.get_or_insert_with(
            || serde_json::json!({"hookSpecificOutput": {"hookEventName": "SessionStart"}}),
        );
        // Beside, never instead of, what the session start already tells the person (where the
        // conversation uploads, a sign-in problem).
        let message = match response["systemMessage"].as_str() {
            Some(earlier) if !earlier.is_empty() => format!("{earlier}\n{notice}"),
            _ => notice,
        };
        response["systemMessage"] = serde_json::Value::String(message);
    }
    let Some(title) = restored else {
        return response;
    };
    Some(with_session_title(response, title))
}

/// `response` with Claude Code's session title set to `title`. Claude Code rejects a
/// `hookSpecificOutput` without its `hookEventName` and drops the whole response with it, the
/// `systemMessage` beside it included, so the event name is set whatever the response held.
fn with_session_title(response: Option<serde_json::Value>, title: String) -> serde_json::Value {
    let mut response = response.unwrap_or_else(|| serde_json::json!({}));
    response["hookSpecificOutput"]["hookEventName"] =
        serde_json::Value::String("SessionStart".into());
    response["hookSpecificOutput"]["sessionTitle"] = serde_json::Value::String(title);
    response
}

/// The lease of the registered terminal, continuing the branch whose newest record is `leaf`.
/// The plugin also runs inside the daemon's own headless writer, which is no terminal and holds
/// nothing back.
#[cfg(unix)]
fn terminal_lease(
    registration: &crate::rc::native_claude::Registration,
    leaf: Option<&str>,
) -> crate::rc::native_claude::Announced {
    if crate::rc::harness::settlement_is_delegated() {
        return crate::rc::native_claude::Announced::Free;
    }
    let loaded = leaf
        .filter(|leaf| crate::rc::native_inbox::valid_id(leaf))
        .and_then(|leaf| {
            Some(crate::rc::lease::Loaded {
                leaf: leaf.to_owned(),
                transcript: registration.transcript_path().ok()?,
            })
        });
    crate::rc::native_claude::announce_terminal(
        &registration.session,
        registration.process.pid,
        true,
        loaded,
    )
}

/// A terminal that loaded a conversation the daemon runs headless takes it over at the headless
/// turn boundary; this hook announces it whether or not the AgentGit plugin runs there. Returns
/// the line the terminal shows while its own input must wait.
fn announce_terminal(rt: &str, ev: &Event) -> Option<String> {
    #[cfg(unix)]
    {
        if rt != "claude-code" || !matches!(ev.source, Source::Startup | Source::Resume) {
            return None;
        }
        let pid = crate::rc::native_claude::terminal_of_hook(&ev.session_id)?;
        match crate::rc::native_claude::announce_terminal(&ev.session_id, pid, false, None) {
            crate::rc::native_claude::Announced::Lease(_, notice) => notice,
            _ => None,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (rt, ev);
        None
    }
}

/// Claude Code's own title for a session that an earlier agit renamed with a placeholder: a name
/// chosen before the placeholder, the title Claude Code generated, its summary, or else the label
/// Claude Code lists an untitled session by. Hook input names the current title, so any other
/// title is left alone, whether or not agit manages the session now.
fn restored_title(rt: &str, ev: &Event) -> Option<String> {
    if rt != "claude-code"
        || !matches!(ev.source, Source::Startup | Source::Resume | Source::Fork)
        || !ev
            .session_title
            .as_deref()
            .is_some_and(crate::adapter::native_title::agit_placeholder)
    {
        return None;
    }
    let transcript = std::fs::read(ev.transcript_path.as_deref()?).ok()?;
    let transcript = String::from_utf8_lossy(&transcript);
    crate::adapter::native_title::native_title(rt, &ev.session_id, &transcript, None).or_else(
        || {
            Some(crate::adapter::native_title::claude_untitled_label(
                &transcript,
                crate::adapter::native_title::claude_user_config().as_deref(),
            ))
        },
    )
}

/// The conversation a Codex rollout's header says this one continues, if it names one.
fn codex_continues(transcript: Option<&str>) -> Option<String> {
    let head = crate::adapter::codex_rollout::first_line(
        std::path::Path::new(transcript?),
        crate::adapter::codex_rollout::HEADER_LIMIT,
    )
    .ok()?;
    let record: serde_json::Value = serde_json::from_slice(&head).ok()?;
    (record["type"] == "session_meta")
        .then(|| {
            record["payload"]["forked_from_id"]
                .as_str()
                .map(str::to_owned)
        })
        .flatten()
}

/// The claim id an agit launch passes along, if any.
fn launch_env() -> Option<String> {
    std::env::var(link::launch::ENV)
        .ok()
        .filter(|value| !value.is_empty())
}

/// Whether a Codex session carries agit's launch variables without holding a branch of its own.
/// Codex runs every session's hooks in one shared process, which keeps the variables of whichever
/// agit launch started it, so they say nothing about this session.
fn foreign_launch_env(rt: &str, store: Option<&Store>, session_id: &str) -> bool {
    rt == "codex"
        && !crate::rc::harness::settlement_is_delegated()
        && (super::context::from_session_env().is_some() || launch_env().is_some())
        && store.is_none_or(|store| {
            // A link that can't be read is left to the paths that report it.
            let exists = link::link_path(store, rt, session_id).exists();
            !exists
                || link::get(store, rt, session_id)
                    .is_some_and(|link| link.agent.is_none() || link.branch.is_none())
        })
}

/// Takes the sections earlier versions of agit wrote out of the Claude Code memory index of the
/// conversation's folder ([`super::memory::take_out_sections`]), at a session start and after
/// each turn. The conversation running the hook can still send a section its index held when it
/// started; the cleaning keeps it from the next conversation started in the folder.
fn take_out_memory_sections(rt: &str, ev: &Event) {
    clean_runtime_memory(rt, ev.cwd.as_deref().map(std::path::Path::new));
}

pub(super) fn clean_runtime_memory(rt: &str, cwd: Option<&std::path::Path>) {
    if rt != "claude-code" {
        return;
    }
    if let Some(cwd) = cwd
        && let Some(memory) = crate::infra::runtime_memory::locate(rt, cwd)
    {
        let _ = super::memory::take_out_sections(&memory.dir);
    }
}

/// Record which session started and describe its state to the agent.
fn session_start(rt: &'static str, ev: &Event) -> Option<serde_json::Value> {
    let env_session = super::context::from_session_env();

    let dir = ev.cwd.as_deref().map(std::path::Path::new);
    let origin = session_origin(ev);
    let origin = origin.as_deref().map(std::path::Path::new);
    // A branch an unconfirmed Codex link names is held from the first time agit sees it, so the
    // hold outlives the link whatever becomes of it.
    if rt == "codex"
        && let Some(store) = Store::open().ok().flatten()
    {
        let _ = link::launch::record_holds(&store);
    }
    // A fresh Codex session that an agit launch made a claim for takes it below. Any other one
    // carrying the launch's variables isn't that launch's: agit records nothing for it here, and
    // says so to the person.
    // A launch's claim is for the session it starts, begun as the launch begins it: a fresh
    // `codex` can't take what a `codex resume` launch made, nor the other way round.
    let start = match ev.source {
        Source::Startup => Some(link::launch::STARTUP),
        Source::Resume => Some(link::launch::RESUME),
        _ => None,
    };
    // The conversation this one continues, as its rollout's header names it.
    let continues = (rt == "codex")
        .then(|| codex_continues(ev.transcript_path.as_deref()))
        .flatten();
    let launch_claim = rt == "codex"
        && foreign_launch_env(rt, Store::open().ok().flatten().as_ref(), &ev.session_id);
    if launch_claim {
        let claimable = match (&env_session, launch_env(), origin, start) {
            (Some((slug, branch)), Some(id), Some(origin), Some(start)) => {
                Store::open().ok().flatten().is_some_and(|store| {
                    link::launch::open(
                        &store,
                        rt,
                        &id,
                        link::launch::Taker {
                            slug,
                            branch,
                            origin,
                            start,
                            session_id: &ev.session_id,
                            continues: continues.as_deref(),
                        },
                    )
                })
            }
            _ => false,
        };
        if !claimable {
            return Some(serde_json::json!({ "systemMessage": link::launch::NOTICE }));
        }
    }
    // A new conversation in a git worktree an on folder covers is where that coverage begins,
    // when nothing began it before: from then on, conversations there upload by themselves.
    if matches!(ev.source, Source::Startup | Source::Clear)
        && let Some(origin) = origin
    {
        super::project::adopt(origin, rt, &ev.session_id);
    }
    let bound = origin
        .map(|d| workspace::read(d).is_some() || super::project::registration_scope(d))
        .unwrap_or(false);
    // Codex running this conversation's hook is what `agit on` waits for before anything else
    // saves it.
    if rt == "codex" && bound {
        super::project::codex_hooks_seen(&ev.session_id);
    }
    if rt == "codex" && ev.source != Source::Compact {
        let _ = crate::rc::runtime_sources::Registry::open()
            .and_then(|registry| registry.enroll_default());
    }
    crate::telemetry::runtime(rt);
    crate::telemetry::observe(crate::telemetry::Observation::WorkspaceBound(bound));
    let existing = Store::open()
        .ok()
        .flatten()
        .and_then(|store| link::get(&store, rt, &ev.session_id));
    let has_binding = existing
        .as_ref()
        .map(|l| l.agent.is_some() && l.branch.is_some())
        .unwrap_or(false);
    if !has_binding && !concerns_us(bound, env_session.is_some()) {
        // Nothing saves this conversation, and a folder nothing saves says so once, to the
        // person only.
        return announces_upload(rt, ev.source)
            .then(|| origin.and_then(super::project::unsaved_folder_line))
            .flatten()
            .map(|line| serde_json::json!({ "systemMessage": line }));
    }

    let store = Store::open_or_init().ok()?;
    let _branch_guard = if ev.source == Source::Startup {
        env_session
            .as_ref()
            .map(|(slug, branch)| link::lock_branch(&store, slug, branch))
            .transpose()
            .ok()?
    } else {
        None
    };
    let _link_guard = link::lock(&store, rt, &ev.session_id).ok()?;
    // The initial lookup only decides whether to enter. Ownership must be reread under the
    // branch and link locks so concurrent imports cannot be overwritten by a stale claim.
    let existing = link::get(&store, rt, &ev.session_id);
    let has_binding = existing
        .as_ref()
        .is_some_and(|link| link.agent.is_some() && link.branch.is_some());
    if !has_binding && !concerns_us(bound, env_session.is_some()) {
        return None;
    }

    // The session a launch started, already linked by another path: the launch's claim is its
    // own, so it is retired here rather than left for another session to take.
    let mut own_launch = false;
    if rt == "codex"
        && has_binding
        && let (Some(id), Some((slug, branch))) = (launch_env(), &env_session)
        && existing.as_ref().is_some_and(|link| {
            link.branch.as_ref() == Some(branch)
                && super::context::slug_of_link(link).as_deref() == Some(slug.as_str())
        })
    {
        // That launch's claim still fits this very session: it is the one agit started.
        own_launch = match (origin, start) {
            (Some(origin), Some(start)) => link::launch::open(
                &store,
                rt,
                &id,
                link::launch::Taker {
                    slug,
                    branch,
                    origin,
                    start,
                    session_id: &ev.session_id,
                    continues: continues.as_deref(),
                },
            ),
            _ => false,
        };
        link::launch::retire(&store, rt, &id, slug, branch, &ev.session_id);
    }
    let decision = if launch_claim && !has_binding {
        Decision::Claim
    } else {
        decide(
            ev.source,
            env_session.is_some(),
            existing.is_some(),
            has_binding,
        )
    };
    let env_value = match decision {
        Decision::Claim => {
            let (repo, branch) = env_session.clone()?;
            // A Codex session claims only the launch made for it, once.
            let claimed_by = if rt == "codex" {
                let taken = match (launch_env(), origin, start) {
                    (Some(id), Some(origin), Some(start)) => link::launch::take(
                        &store,
                        rt,
                        &id,
                        link::launch::Taker {
                            slug: &repo,
                            branch: &branch,
                            origin,
                            start,
                            session_id: &ev.session_id,
                            continues: continues.as_deref(),
                        },
                    ),
                    _ => false,
                };
                if !taken {
                    return Some(serde_json::json!({ "systemMessage": link::launch::NOTICE }));
                }
                own_launch = true;
                Some(link::launch::CLAIMED_BY.to_owned())
            } else {
                None
            };
            let mut lk = existing.unwrap_or_else(|| Link::new(rt, &ev.session_id, dir));
            lk.claimed_by = claimed_by;
            if lk.cwd.is_none() {
                lk.cwd = ev.cwd.clone();
            }
            // The agent name and the namespace are recorded apart: the slug in `AGIT_SESSION` is
            // complete, and splitting it keeps later Stop settlements and SessionStarts from
            // filling an organization's repo in as the signed-in account's.
            match super::parse_slug(&repo) {
                Ok((owner, agent)) => {
                    lk.owner = Some(owner);
                    lk.agent = Some(agent);
                }
                Err(_) => lk.agent = Some(repo.clone()),
            }
            lk.branch = Some(branch.clone());
            link::write(&store, &lk)
                .ok()
                .and_then(|_| session_env_value(&lk))
        }
        Decision::Register => {
            let _ = link::write(&store, &Link::new(rt, &ev.session_id, origin));
            None
        }
        Decision::Nothing => link::get(&store, rt, &ev.session_id)
            .as_ref()
            .and_then(session_env_value),
    };

    // A session starting in a folder that uploads automatically is the moment to upload what
    // earlier sessions there left behind; the worker does it after this hook returns.
    if matches!(ev.source, Source::Startup | Source::Resume)
        && let Some(dir) = dir
    {
        let _ = super::project::catch_up(dir);
    }
    // Only this session's complete claim may propagate. An incomplete claim clears any
    // inherited AGIT_SESSION instead of making the next command inherit another identity.
    write_session_env(rt, &ev.session_id, env_value.as_deref());
    if ev.source != Source::Compact
        && let Some(origin) = origin
        && super::project::captured_by_project(rt, &ev.session_id, origin)
    {
        let _ = super::project::record_memory_start(rt, &ev.session_id, origin);
    }
    // The team memory reaches a Codex session agit itself started for this branch, as context
    // Codex gives the model as a developer message; any other session (a codex the person
    // started, one under another launch's variables) gets none.
    let memory = env_session
        .as_ref()
        .filter(|_| own_launch)
        .and_then(|(slug, branch)| codex_memory(slug, branch));
    with_memory_context(upload_announcement(rt, ev, origin), memory)
}

/// The team memory index for a Codex session of `slug`@`branch`, from the repository's copy on
/// this computer; `None` when there is none or it can't be read.
fn codex_memory(slug: &str, branch: &str) -> Option<String> {
    let (owner, name) = super::parse_slug(slug).ok()?;
    let repo =
        crate::domain::repo::Repo::open(crate::infra::config::repo_dir(&owner, &name).ok()?)?;
    super::memory::codex_instructions(&repo, branch, slug)
        .ok()
        .flatten()
}

/// `response` with `memory` added as the session's additional context, the event name set as the
/// hook protocol needs it.
fn with_memory_context(
    response: Option<serde_json::Value>,
    memory: Option<String>,
) -> Option<serde_json::Value> {
    let Some(memory) = memory else {
        return response;
    };
    let mut response = response.unwrap_or_else(|| serde_json::json!({}));
    response["hookSpecificOutput"]["hookEventName"] =
        serde_json::Value::String("SessionStart".into());
    response["hookSpecificOutput"]["additionalContext"] = serde_json::Value::String(memory);
    Some(response)
}

/// What the person is told when a session starts: where a conversation the folder uploads goes,
/// and who can read it there, or, when they resume one the folder holds back, that it is not
/// uploaded. None of it reaches the model.
fn upload_announcement(
    rt: &'static str,
    ev: &Event,
    origin: Option<&std::path::Path>,
) -> Option<serde_json::Value> {
    if !announces_upload(rt, ev.source) {
        return None;
    }
    // A conversation another session continues uploads nothing, whatever its folder does.
    if let Some(line) = superseded_line(rt, &ev.session_id) {
        return Some(serde_json::json!({ "systemMessage": line }));
    }
    let notice = origin
        .and_then(|origin| {
            super::project::automatic_upload(rt, &ev.session_id, origin, UPLOAD_VISIBILITY_WAIT)
        })
        .map(|upload| upload_notice(&upload));
    let held = origin
        .filter(|_| ev.source == Source::Resume)
        .and_then(|origin| super::project::held_earlier(rt, &ev.session_id, origin))
        .map(|held| held_notice(&held, &ev.session_id));
    let unsaved = origin
        .filter(|_| notice.is_none() && held.is_none())
        .and_then(|origin| not_saved_notice(rt, &ev.session_id, origin));
    // The Stop hook tells only a Claude Code conversation of an upload that didn't go through; a
    // Codex one is told here, when it next starts.
    let failure = failure_line(rt, &ev.session_id);
    let lines: Vec<String> = [notice.or(held).or(unsaved), failure]
        .into_iter()
        .flatten()
        .collect();
    if lines.is_empty() {
        return None;
    }
    Some(serde_json::json!({ "systemMessage": lines.join("\n") }))
}

/// One line for the person who resumes a conversation the folder holds back as its earlier
/// history: it is not uploaded, where it would go and who can read it there, and the two ways to
/// upload it, each of which uploads only this one, without asking again. Without it, a resume in
/// a folder that is on says nothing, which reads as being saved. Who can read it is the Hub's last
/// recorded answer, left out when there is none rather than guessed.
fn held_notice(held: &super::project::HeldEarlier, session: &str) -> String {
    let folder = crate::ui::tilde(&held.folder);
    let since = match &held.worktree {
        Some(worktree) => format!(
            "started in {} before agit covered it as a git worktree of {folder}",
            crate::ui::tilde(worktree)
        ),
        None => format!("is from before {folder} was on"),
    };
    let mut destination = held.repository.clone();
    if let Some(audience) = super::project::readers(
        &held.repository,
        held.visibility.as_deref(),
        held.org,
        held.members_read,
    ) {
        destination.push_str(&format!(" ({audience})"));
    }
    format!(
        "agit: this conversation {since}, so it is not uploaded. To upload it to {destination}: ask your agent to run `agit save`, or run `agit save {}` in {folder}.",
        session.chars().take(8).collect::<String>()
    )
}

/// One line for the person when the newest automatic upload of this conversation's branch didn't
/// go through, said once per upload, with a reason from a fixed set and nothing of the error
/// itself. It is read from the branch's own record: a slot shared by the folder's conversations
/// would let another conversation's upload stand in for this one's.
fn failure_line(runtime: &str, session: &str) -> Option<String> {
    let store = Store::at(crate::infra::config::store_root().ok()?);
    let link = link::get(&store, runtime, session).filter(Link::is_active)?;
    let repository = format!("{}/{}", link.owner?, link.agent?);
    let branch = link.branch?;
    let undone = super::upload_outcome::unreported(&repository, &branch)?;
    let folder = link.cwd.as_deref().map(std::path::Path::new);
    Some(upload_line(&repository, &branch, folder, undone))
}

/// The line for a conversation whose claim another session took over, as resume does when it
/// continues a branch in a new session: its turns here stay on this computer, and nothing
/// records them for the branch. `None` for any other conversation.
fn superseded_line(runtime: &str, session: &str) -> Option<String> {
    let store = Store::at(crate::infra::config::store_root().ok()?);
    // A conversation a merge archive retains is another matter, and says nothing here.
    let link = link::get(&store, runtime, session).filter(|link| link.merge_archive.is_none())?;
    let successor = link.superseded_by.as_deref()?;
    let successor = successor
        .split_once('/')
        .map_or(successor, |(_, id)| id)
        .chars()
        .take(8)
        .collect::<String>();
    let target = format!("{}/{}@{}", link.owner?, link.agent?, link.branch?);
    Some(format!(
        "agit: this conversation continues as another session ({successor}), so its turns here stay on this computer and aren't uploaded. To continue {target}: `agit resume {target}`."
    ))
}

/// The line that tells the person what kept the newest automatic upload of `repository@branch`
/// from going through, naming the command that goes on from it in full. A folder that keeps the
/// conversation here failed at nothing, so its line says what happened instead.
fn upload_line(
    repository: &str,
    branch: &str,
    folder: Option<&std::path::Path>,
    undone: super::upload_outcome::Undone,
) -> String {
    use super::project::{Reader, UploadFailure};
    use super::upload_outcome::Undone;
    let target = format!("{repository}@{branch}");
    let said = undone.describe_for(&target, Reader::Person, None);
    match undone {
        Undone::Failed(UploadFailure::FolderOff) => {
            let folder = folder.map_or_else(
                || "the folder it ran in".to_owned(),
                |folder| format!("the folder it ran in, {},", crate::ui::tilde(folder)),
            );
            format!(
                "agit: the turns of this conversation are saved on this computer and not uploaded: {}.",
                said.replacen("the folder it ran in", &folder, 1)
            )
        }
        Undone::Failed(_) | Undone::GaveUp(_) => {
            format!("agit: the last automatic upload to {repository} failed: {said}.")
        }
        Undone::Retrying(..) | Undone::Ended | Undone::Unrecorded => {
            format!("agit: the last automatic upload to {repository} didn't go through: {said}.")
        }
    }
}

/// How long a SessionStart waits for the Hub to confirm who can see the destination.
const UPLOAD_VISIBILITY_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The person learns that a conversation is uploaded every time it starts: fresh, cleared, forked
/// (a fork is a new conversation the project uploads on its own) or resumed, `agit resume`
/// included. Nothing else tells them, and the agent is told nothing. Both runtimes show a hook's
/// `systemMessage` to the person rather than to the agent.
fn announces_upload(runtime: &str, source: Source) -> bool {
    matches!(runtime, "claude-code" | "codex")
        && matches!(
            source,
            Source::Startup | Source::Resume | Source::Clear | Source::Fork
        )
}

/// One line naming the destination, who can see it, which folder's setting uploads it when that
/// is not the folder it started in, and how to stop the upload. The agent was told nothing, so
/// stopping is a command the person runs or asks their agent to run.
fn upload_notice(upload: &super::project::AutomaticUpload) -> String {
    let readers = super::project::readers(
        &upload.repository,
        upload.visibility.as_deref(),
        upload.org,
        upload.members_read,
    );
    let repository = &upload.repository;
    // Where turns upload by themselves, the line says who reads them, or how to find out. Where
    // `agit push` publishes them, that push names the visibility before anything goes up, so the
    // line says nothing when the Hub didn't.
    let audience = readers
        .clone()
        .unwrap_or_else(|| super::project::visibility_pointer(repository));
    let push_audience = readers
        .map(|readers| format!(" ({readers})"))
        .unwrap_or_default();
    let because = match &upload.worktree {
        Some((worktree, main)) => format!(
            ", because {} is a git worktree of {}",
            crate::ui::tilde(worktree),
            crate::ui::tilde(main)
        ),
        None => String::new(),
    };
    // A folder held for anything but its automatic upload being off, which the lines below
    // name, uploads nothing, whatever the sign-in: the notice says what holds it and, where
    // `agit on` can end it, that. A hold for sign-in when the saved sign-in still reads as current
    // is said by its reason, as the line below would promise an upload. Under another account
    // the project saves nothing either, so that notice doesn't say the conversation is saved.
    if let Some(held) = upload.held.as_ref().filter(|held| {
        !upload.upload_off && (held.code != "signed_out" || upload.sign_in == SignIn::Current)
    }) {
        return match held.code {
            "public_needs_consent" => format!(
                "agit: this conversation is saved on this computer; {repository} is public, and automatic upload into it waits until you switch it on: `agit on`{because}."
            ),
            "other_account" => format!(
                "agit: this conversation isn't saved or uploaded for {repository}, because {}{because}.",
                held_reason(held.code, repository)
            ),
            _ => format!(
                "agit: this conversation is saved on this computer, and it isn't uploaded because {}{because}.",
                held_reason(held.code, repository)
            ),
        };
    }
    // A signed-out notice says what signing in will do, so the turns held meanwhile do not reach
    // their audience by surprise when the person signs in. With automatic upload off, nothing goes
    // up at a turn's end, so the notice names the push that publishes instead.
    match (upload.sign_in, upload.upload_off) {
        (SignIn::Current, false) => format!(
            "agit: this conversation is uploaded to {repository} ({audience}) at the end of each turn{because}. Not this one? Run `agit project drop` (or ask your agent to run it) to stop recording it; `agit project undrop OWNER/REPO@BRANCH` brings it back, and a later `agit save` of the conversation saves it into a new branch instead."
        ),
        (SignIn::Current, true) => format!(
            "agit: this conversation is saved on this computer for {repository} at the end of each turn{because}. Automatic upload is off for it here, so nothing goes up by itself: `agit push {repository}` publishes it{push_audience}. Not this one? Run `agit project drop` (or ask your agent to run it) to stop recording it; `agit project undrop OWNER/REPO@BRANCH` brings it back, and a later `agit save` of the conversation saves it into a new branch instead."
        ),
        (SignIn::Expired, false) => format!(
            "agit: signed out. This conversation is still saved on this computer; after `agit login` its turns upload to {repository} ({audience}) as before{because}. Not this one? Run `agit project drop` (or ask your agent to run it) to stop recording it; `agit project undrop OWNER/REPO@BRANCH` brings it back, and a later `agit save` of the conversation saves it into a new branch instead."
        ),
        (SignIn::Expired, true) => format!(
            "agit: signed out. This conversation is still saved on this computer for {repository}{because}. Automatic upload is off for it here: after `agit login`, `agit push {repository}` publishes it{push_audience}. Not this one? Run `agit project drop` (or ask your agent to run it) to stop recording it; `agit project undrop OWNER/REPO@BRANCH` brings it back, and a later `agit save` of the conversation saves it into a new branch instead."
        ),
        (SignIn::Absent, false) => format!(
            "agit: not signed in, so this conversation is not saved for {repository} yet; after `agit login`, the next turn saves this whole conversation, earlier turns included, and uploads it to {repository} ({audience}){because}. Not this one? Run `agit project drop` (or ask your agent to run it) to stop recording it; `agit project undrop OWNER/REPO@BRANCH` brings it back, and a later `agit save` of the conversation saves it into a new branch instead."
        ),
        (SignIn::Absent, true) => format!(
            "agit: not signed in, so this conversation is not saved for {repository} yet; after `agit login`, the next turn saves this whole conversation on this computer, earlier turns included{because}. Automatic upload is off for it here, so `agit push {repository}` then publishes it{push_audience}. Not this one? Run `agit project drop` (or ask your agent to run it) to stop recording it; `agit project undrop OWNER/REPO@BRANCH` brings it back, and a later `agit save` of the conversation saves it into a new branch instead."
        ),
    }
}

/// What holds a folder's uploads, said in a conversation's start line by its class and the
/// repository alone. That line is hook output, which can land in the conversation's transcript
/// and be published with it, so it never names the account or the Hub that a hold's own text
/// names for the person's local surfaces.
fn held_reason(code: &str, repository: &str) -> String {
    match code {
        "other_account" => {
            "agit is signed in as another account than the one this folder uploads as".to_owned()
        }
        "signed_out" => "agit isn't signed in as the account this folder uploads as".to_owned(),
        "no_write_access" => format!("{repository} doesn't let this folder's account upload to it"),
        _ => "its uploads are held; `agit status` says why".to_owned(),
    }
}

/// The line for a conversation that starts in a folder set up for a repository but not saving
/// conversations by itself, said once per folder as [`super::project::unsaved_folder_line`] says
/// its own: not when agit saves it another way (it records into a branch), not in a folder the
/// person declined turning on or that was already told, and nowhere once `notice.unsaved` is
/// false. A folder that was turned off says nothing: the person said no there, and the overview
/// still says it is off. Only saving to AgentGit is missing; the runtime keeps its own transcript.
fn not_saved_notice(runtime: &str, session: &str, origin: &std::path::Path) -> Option<String> {
    if super::config::get("notice.unsaved").as_deref() == Some("false") {
        return None;
    }
    let origin = origin
        .canonicalize()
        .unwrap_or_else(|_| origin.to_path_buf());
    let super::project::Saving::LocalOnly { root, repository } = super::project::saving(&origin)
    else {
        return None;
    };
    let recorded = crate::domain::store::Store::open()
        .ok()
        .flatten()
        .and_then(|store| crate::domain::link::get(&store, runtime, session))
        .is_some_and(|link| link.branch.is_some());
    // Read before anything is written: a start in a folder already told leaves no file behind.
    if recorded
        || super::project::automatic_upload_offered(&root)
        || !super::project::claim_unsaved_notice(&root).ok()?
    {
        return None;
    }
    Some(format!(
        "agit: this conversation isn't being saved to {repository}: this folder is set up for it but doesn't save by itself. To save it, run `agit save` (or ask your agent to); `agit on` saves this folder's conversations from then on. Said once per folder; `agit config notice.unsaved false` stops it everywhere."
    ))
}

/// Write the binding into the harness's "session environment" file.
///
/// Only claude-code offers this mechanism (`CLAUDE_ENV_FILE`, one directory per session). codex has
/// no equivalent; [`super::context`] refuses a known stale supplied identity.
fn write_session_env(runtime: &str, session_id: &str, value: Option<&str>) {
    let Ok(path) = std::env::var("CLAUDE_ENV_FILE") else {
        return;
    };
    if path.is_empty() {
        return;
    }
    // **This file must belong to the session in the payload.**
    //
    // On a `/resume` switch inside the TUI, the SessionStart payload already carries the **new**
    // session's id, while `CLAUDE_ENV_FILE` still points at the directory of **the session
    // switched away from** (`session-env/<old id>/...`). Without the comparison, the new session's
    // binding lands in the old session's environment file — and whoever resumes that old session
    // next finds it calling itself another branch. That is the data corruption this whole
    // mechanism exists to prevent, only running the other way.
    //
    // A mismatch must not write another session's identity into this file. Ordinary commands
    // reject a known stale AGIT_SESSION and require an explicit target to continue.
    if !env_file_belongs_to(&path, session_id) {
        return;
    }
    let mut line = match value {
        Some(v) => format!("export AGIT_SESSION={}\n", sh_quote(v)),
        None => "unset AGIT_SESSION\n".to_string(),
    };
    // The conversation this file belongs to, for the front door's "this conversation": unlike the
    // runtime's own variable it is rewritten when the person clears or switches the session.
    line.push_str(&format!(
        "export {}={}\n",
        crate::infra::runtime_session::FRONT_DOOR_SESSION,
        sh_quote(&format!("{runtime}:{session_id}"))
    ));
    let _ = std::fs::write(path, line);
}

/// A `CLAUDE_ENV_FILE` path looks like `.../session-env/<session_id>/sessionstart-hook-<n>.sh`, so
/// the parent directory's name is the session it serves.
///
/// An unrecognized layout returns false (fail closed): writing the wrong session's environment is
/// far worse than not writing at all.
fn env_file_belongs_to(path: &str, session_id: &str) -> bool {
    std::path::Path::new(path)
        .parent()
        .and_then(|p| p.file_name())
        .map(|name| name == session_id)
        .unwrap_or(false)
}

/// Environment propagation requires a complete recorded claim. A missing namespace must not
/// become an implicit account selection for commands launched after this hook.
fn session_env_value(lk: &Link) -> Option<String> {
    let propagates = match lk.merge_archive.as_ref() {
        Some(role) => lk.is_archive_for(role, &lk.source, &lk.session_id),
        None => lk.is_active(),
    };
    if !propagates {
        return None;
    }
    let branch = lk.branch.as_deref()?;
    let slug = format!("{}/{}", lk.owner.as_deref()?, lk.agent.as_deref()?);
    let v = super::context::encode_session_env(&slug, branch);
    super::context::decode_session_env(&v).map(|_| v)
}

/// Close in single quotes, escaping embedded ones. The harness sources this line as a shell
/// fragment.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// ── settle (Stop) ─────────────────────────────────────────────────────

fn settle(runtime: Option<&str>, await_reply: bool) -> CmdResult {
    // The gate sits before reading the payload and opening the store: inside a process tree
    // delegated to the supervisor, the hook touches no local state at all — the branch moves only
    // within the supervisor's lease.
    if super::commit::delegated_settlement(true)?.is_some() {
        return Ok(ExitCode::Ok);
    }
    let settled = settle_inner(runtime, await_reply);
    super::upload_outcome::landed();
    match settled {
        Err(error)
            if error.is::<stop_input::Unavailable>()
                || error.is::<StopPreparationRequired>()
                || error.is::<super::commit::StopInputUnavailable>() =>
        {
            crate::ui::error(&error.to_string());
            Ok(ExitCode::Precondition)
        }
        Err(error) if super::commit::archive::is_failure(&error) => {
            crate::ui::error(&format!("{error:#}"));
            Ok(super::terminal_error_code(&error, ExitCode::Failure))
        }
        _ => Ok(ExitCode::Ok),
    }
}

/// Where the time of a runtime's last Stop hook is kept. A runtime that asks the person to trust
/// hooks first (Codex) runs none until they do, and nothing else tells AgentGit so.
pub(crate) fn stop_seen_path(runtime: &str) -> Option<std::path::PathBuf> {
    Some(
        crate::infra::config::agit_home()
            .ok()?
            .join("hooks-seen")
            .join(format!("{runtime}-stop")),
    )
}

fn settle_inner(runtime: Option<&str>, await_reply: bool) -> crate::Result<()> {
    let automatic_saving_off = super::config::get("commit.auto").as_deref() == Some("false");
    let payload = match stop_input::read() {
        Ok(payload) => payload,
        Err(_) if automatic_saving_off => return Ok(()),
        Err(error) => {
            super::commit::archive::require_hook_identity(false)?;
            return Err(error.into());
        }
    };
    if let Some(path) = runtime.and_then(stop_seen_path) {
        let _ = crate::infra::config::create_state_dir(path.parent().unwrap_or(&path))
            .and_then(|()| std::fs::write(&path, b""));
    }
    let event = payload
        .as_deref()
        .and_then(|payload| event_from(runtime, payload));
    let preparation = if !await_reply {
        prepare_stop(runtime, event.as_ref(), automatic_saving_off)?
    } else {
        StopPreparation::Inline
    };
    if preparation == StopPreparation::Inline
        && let Some(ev) = &event
    {
        take_out_memory_sections(runtime_of(runtime, ev.transcript_path.as_deref()), ev);
    }
    #[cfg(unix)]
    if let Some(ev) = &event
        && let Some(mode) = &ev.permission_mode
        && runtime_of(runtime, ev.transcript_path.as_deref()) == "claude-code"
    {
        crate::rc::native_claude::permission::report_mode(&ev.session_id, mode);
    }
    if automatic_saving_off {
        return Ok(());
    }
    let Some(ev) = event else {
        super::commit::archive::require_hook_identity(false)?;
        return Ok(());
    };
    let rt = runtime_of(runtime, ev.transcript_path.as_deref());
    if rt == "antigravity-cli"
        && let Some(recorded) = crate::adapter::antigravity_cli::recorded_workspace(&ev.session_id)
        && let Some(cwd) = ev.cwd.as_deref()
        && std::path::Path::new(cwd) != std::path::Path::new(&recorded)
        && matches!(std::path::Path::new(&recorded).try_exists(), Ok(false))
    {
        eprintln!(
            "agit: agy still lists the original folder for this conversation. Enabling the new folder does not move its recording. To record a new conversation here, start it in the enabled folder."
        );
    }
    // Claude Code shows a Stop hook's `systemMessage` to the person and does not continue the
    // turn for it; the detached settlement holds no pipe of the runtime and cannot say anything.
    let failure = (!await_reply && rt == "claude-code")
        .then(|| failure_line(rt, &ev.session_id))
        .flatten();
    // Its settlement may go on detached, so a turn that can't be saved for want of a sign-in is
    // told now, beside any upload failure, in the same message.
    let signed_out = (!await_reply && matches!(rt, "claude-code" | "workbuddy"))
        .then(|| {
            Store::open()
                .ok()
                .flatten()
                .and_then(|store| link::get(&store, rt, &ev.session_id))
                .and_then(|lk| super::commit::signed_out(&lk))
                .map(|line| format!("agit: {line}"))
        })
        .flatten();
    let failure = match (failure, signed_out) {
        (Some(failure), Some(line)) => Some(format!("{failure}\n{line}")),
        (failure, line) => failure.or(line),
    };
    // A turn in a conversation another session continues is no turn of the branch: it is said
    // at each turn's end, as nothing records it.
    let superseded = (!await_reply)
        .then(|| superseded_line(rt, &ev.session_id))
        .flatten();
    // A folder nothing saves says so once, at the first turn end that gets there before a start
    // did (a Codex whose start hook isn't trusted yet, say), to the person only.
    let unclaimed = super::context::from_session_env().is_none()
        && !Store::open()
            .ok()
            .flatten()
            .and_then(|store| link::get(&store, rt, &ev.session_id))
            .is_some_and(|lk| lk.branch.is_some());
    let unsaved = (!await_reply && matches!(rt, "claude-code" | "codex") && unclaimed)
        .then(|| {
            ev.cwd
                .as_deref()
                .map(std::path::Path::new)
                .and_then(super::project::unsaved_folder_line)
        })
        .flatten();
    // A Codex turn settles here, as the turn ends: whatever keeps it from being saved is told to
    // the person now, in the turn it concerns, beside the one-time line about a branch an older
    // agit linked it to.
    if failure.is_none() && rt == "codex" {
        let older = (!await_reply).then(|| older_line(&ev.session_id)).flatten();
        let settled = crate::ui::with_info_on_stderr(true, || {
            settle_event(runtime, await_reply, payload.as_deref(), ev, rt)
        });
        // An archive settlement's failure is the hook's own failure, reported as it exits.
        let refused = settled
            .as_ref()
            .err()
            .filter(|error| !super::commit::archive::is_failure(error))
            .map(|error| format!("agit: {error:#}"));
        let lines: Vec<String> = [superseded, older, refused, unsaved]
            .into_iter()
            .flatten()
            .collect();
        if !lines.is_empty() {
            println!(
                "{}",
                serde_json::json!({ "systemMessage": lines.join("\n") })
            );
        }
        return settled.map(|_| ());
    }
    let lines: Vec<String> = [failure, superseded, unsaved]
        .into_iter()
        .flatten()
        .collect();
    let failure = (!lines.is_empty()).then(|| lines.join("\n"));
    // A host that discards what agit prints keeps nobody informed: how its turn's settlement went
    // is kept on this computer instead, and a failure is told by the one line its extension
    // shows, when it shows one.
    let unseen = (!await_reply && super::settle_failures::output_discarded(rt))
        .then(|| (ev.session_id.clone(), ev.cwd.clone(), ev.shows_notice));
    if failure.is_none() && unseen.is_none() {
        let settled = settle_event(runtime, await_reply, payload.as_deref(), ev, rt);
        if !await_reply && let Some(line) = capture_recovery_line(rt, &settled) {
            if matches!(rt, "antigravity-cli" | "antigravity-ide") {
                eprintln!("{line}");
            } else {
                println!("{}", serde_json::json!({ "systemMessage": line }));
            }
        }
        return settled.map(|_| ());
    }
    // Claude Code reads the hook's whole stdout as that one response, so the settlement's own
    // notices go to stderr.
    let settled = crate::ui::with_info_on_stderr(true, || {
        settle_event(runtime, await_reply, payload.as_deref(), ev, rt)
    });
    let lines: Vec<_> = [failure, capture_recovery_line(rt, &settled)]
        .into_iter()
        .flatten()
        .collect();
    if !lines.is_empty() {
        if matches!(rt, "antigravity-cli" | "antigravity-ide") {
            eprintln!("{}", lines.join("\n"));
        } else {
            println!(
                "{}",
                serde_json::json!({ "systemMessage": lines.join("\n") })
            );
        }
    }
    if let Some((session, cwd, shown)) = unseen
        && !matches!(&settled, Ok(StopDisposition::Queued))
        && let Some(notice) = super::settle_failures::settled(
            rt,
            &session,
            cwd.as_deref().map(std::path::Path::new),
            settled.as_ref().map(|_| ()),
            shown,
        )
    {
        use std::io::Write as _;
        // The host may be gone by now; the settlement stands whether or not it reads the line.
        let _ = writeln!(
            std::io::stdout(),
            "{}",
            serde_json::json!({ "notice": notice })
        );
    }
    settled.map(|_| ())
}

#[derive(Debug, thiserror::Error)]
#[error(
    "automatic saving needs local storage preparation; this Stop was not queued; run `agit config --list` to prepare it, then `agit save` to save this turn"
)]
struct StopPreparationRequired;

/// Admission requires prepared storage even when the hook can already explain a refusal.
pub(super) fn require_stop_admission_ready() -> crate::Result<()> {
    if !super::migration::stop_admission_ready().unwrap_or(false) {
        return Err(StopPreparationRequired.into());
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopPreparation {
    Inline,
    ProjectWorker,
    DirectWorker,
}

/// Ordinary workers prepare compatible storage; Archive keeps its synchronous preparation.
fn prepare_stop(
    runtime: Option<&str>,
    event: Option<&Event>,
    saving_off: bool,
) -> crate::Result<StopPreparation> {
    let preparation = (|| -> crate::Result<StopPreparation> {
        let Some(event) = event else {
            return Ok(StopPreparation::Inline);
        };
        if saving_off || super::commit::archive::process_store()?.is_some() {
            return Ok(StopPreparation::Inline);
        }
        let rt = runtime_of(runtime, event.transcript_path.as_deref());
        let Some(store) = Store::open()? else {
            return Ok(StopPreparation::Inline);
        };
        let claim = super::commit::archive::native_link(
            &store,
            &crate::domain::merge_archive::RuntimeLinkKey {
                runtime: rt.into(),
                session_id: event.session_id.clone(),
            },
        )?;
        if claim
            .as_ref()
            .is_some_and(|claim| claim.merge_archive.is_some())
        {
            return Ok(StopPreparation::Inline);
        }
        let Some(origin) = session_origin(event) else {
            return Ok(StopPreparation::Inline);
        };
        if matches!(
            rt,
            "claude-code" | "codex" | "opencode" | "pi" | "antigravity-cli" | "antigravity-ide"
        ) && super::project::has_governing_project(std::path::Path::new(&origin))?
        {
            return Ok(StopPreparation::ProjectWorker);
        }
        Ok(
            if claim.is_some_and(|claim| claim.agent.is_some() && claim.branch.is_some()) {
                StopPreparation::DirectWorker
            } else {
                StopPreparation::Inline
            },
        )
    })()
    .map_err(|error| {
        if super::commit::archive::is_failure(&error) {
            error
        } else {
            error.context(StopPreparationRequired)
        }
    })?;
    if preparation != StopPreparation::Inline {
        return Ok(preparation);
    }
    super::migration::migrate_startup().map_err(|error| error.context(StopPreparationRequired))?;
    super::memory::sweep_once_per_version();
    super::project::recheck_claims(false);
    Ok(StopPreparation::Inline)
}

fn capture_recovery_line(
    runtime: &str,
    settled: &crate::Result<StopDisposition>,
) -> Option<String> {
    if super::settle_failures::output_discarded(runtime) {
        return None;
    }
    settled
        .as_ref()
        .err()
        .filter(|error| {
            error.is::<super::project::CaptureRecoveryRequired>()
                || error.is::<super::stop_requests::WorkerUnavailable>()
                || error.is::<super::stop_requests::AdmissionFailed>()
        })
        .map(|error| format!("agit: {error}"))
}

/// The line a Codex conversation an older agit linked to a held branch is told, the first time
/// one of its turns ends after the hold.
fn older_line(session_id: &str) -> Option<String> {
    let store = Store::open().ok().flatten()?;
    let _ = link::launch::record_holds(&store);
    let lk = link::get(&store, "codex", session_id)?;
    if !link::launch::older(&lk) {
        return None;
    }
    let slug = super::context::slug_of_link(&lk)?;
    let hold = link::launch::held(&store, &slug, lk.branch.as_deref()?)?;
    let told = crate::infra::config::agit_home()
        .ok()?
        .join("hooks-seen")
        .join(format!("codex-older-{session_id}"));
    if told.exists() {
        return None;
    }
    crate::infra::config::create_state_dir(told.parent()?).ok()?;
    std::fs::write(&told, b"").ok()?;
    Some(link::launch::explain(&hold))
}

enum StopDisposition {
    Complete,
    Queued,
}

fn settle_event(
    runtime: Option<&str>,
    await_reply: bool,
    payload: Option<&str>,
    ev: Event,
    rt: &'static str,
) -> crate::Result<StopDisposition> {
    let archive_store = super::commit::archive::process_store()?;
    if archive_store.is_none() && side_conversation(rt, &ev) {
        return Ok(StopDisposition::Complete);
    }
    if await_reply {
        super::upload_outcome::settling_from_environment(rt, &ev.session_id);
    }
    let (store, archive_required) = match archive_store {
        Some(store) => (store, true),
        None => (Store::open_or_init()?, false),
    };
    if rt == "codex" {
        let _ = link::launch::record_holds(&store);
        // The launch's own session, linked: its claim is retired, as at its start.
        if let (Some(id), Some((slug, branch))) = (launch_env(), super::context::from_session_env())
            && link::get(&store, rt, &ev.session_id).is_some_and(|link| {
                link.branch.as_ref() == Some(&branch)
                    && super::context::slug_of_link(&link).as_deref() == Some(slug.as_str())
            })
        {
            link::launch::retire(&store, rt, &id, &slug, &branch, &ev.session_id);
        }
    }
    // A Codex session holding no branch of its own, under another launch's variables: nothing of
    // it is recorded here.
    if !archive_required && foreign_launch_env(rt, Some(&store), &ev.session_id) {
        return Ok(StopDisposition::Complete);
    }
    // Archive settlement reports its failure to the hook's caller, so it never detaches.
    if !archive_required
        && rt == "claude-code"
        && let Some(transcript) = ev.transcript_path.as_deref().map(std::path::Path::new)
    {
        let prompt = ev.prompt_id.as_deref();
        if await_reply {
            wait_for_reply(transcript, prompt);
        } else if tail_awaits_reply(transcript, prompt)
            && concerns_settlement(&store, rt, &ev)
            && let Some(payload) = payload
            && spawn_awaiting_settlement(runtime, payload, (rt, &ev.session_id)).is_ok()
        {
            return Ok(StopDisposition::Complete);
        }
    }
    if !archive_required {
        match super::project::capture_stop(rt, &ev.session_id, session_origin(&ev).as_deref())? {
            super::project::StopCapture::Queued => return Ok(StopDisposition::Queued),
            super::project::StopCapture::Withheld => return Ok(StopDisposition::Complete),
            super::project::StopCapture::Unhandled => {}
        }
    }
    let Some(lk) = super::commit::archive::native_link(
        &store,
        &crate::domain::merge_archive::RuntimeLinkKey {
            runtime: rt.into(),
            session_id: ev.session_id,
        },
    )?
    else {
        if archive_required {
            return super::commit::archive::checked(Err(anyhow::anyhow!(
                "the selected Archive hook native Link is missing"
            )));
        }
        return Ok(StopDisposition::Complete);
    };
    // A save refused by its rules comes back as an exit status, after saying why. An archive
    // settlement answers for itself, as the hook exits. What a refusal says goes into the turn's
    // message, so no settlement error names a record's text or a value protection matched.
    let archive = lk.merge_archive.is_some();
    if !archive_required && !archive {
        return super::stop_requests::enqueue(&store, &lk).map(|queued| {
            if queued {
                StopDisposition::Queued
            } else {
                StopDisposition::Complete
            }
        });
    }
    let (code, said) = crate::ui::recording_errors(|| super::commit::settle_from_link(&store, lk));
    if code? != crate::ExitCode::Ok && !archive {
        return Err(super::settle_failures::NotSaved(
            said.first()
                .map_or("`agit status` shows why", String::as_str)
                .to_owned(),
        )
        .into());
    }
    Ok(StopDisposition::Complete)
}

/// How long a detached settlement waits for Claude Code to write the stopped turn's reply. Past
/// it, the turn settles with what the transcript holds rather than not at all.
const REPLY_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// How much of the transcript's end is read to judge whether the stopped turn is answered.
const REPLY_TAIL_BYTES: u64 = 1 << 20;

/// Whether the transcript's end holds conversation after its last completed turn, or does not yet
/// hold the prompt that opened the turn the Stop ended. A transcript not written yet awaits it too:
/// a one-turn `claude -p` creates its transcript only after the Stop hook runs, and that file is
/// also what says where the conversation started, so settling before it exists captures nothing.
///
/// Claude Code runs Stop hooks before its transcript writer flushes the turn's final reply. A
/// Stop that settled what it reads would leave the turn unsettled, and after the last turn before
/// `/exit` no later Stop comes to settle it. A session driven over stream-json input runs them
/// before it writes any of the turn: the file then ends at the previous turn, answered, and
/// settling it lands that turn while this one waits for a later Stop. The prompt record is looked
/// for in the read window only; a turn whose records outgrow the window goes to the detached
/// wait, which finds its prompt further back.
fn tail_awaits_reply(transcript: &std::path::Path, prompt: Option<&str>) -> bool {
    use std::io::{Read as _, Seek as _};
    let mut file = match std::fs::File::open(transcript) {
        Ok(file) => file,
        Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
    };
    let Ok(len) = file.metadata().map(|meta| meta.len()) else {
        return false;
    };
    let start = len.saturating_sub(REPLY_TAIL_BYTES);
    let mut tail = Vec::new();
    if file
        .seek(std::io::SeekFrom::Start(start))
        .and_then(|_| file.read_to_end(&mut tail))
        .is_err()
    {
        return false;
    }
    if let Some(prompt) = prompt
        && !holds(&tail, prompt_record(prompt).as_bytes())
    {
        return true;
    }
    let tail = String::from_utf8_lossy(&tail);
    // A window that starts inside the file and holds no completed turn may be cut through the
    // stopped turn's own record, which then parses as nothing; it cannot show the turn answered.
    (start > 0 && crate::adapter::claude_code::ended_turn_boundary(&tail).is_none())
        || crate::adapter::claude_code::awaits_reply(&tail)
}

/// Waits, within [`REPLY_WAIT`], until the transcript holds the Stop's prompt record and the
/// reply that answers it. The whole transcript is searched for the prompt once, then only what
/// is appended after; a prompt that never appears ends the wait at its bound, and the turn is
/// settled from what the transcript holds, as a Stop that reported no prompt would.
fn wait_for_reply(transcript: &std::path::Path, prompt: Option<&str>) {
    let deadline = std::time::Instant::now() + REPLY_WAIT;
    let record = prompt.map(prompt_record);
    let mut written = record.is_none();
    let mut searched = 0;
    loop {
        if let Some(record) = record.as_deref().filter(|_| !written) {
            (written, searched) = search_record(transcript, record.as_bytes(), searched);
        }
        if (written && !tail_awaits_reply(transcript, None))
            || std::time::Instant::now() >= deadline
        {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// How the record of the prompt `id` names it in a Claude Code transcript.
fn prompt_record(id: &str) -> String {
    format!("\"promptId\":\"{id}\"")
}

fn holds(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// Whether the transcript holds `record` past `from`, and how far it was searched, so the next
/// search starts there. A record that straddles `from` is still found.
fn search_record(transcript: &std::path::Path, record: &[u8], from: u64) -> (bool, u64) {
    use std::io::{Read as _, Seek as _};
    let Ok(mut file) = std::fs::File::open(transcript) else {
        return (false, from);
    };
    let overlap = record.len().saturating_sub(1);
    let start = from.saturating_sub(overlap as u64);
    if file.seek(std::io::SeekFrom::Start(start)).is_err() {
        return (false, from);
    }
    let mut end = start;
    let mut window = Vec::new();
    let mut chunk = vec![0; 1 << 20];
    loop {
        let read = match file.read(&mut chunk) {
            Ok(0) | Err(_) => return (false, end.max(from)),
            Ok(read) => read,
        };
        end += read as u64;
        window.extend_from_slice(&chunk[..read]);
        if holds(&window, record) {
            return (true, end);
        }
        window.drain(..window.len().saturating_sub(overlap));
    }
}

/// Whether a Stop could settle or capture this session. A session that is none of agit's
/// business starts no waiting process.
fn concerns_settlement(store: &Store, runtime: &str, ev: &Event) -> bool {
    link::get(store, runtime, &ev.session_id).is_some()
        || session_origin(ev)
            .and_then(|origin| std::path::Path::new(&origin).canonicalize().ok())
            .is_some_and(|origin| super::project::registration_scope(&origin))
}

/// Hands the Stop to a detached `agit hooks settle --await-reply` that holds no pipe of the
/// runtime, so the turn ends at once and the settlement outlives a runtime that exits. For a
/// runtime agit launched, the settlement of `conversation` (runtime and session) is marked first,
/// so the end of that runtime can tell the turn is still being saved.
fn spawn_awaiting_settlement(
    runtime: Option<&str>,
    payload: &str,
    conversation: (&str, &str),
) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut command = crate::infra::background::command(std::env::current_exe()?);
    command.args(["hooks", "settle", "--await-reply"]);
    if let Some(runtime) = runtime {
        command.args(["--runtime", runtime]);
    }
    let marker = super::upload_outcome::settling_marker(conversation.0, conversation.1);
    if marker.is_some() {
        command.env(super::upload_outcome::SETTLING_ENV, "1");
    }
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.spawn()?;
    let marked = marker
        .as_deref()
        .filter(|marker| super::upload_outcome::mark_settling(marker, child.id()));
    let written = child
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(payload.as_bytes()));
    if written.is_err() {
        // A child that read part of the payload settles nothing; this Stop settles inline.
        let _ = child.kill();
        if let Some(marker) = marked {
            super::upload_outcome::unmark(marker);
        }
    }
    written
}

#[cfg(test)]
mod tests {
    use super::{Decision, SignIn, Source, decide, with_session_title};
    use clap::Parser as _;

    /// A session's start catches up an upload with nothing new here while the Hub has moved on. Its
    /// refusal is told as that, not as an unnamed failure: the next turn here is refused as
    /// diverged, so a line promising that it tries again sends the person to wait for a turn that
    /// never uploads. A failure without a name promises no retry either, as nothing says that one
    /// would get through.
    #[test]
    fn a_refusal_the_next_turn_cannot_get_past_promises_no_retry() {
        use super::super::project::UploadFailure;
        use super::super::upload_outcome::Undone;
        use crate::domain::privacy_git::sessions::NOTHING_NEW;

        let refused = format!("remote branch work moved on (Hub tip abc), and {NOTHING_NEW}");
        let class = UploadFailure::reported(Some(4), &refused);
        assert_eq!(class, UploadFailure::Behind);
        let line = |undone| super::upload_line("alice/app", "work", None, undone);
        assert_eq!(
            line(Undone::Failed(class)),
            "agit: the last automatic upload to alice/app failed: this conversation also continued on another computer, so the Hub has turns this computer doesn't, and this computer has nothing new to upload; `agit push alice/app@work` shows how to go on."
        );
        assert_eq!(
            line(Undone::Failed(UploadFailure::Other)),
            "agit: the last automatic upload to alice/app failed: it could not be completed on this computer; `agit status` shows why, and `agit push alice/app@work --dry-run` checks it without sending anything."
        );
    }

    /// Once the runtime has exited, a bare `agit push` has no session to act on, so every turn-end
    /// line that sends the person to a push names its target in full. A folder that doesn't upload
    /// the conversation by itself failed at nothing: its line leads with what happened and names
    /// the folder and the push that uploads it. Whatever the push said is never in these lines:
    /// they go into the transcript, which is published.
    #[test]
    fn a_turn_end_line_names_the_push_that_goes_on_from_it() {
        use super::super::project::UploadFailure;
        use super::super::upload_outcome::Undone;
        use crate::commands::push::FOLDER_KEEPS_IT;

        let refused = format!(
            "`alice/app@work` {FOLDER_KEEPS_IT}; `agit push alice/app@work` uploads it if you want it there"
        );
        assert_eq!(
            UploadFailure::reported(Some(1), &refused),
            UploadFailure::FolderOff
        );
        assert_eq!(
            super::upload_line(
                "alice/app",
                "work",
                Some(std::path::Path::new("/w/parley")),
                Undone::Failed(UploadFailure::FolderOff)
            ),
            "agit: the turns of this conversation are saved on this computer and not uploaded: the folder it ran in, /w/parley, doesn't upload it by itself; `agit push alice/app@work` uploads it if you want it there."
        );
        let diverged = super::upload_line(
            "alice/app",
            "work",
            None,
            Undone::Failed(UploadFailure::Diverged),
        );
        assert!(
            diverged.contains("`agit push alice/app@work --keep-both` keeps both, and `agit push alice/app@work` shows how to merge them instead"),
            "{diverged}"
        );
        for class in [
            UploadFailure::TooLarge,
            UploadFailure::BuildsOnWithdrawn,
            UploadFailure::Withheld,
        ] {
            let said = super::upload_line("alice/app", "work", None, Undone::Failed(class));
            assert!(said.contains("`agit push alice/app@work`"), "{said}");
        }
    }

    /// A restored title rides beside a system message. Claude Code drops a hook response whose
    /// `hookSpecificOutput` lacks `hookEventName`, title and message together, so a session
    /// start that already said something (a session from before the folder was on) kept its
    /// placeholder title and lost its notice.
    #[test]
    fn a_restored_title_always_names_its_hook_event() {
        for response in [
            None,
            Some(serde_json::json!({"systemMessage": "agit: this conversation is from before"})),
            Some(serde_json::json!({"hookSpecificOutput": {"hookEventName": "SessionStart"}})),
        ] {
            let said = response.clone();
            let out = with_session_title(response, "Add a short note".into());
            assert_eq!(
                out["hookSpecificOutput"]["hookEventName"], "SessionStart",
                "{out}"
            );
            assert_eq!(
                out["hookSpecificOutput"]["sessionTitle"], "Add a short note",
                "{out}"
            );
            if let Some(message) = said.as_ref().and_then(|r| r["systemMessage"].as_str()) {
                assert_eq!(out["systemMessage"], message, "{out}");
            }
        }
    }

    /// The Stop hook reads only the transcript's end, so an unanswered record longer than that
    /// window (a pasted image, a large tool result) is cut where the read starts. A check that
    /// judged only the records it could parse would find none, settle at once, and leave the
    /// last turn before `/exit` unsettled. A Stop that arrives before the transcript exists waits
    /// for it the same way; a check that took a missing transcript for an answered turn would
    /// settle at once, find no start directory, and capture nothing.
    #[test]
    fn a_turn_its_transcript_does_not_hold_yet_awaits_its_reply() {
        use std::io::Write as _;
        let temp = tempfile::tempdir().unwrap();
        let transcript = temp.path().join("session.jsonl");
        assert!(super::tail_awaits_reply(&transcript, Some("prompt-1")));
        let text = "x".repeat(super::REPLY_TAIL_BYTES as usize);
        let prompt = serde_json::json!({"type":"user","message":{"role":"user","content":text}});
        std::fs::write(&transcript, format!("{prompt}\n")).unwrap();
        assert!(super::tail_awaits_reply(&transcript, None));

        let reply = serde_json::json!({"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":"done"}});
        std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap()
            .write_all(format!("{reply}\n").as_bytes())
            .unwrap();
        assert!(!super::tail_awaits_reply(&transcript, None));
    }

    /// Every form the harness runs must parse. A form that does not parse is
    /// `unexpected argument 'ingest'` + exit code 2 on every trigger, and hook failures are
    /// silent, so "register awaiting adoption" never works at all.
    #[test]
    fn every_installed_form_parses() {
        for argv in [
            vec!["agit", "hooks", "ingest"],
            vec!["agit", "hooks", "settle"],
            vec!["agit", "hooks"],
            vec!["agit", "hooks", "ingest", "--runtime", "codex"],
            vec!["agit", "hooks", "settle", "--runtime", "codex"],
            // An explicit session argument and the hook payload use the same relay entry point.
            vec![
                "agit",
                "hooks",
                "relay",
                "--session",
                "8e1d7c3a-4f0b-4a51-9a8e-2f6b1c0d9e47",
            ],
        ] {
            crate::commands::Cli::try_parse_from(&argv)
                .unwrap_or_else(|e| panic!("`{}` must parse: {e}", argv.join(" ")));
        }
        // An unknown action is rejected outright, never silently taken as ingest.
        assert!(crate::commands::Cli::try_parse_from(["agit", "hooks", "nope"]).is_err());
    }

    /// A session in an unbound directory that we did not start — not one byte is written.
    ///
    /// This pins the size of the store, not the hook's own latency: the store is traversed in full
    /// on the path of every command, and once it grows with the total number of sessions on this
    /// machine it never comes back down.
    #[test]
    fn a_session_that_is_none_of_our_business_is_not_recorded() {
        assert!(!super::concerns_us(false, false));
        // A bound directory: the user does agit work here.
        assert!(super::concerns_us(true, false));
        // A session we started ourselves, even in a directory that was never bound.
        assert!(super::concerns_us(false, true));
        assert!(super::concerns_us(true, true));
    }

    /// A project captures sessions started inside it, so the hook judges a session by the
    /// directory its transcript first records. An implementation that read the hook's `cwd`
    /// would hand a session that merely moved into the project to that project's repository, and
    /// one that fell back to the hook's `cwd` whenever the transcript records no directory would
    /// do the same for a later event.
    #[test]
    fn a_session_is_placed_by_the_directory_it_started_in() {
        let temp = tempfile::tempdir().unwrap();
        let transcript = temp.path().join("session.jsonl");
        std::fs::write(
            &transcript,
            concat!(
                r#"{"type":"summary","summary":"x"}"#,
                "\n",
                r#"{"type":"user","cwd":"/home/u"}"#,
                "\n",
                r#"{"type":"user","cwd":"/home/u/work/project"}"#,
                "\n"
            ),
        )
        .unwrap();
        let event = |transcript: &std::path::Path, source: &str| {
            super::parse_event(
                &serde_json::json!({
                    "session_id": "4faae39f-0000-4000-8000-000000000000",
                    "transcript_path": transcript,
                    "cwd": "/home/u/work/project",
                    "hook_event_name": "Stop",
                    "source": source,
                })
                .to_string(),
            )
            .unwrap()
        };
        assert_eq!(
            super::session_origin(&event(&transcript, "")).as_deref(),
            Some("/home/u")
        );
        let unwritten = temp.path().join("unwritten.jsonl");
        assert_eq!(super::session_origin(&event(&unwritten, "")), None);
        assert_eq!(
            super::session_origin(&event(&unwritten, "startup")).as_deref(),
            Some("/home/u/work/project")
        );
    }

    #[test]
    fn source_values_come_from_both_runtimes() {
        // These four values are common to claude-code and codex.
        assert_eq!(Source::parse(Some("startup")), Source::Startup);
        assert_eq!(Source::parse(Some("resume")), Source::Resume);
        assert_eq!(Source::parse(Some("clear")), Source::Clear);
        assert_eq!(Source::parse(Some("fork")), Source::Fork);
        assert_eq!(Source::parse(Some("compact")), Source::Compact);
        // An unseen value must not be guessed as startup — that would claim a branch.
        assert_eq!(Source::parse(Some("teleport")), Source::Other);
        assert_eq!(Source::parse(None), Source::Other);
    }

    /// Codex reports a temporary side conversation without a transcript and records a persistent
    /// one as attached to its main conversation; both are left alone. Keying on the `fork` source
    /// would also drop a fork opened as a conversation of its own, and treating every payload
    /// without a transcript as a side conversation would drop runtimes that never report one.
    #[test]
    fn only_codex_side_conversations_are_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        let rollout = |name: &str, payload: serde_json::Value| {
            let path = directory.path().join(name);
            let header = serde_json::json!({"type": "session_meta", "payload": payload});
            std::fs::write(&path, format!("{header}\n")).unwrap();
            path
        };
        let attached = rollout(
            "attached.jsonl",
            serde_json::json!({"id": "side", "forked_from_id": "main", "attached_thread": true}),
        );
        let forked = rollout(
            "forked.jsonl",
            serde_json::json!({"id": "fork", "forked_from_id": "main"}),
        );
        let event = |transcript: Option<&std::path::Path>| {
            super::parse_event(
                &serde_json::json!({"session_id": "s", "source": "fork", "transcript_path": transcript})
                    .to_string(),
            )
            .unwrap()
        };
        assert!(super::side_conversation("codex", &event(None)));
        assert!(super::side_conversation("codex", &event(Some(&attached))));
        assert!(!super::side_conversation("codex", &event(Some(&forked))));
        assert!(!super::side_conversation("workbuddy", &event(None)));
    }

    /// The parser accepts the fields emitted by Codex hooks and ignores event-specific additions.
    /// SessionStart and Stop carry different optional fields, so requiring their full objects to
    /// match would make settlement disappear when Codex adds metadata.
    #[test]
    fn live_codex_payload_shapes_parse_to_the_same_session() {
        let start = super::parse_event(
            r#"{
                "session_id":"01a062f9-e70d-78b1-b14e-c48fa1cea69b",
                "transcript_path":"/tmp/codex/sessions/rollout.jsonl",
                "cwd":"/tmp/work",
                "hook_event_name":"SessionStart",
                "model":"gpt-5.6-sol",
                "permission_mode":"bypassPermissions",
                "source":"startup"
            }"#,
        )
        .expect("SessionStart payload must parse");
        let stop = super::parse_event(
            r#"{
                "session_id":"01a062f9-e70d-78b1-b14e-c48fa1cea69b",
                "transcript_path":"/tmp/codex/sessions/rollout.jsonl",
                "cwd":"/tmp/work",
                "hook_event_name":"Stop",
                "last_assistant_message":"CODEX_HOOK_PROBE_OK",
                "model":"gpt-5.6-sol",
                "permission_mode":"bypassPermissions",
                "stop_hook_active":false,
                "turn_id":"01a062f9-e760-7362-b0c0-de319632e620"
            }"#,
        )
        .expect("Stop payload must parse");

        assert_eq!(start.session_id, stop.session_id);
        assert_eq!(start.cwd.as_deref(), Some("/tmp/work"));
        assert_eq!(stop.cwd.as_deref(), Some("/tmp/work"));
        assert_eq!(
            start.transcript_path.as_deref(),
            Some("/tmp/codex/sessions/rollout.jsonl")
        );
        assert_eq!(start.transcript_path, stop.transcript_path);
        assert_eq!(start.source, Source::Startup);
        assert_eq!(stop.source, Source::Other);
    }

    /// Mode changes cannot require a completed turn before owner messages have a relay.
    #[test]
    fn claude_session_start_starts_the_relay_in_every_mode() {
        let event = |hook: &str, mode: Option<&str>| {
            super::parse_event(
                &serde_json::json!({
                    "session_id": "8e1d7c3a-4f0b-4a51-9a8e-2f6b1c0d9e47",
                    "hook_event_name": hook,
                    "permission_mode": mode,
                })
                .to_string(),
            )
            .unwrap()
        };
        for mode in [
            None,
            Some("bypassPermissions"),
            Some("plan"),
            Some("default"),
        ] {
            assert!(super::starts_inbox_relay(
                None,
                &event("SessionStart", mode)
            ));
        }
        assert!(!super::starts_inbox_relay(
            None,
            &event("Stop", Some("bypassPermissions"))
        ));
        assert!(!super::starts_inbox_relay(
            Some("codex"),
            &event("SessionStart", None)
        ));
    }

    /// Claiming happens only on startup.
    ///
    /// On `/resume`, `AGIT_SESSION` names the session current **at launch**, while the id in the
    /// payload is the other session the user just switched to. Claiming here binds two sessions to
    /// the same branch — the data corruption this pins against.
    #[test]
    fn only_startup_claims_the_branch_from_the_environment() {
        assert_eq!(
            decide(Source::Startup, true, false, false),
            Decision::Claim,
            "a session we started ourselves is claimed"
        );
        for s in [Source::Resume, Source::Clear, Source::Fork] {
            assert_eq!(
                decide(s, true, false, false),
                Decision::Register,
                "{s:?}: AGIT_SESSION names another session, so only register"
            );
        }
    }

    /// A session that already has a binding is untouched, whatever the source.
    ///
    /// Both the fast and the slow path of `agit resume` write agent/branch into the link **before**
    /// launch, and SessionStart arrives right behind them with `source=resume`; overwriting here
    /// loses the materialization baseline the slow path has just recorded.
    #[test]
    fn an_already_bound_session_is_never_touched() {
        for s in [
            Source::Startup,
            Source::Resume,
            Source::Clear,
            Source::Fork,
            Source::Compact,
            Source::Other,
        ] {
            assert_eq!(decide(s, true, true, true), Decision::Nothing, "{s:?}");
        }
    }

    /// compact is not a session switch; it is the same session compacted.
    #[test]
    fn compact_changes_no_binding() {
        assert_eq!(
            decide(Source::Compact, true, false, false),
            Decision::Nothing
        );
        assert_eq!(
            decide(Source::Compact, false, false, false),
            Decision::Nothing
        );
    }

    /// A foreign session (no `AGIT_SESSION`) is registered once and not written again.
    #[test]
    fn a_foreign_session_is_registered_once() {
        assert_eq!(
            decide(Source::Startup, false, false, false),
            Decision::Register
        );
        assert_eq!(
            decide(Source::Startup, false, true, false),
            Decision::Nothing
        );
    }

    #[test]
    fn runtime_comes_from_the_transcript_path_when_not_told() {
        let cc = "/home/me/.claude/projects/x/abc.jsonl";
        let cx = "/home/me/.codex/sessions/2026/08/26/rollout-x.jsonl";
        assert_eq!(super::runtime_of(None, Some(cc)), "claude-code");
        assert_eq!(super::runtime_of(None, Some(cx)), "codex");
        // An explicit flag beats inference.
        assert_eq!(super::runtime_of(Some("codex"), Some(cc)), "codex");
        // With nothing to go on, fall back to the runtime that installs this hook into
        // settings.json.
        assert_eq!(super::runtime_of(None, None), "claude-code");
    }

    /// A session an earlier agit renamed gets Claude Code's own title back, or the label Claude
    /// Code lists it by when it never had one, and only that session: a title the user chose is
    /// never replaced, and Codex is never sent a title.
    #[test]
    fn only_an_agit_placeholder_gives_way_to_claude_codes_own_title() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = dir.path().join("SID.jsonl");
        let event = |runtime_title: &str, source: &str| {
            super::parse_event(
                &serde_json::json!({
                    "session_id": "SID",
                    "source": source,
                    "session_title": runtime_title,
                    "transcript_path": transcript,
                })
                .to_string(),
            )
            .unwrap()
        };
        std::fs::write(
            &transcript,
            [
                serde_json::json!({"type":"ai-title","aiTitle":"Fix the login page"}),
                serde_json::json!({"type":"custom-title","customTitle":"agit alice/app@work"}),
            ]
            .map(|record| format!("{record}\n"))
            .concat(),
        )
        .unwrap();
        for source in ["startup", "resume", "fork"] {
            assert_eq!(
                super::restored_title("claude-code", &event("agit alice/app@work", source))
                    .as_deref(),
                Some("Fix the login page"),
                "{source}"
            );
        }
        assert!(super::restored_title("claude-code", &event("Login page", "resume")).is_none());
        assert!(super::restored_title("codex", &event("agit: unnamed", "resume")).is_none());
        std::fs::write(
            &transcript,
            [
                serde_json::json!({"type":"custom-title","customTitle":"agit: unnamed"}),
                serde_json::json!({"type":"user","message":{"content":"Add a dark mode"}}),
            ]
            .map(|record| format!("{record}\n"))
            .concat(),
        )
        .unwrap();
        assert_eq!(
            super::restored_title("claude-code", &event("agit: unnamed", "resume")).as_deref(),
            Some("Add a dark mode")
        );
    }

    /// The person is told every time a conversation the folder uploads starts: new, cleared,
    /// forked or resumed, an uploading one included, since the agent is told nothing. Compacting
    /// continues the same start and is not announced again, and a runtime that shows no hook
    /// message gets none. The line names who can see the repository without guessing, every
    /// member of the organization when its base permission reads, and a stop the person can take
    /// without having told the agent anything.
    /// Signed out, it says that nothing is uploaded now and what `agit login` will then upload and
    /// to whom; a notice that still promised an upload would hide the stop, and one that left out
    /// the login would let the held turns reach their audience by surprise. A folder whose uploads
    /// are held for another reason than its automatic upload being off (a public repository not
    /// switched on, no write access) says the conversation is saved here and what holds the
    /// upload, and under another account that nothing is saved; never that it is uploaded. A
    /// notice that read only the folder's own switch would promise an upload the hold stops.
    #[test]
    fn an_automatic_upload_is_announced_at_every_start() {
        for runtime in ["claude-code", "codex"] {
            for source in [Source::Startup, Source::Clear, Source::Fork, Source::Resume] {
                assert!(super::announces_upload(runtime, source), "{source:?}");
            }
            assert!(!super::announces_upload(runtime, Source::Compact));
        }
        assert!(!super::announces_upload("workbuddy", Source::Startup));
        let signed = |sign_in, visibility: Option<&str>| {
            super::upload_notice(&crate::commands::project::AutomaticUpload {
                repository: "acme/widget".into(),
                visibility: visibility.map(str::to_owned),
                org: Some(true),
                members_read: Some(false),
                sign_in,
                upload_off: false,
                worktree: None,
                held: None,
            })
        };
        assert_eq!(
            signed(SignIn::Expired, Some("public")),
            "agit: signed out. This conversation is still saved on this computer; after `agit login` its turns upload to acme/widget (public: anyone can read it) as before. Not this one? Run `agit project drop` (or ask your agent to run it) to stop recording it; `agit project undrop OWNER/REPO@BRANCH` brings it back, and a later `agit save` of the conversation saves it into a new branch instead."
        );
        assert_eq!(
            signed(SignIn::Absent, Some("private")),
            "agit: not signed in, so this conversation is not saved for acme/widget yet; after `agit login`, the next turn saves this whole conversation, earlier turns included, and uploads it to acme/widget (private to acme: its owners and the people granted access can read it). Not this one? Run `agit project drop` (or ask your agent to run it) to stop recording it; `agit project undrop OWNER/REPO@BRANCH` brings it back, and a later `agit save` of the conversation saves it into a new branch instead."
        );
        let notice_reading = |visibility: Option<&str>, org: Option<bool>, members_read| {
            super::upload_notice(&crate::commands::project::AutomaticUpload {
                repository: "acme/widget".into(),
                visibility: visibility.map(str::to_owned),
                org,
                members_read,
                sign_in: SignIn::Current,
                upload_off: false,
                worktree: None,
                held: None,
            })
        };
        let notice =
            |visibility: Option<&str>, org: Option<bool>| notice_reading(visibility, org, None);
        assert!(
            notice_reading(Some("private"), Some(true), Some(true))
                .contains("(private to acme: every member of acme, and the people granted access, can read it)")
        );
        assert_eq!(
            notice_reading(Some("private"), Some(true), Some(false)),
            "agit: this conversation is uploaded to acme/widget (private to acme: its owners and the people granted access can read it) at the end of each turn. Not this one? Run `agit project drop` (or ask your agent to run it) to stop recording it; `agit project undrop OWNER/REPO@BRANCH` brings it back, and a later `agit save` of the conversation saves it into a new branch instead."
        );
        assert!(
            notice(Some("private"), Some(false))
                .contains("(private: only you and people you add can read it)")
        );
        // An owner the Hub didn't place, or an organization whose base permission it didn't say,
        // is said to be readable by the people with access to it, never fewer readers than there
        // are.
        assert!(
            notice(Some("private"), None)
                .contains("(private: the people with access to acme/widget can read it)")
        );
        assert!(
            notice(Some("private"), Some(true))
                .contains("(private to acme: the people with access to acme/widget can read it)")
        );
        assert!(notice(Some("public"), Some(true)).contains("(public: anyone can read it)"));
        // Without the Hub's answer, a line about turns that upload by themselves says how to find
        // out who reads them.
        assert!(notice(None, None).contains("(`agit repo info acme/widget` shows its visibility)"));
        // A conversation in a git worktree that an on folder covers is told which folder's
        // setting uploads it.
        let through = super::upload_notice(&crate::commands::project::AutomaticUpload {
            repository: "acme/widget".into(),
            visibility: Some("private".into()),
            org: Some(false),
            members_read: None,
            sign_in: SignIn::Current,
            upload_off: false,
            worktree: Some(("/w/widget-tree".into(), "/w/widget".into())),
            held: None,
        });
        assert!(
            through.contains(
                "at the end of each turn, because /w/widget-tree is a git worktree of /w/widget."
            ),
            "{through}"
        );
        // A held folder says what holds the upload, whatever the sign-in reads; with automatic
        // upload off, the line that names the push wins.
        let held = |code: &'static str, text: &str, sign_in, upload_off| {
            super::upload_notice(&crate::commands::project::AutomaticUpload {
                repository: "acme/widget".into(),
                visibility: Some("public".into()),
                org: Some(true),
                members_read: None,
                sign_in,
                upload_off,
                worktree: None,
                held: Some(crate::commands::project::Held {
                    code,
                    text: text.into(),
                    under: None,
                }),
            })
        };
        // Each hold's own text names the account and the Hub; the start line, which can be
        // published with the conversation, says the hold by its class alone.
        let denied = "acme/widget doesn't let ada upload to it on https://hub.example";
        let elsewhere = "this folder uploads as ada on https://hub.example, and agit is signed in as another account";
        assert_eq!(
            held("public_needs_consent", denied, SignIn::Current, false),
            "agit: this conversation is saved on this computer; acme/widget is public, and automatic upload into it waits until you switch it on: `agit on`."
        );
        assert_eq!(
            held("no_write_access", denied, SignIn::Current, false),
            "agit: this conversation is saved on this computer, and it isn't uploaded because acme/widget doesn't let this folder's account upload to it."
        );
        assert_eq!(
            held("other_account", elsewhere, SignIn::Absent, false),
            "agit: this conversation isn't saved or uploaded for acme/widget, because agit is signed in as another account than the one this folder uploads as."
        );
        for (code, text, sign_in) in [
            ("no_write_access", denied, SignIn::Current),
            ("other_account", elsewhere, SignIn::Absent),
            ("signed_out", denied, SignIn::Current),
        ] {
            let line = held(code, text, sign_in, false);
            assert!(
                !line.contains("ada") && !line.contains("hub.example"),
                "{line}"
            );
        }
        assert!(
            held("signed_out", denied, SignIn::Absent, false).starts_with("agit: not signed in")
        );
        assert!(
            held("push_auto_off", denied, SignIn::Current, true)
                .contains("`agit push acme/widget` publishes it")
        );
        for notice in [
            held("public_needs_consent", denied, SignIn::Current, false),
            held("no_write_access", denied, SignIn::Current, false),
            held("signed_out", denied, SignIn::Current, false),
            held("other_account", elsewhere, SignIn::Current, false),
        ] {
            assert!(!notice.contains("is uploaded to"), "{notice}");
        }
    }

    /// With automatic upload off for the repository, nothing goes up at a turn's end, so the start
    /// line says the conversation is saved on this computer and names the push that publishes it
    /// and who reads it there, in each sign-in state. A line that still said it uploads at each
    /// turn's end would have the person wait for an upload that never comes. Off, the Hub isn't
    /// asked, so only a recorded "public" names the readers; anything else is not confirmed.
    #[test]
    fn with_automatic_upload_off_the_start_names_the_push_instead_of_an_upload() {
        let off_reading = |visibility: Option<&str>, sign_in, worktree: Option<(&str, &str)>| {
            super::upload_notice(&crate::commands::project::AutomaticUpload {
                repository: "acme/widget".into(),
                visibility: visibility.map(str::to_owned),
                org: Some(false),
                members_read: None,
                sign_in,
                upload_off: true,
                worktree: worktree.map(|(tree, main)| (tree.into(), main.into())),
                held: None,
            })
        };
        let off = |sign_in, worktree| off_reading(None, sign_in, worktree);
        assert_eq!(
            off(SignIn::Current, None),
            "agit: this conversation is saved on this computer for acme/widget at the end of each turn. Automatic upload is off for it here, so nothing goes up by itself: `agit push acme/widget` publishes it. Not this one? Run `agit project drop` (or ask your agent to run it) to stop recording it; `agit project undrop OWNER/REPO@BRANCH` brings it back, and a later `agit save` of the conversation saves it into a new branch instead."
        );
        assert_eq!(
            off_reading(Some("public"), SignIn::Expired, None),
            "agit: signed out. This conversation is still saved on this computer for acme/widget. Automatic upload is off for it here: after `agit login`, `agit push acme/widget` publishes it (public: anyone can read it). Not this one? Run `agit project drop` (or ask your agent to run it) to stop recording it; `agit project undrop OWNER/REPO@BRANCH` brings it back, and a later `agit save` of the conversation saves it into a new branch instead."
        );
        assert_eq!(
            off(SignIn::Absent, None),
            "agit: not signed in, so this conversation is not saved for acme/widget yet; after `agit login`, the next turn saves this whole conversation on this computer, earlier turns included. Automatic upload is off for it here, so `agit push acme/widget` then publishes it. Not this one? Run `agit project drop` (or ask your agent to run it) to stop recording it; `agit project undrop OWNER/REPO@BRANCH` brings it back, and a later `agit save` of the conversation saves it into a new branch instead."
        );
        for sign_in in [SignIn::Current, SignIn::Expired, SignIn::Absent] {
            let line = off(sign_in, Some(("/w/widget-tree", "/w/widget")));
            assert!(
                line.contains(", because /w/widget-tree is a git worktree of /w/widget"),
                "{line}"
            );
            assert!(
                !line.contains("upload to") && !line.contains("uploads it"),
                "{line}"
            );
            assert!(!line.contains("uploaded to"), "{line}");
        }
    }

    /// A resumed conversation the folder holds back as earlier history tells the person it is not
    /// uploaded, where it would go and who reads it there in the upload notice's words, and how to
    /// upload it alone, from inside the conversation or from the folder. Without a recorded
    /// audience it names none rather than guess; a line that offered the upload without the
    /// audience it has would publish to readers the person never saw named.
    #[test]
    fn a_resumed_earlier_conversation_is_told_it_is_not_uploaded() {
        let held = |worktree: Option<&str>, visibility: Option<&str>| {
            super::held_notice(
                &crate::commands::project::HeldEarlier {
                    repository: "acme/widget".into(),
                    visibility: visibility.map(str::to_owned),
                    org: Some(true),
                    members_read: Some(true),
                    folder: "/w/widget".into(),
                    worktree: worktree.map(Into::into),
                },
                "3f2a9c1d-0000-4000-8000-000000000001",
            )
        };
        assert_eq!(
            held(None, Some("private")),
            "agit: this conversation is from before /w/widget was on, so it is not uploaded. To upload it to acme/widget (private to acme: every member of acme, and the people granted access, can read it): ask your agent to run `agit save`, or run `agit save 3f2a9c1d` in /w/widget."
        );
        assert_eq!(
            held(Some("/w/widget-tree"), None),
            "agit: this conversation started in /w/widget-tree before agit covered it as a git worktree of /w/widget, so it is not uploaded. To upload it to acme/widget: ask your agent to run `agit save`, or run `agit save 3f2a9c1d` in /w/widget."
        );
    }

    #[test]
    fn a_half_slug_is_never_written_to_the_session_env() {
        let mut lk = crate::domain::link::Link::new("claude-code", "S1", None);
        lk.branch = Some("refund-fix".into());
        lk.agent = Some("payments".into());
        assert!(super::session_env_value(&lk).is_none());
        lk.owner = Some("einsia".into());
        assert_eq!(
            super::session_env_value(&lk).as_deref(),
            Some("einsia/payments@refund-fix")
        );
        lk.superseded_by = Some("codex/replacement".into());
        assert!(super::session_env_value(&lk).is_none());
        let bare = crate::domain::link::Link::new("claude-code", "S2", None);
        assert!(super::session_env_value(&bare).is_none());
    }

    #[test]
    fn archive_environment_requires_its_exact_complete_role() {
        use crate::domain::merge_archive::MergeArchiveRole;
        let mut link = crate::domain::link::Link::new(
            "claude-code",
            "aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa",
            None,
        );
        link.owner = Some("alice".into());
        link.agent = Some("target".into());
        link.branch = Some("work".into());
        link.merge_archive = Some(MergeArchiveRole {
            generation: "019e8308-072a-739c-a75b-604d0848ba6f".into(),
            slug: "alice/target".into(),
            branch: "work".into(),
            origin_head: "a".repeat(40),
            logical_session: format!("agit-{}", "b".repeat(40)),
        });
        assert!(!link.is_active());
        assert_eq!(
            super::session_env_value(&link).as_deref(),
            Some("alice/target@work")
        );
        for change in [
            "superseded",
            "owner",
            "agent",
            "branch",
            "runtime",
            "native",
            "generation",
            "origin",
            "logical-session",
        ] {
            let mut invalid = link.clone();
            match change {
                "superseded" => invalid.superseded_by = Some("codex/other".into()),
                "owner" => invalid.owner = None,
                "agent" => invalid.agent = Some("other".into()),
                "branch" => invalid.branch = Some("other".into()),
                "runtime" => invalid.source = "unknown-runtime".into(),
                "native" => invalid.session_id.clear(),
                "generation" => invalid.merge_archive.as_mut().unwrap().generation.clear(),
                "origin" => invalid.merge_archive.as_mut().unwrap().origin_head = "z".repeat(40),
                "logical-session" => invalid
                    .merge_archive
                    .as_mut()
                    .unwrap()
                    .logical_session
                    .clear(),
                _ => unreachable!(),
            }
            assert!(super::session_env_value(&invalid).is_none(), "{change}");
        }
    }

    /// Only **this session's own** environment file is written.
    ///
    /// On `/resume` the payload already carries the new session's id, while `CLAUDE_ENV_FILE`
    /// still points at the directory of the session switched away from. Without the comparison,
    /// A's binding lands in B's environment file — resuming B next, it calls itself A's branch,
    /// exactly the corruption this mechanism exists to prevent.
    #[test]
    fn the_session_env_file_must_belong_to_this_session() {
        let base = "/h/.claude/session-env";
        assert!(super::env_file_belongs_to(
            &format!("{base}/SID-A/sessionstart-hook-2.sh"),
            "SID-A"
        ));
        // The real shape of /resume: the payload is A while the file is B's.
        assert!(!super::env_file_belongs_to(
            &format!("{base}/SID-B/sessionstart-hook-2.sh"),
            "SID-A"
        ));
        // An unrecognized layout is not written (fail closed).
        assert!(!super::env_file_belongs_to("SID-A", "SID-A"));
        assert!(!super::env_file_belongs_to("", "SID-A"));
    }

    /// The line written into the session environment must be valid shell, with quoting that holds.
    #[test]
    fn the_session_env_line_survives_shell_parsing() {
        let q = super::sh_quote("me/re'po@bra nch");
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("set -- {q}; printf '%s' \"$1\""))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "me/re'po@bra nch");
    }

    /// The shared `~/.gemini/config/hooks.json` command routes both CLI and IDE/2.0 payloads by
    /// their verified `transcriptPath` root regardless of whether the flag says `antigravity` or
    /// `antigravity-cli`, and disambiguates multi-root IDE workspaces via `cwd` while failing
    /// closed on paths outside Antigravity roots or unmatched multi-root `cwd`.
    #[test]
    fn antigravity_hooks_route_by_transcript_root_and_disambiguate_ide_workspaces() {
        const CHILD: &str = "AGIT_ANTIGRAVITY_HOOKS_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            const CLI_ID: &str = "11111111-1111-4111-8111-111111111111";
            const IDE_ID: &str = "22222222-2222-4222-8222-222222222222";
            let home = crate::infra::config::user_home().unwrap();
            let cli_tx = home
                .join(".gemini/antigravity-cli/brain")
                .join(CLI_ID)
                .join(".system_generated/logs/transcript.jsonl");
            let ide_tx = home
                .join(".gemini/antigravity/brain")
                .join(IDE_ID)
                .join(".system_generated/logs/transcript.jsonl");

            let cli_payload = serde_json::json!({
                "hookEventName": "Stop",
                "fullyIdle": true,
                "conversationId": CLI_ID,
                "transcriptPath": cli_tx,
                "workspacePaths": ["/ws/a"]
            })
            .to_string();
            let cli_ev = super::event_from(Some("antigravity"), &cli_payload).unwrap();
            assert_eq!(
                super::runtime_of(Some("antigravity"), cli_ev.transcript_path.as_deref()),
                "antigravity-cli"
            );

            let ide_payload = serde_json::json!({
                "hookEventName": "Stop",
                "fullyIdle": true,
                "conversationId": IDE_ID,
                "transcriptPath": ide_tx,
                "workspacePaths": ["/ws/a", "/ws/b"],
                "cwd": "/ws/b/sub"
            })
            .to_string();
            let ide_ev = super::event_from(Some("antigravity-cli"), &ide_payload).unwrap();
            assert_eq!(
                super::runtime_of(Some("antigravity-cli"), ide_ev.transcript_path.as_deref()),
                "antigravity-ide"
            );
            assert_eq!(ide_ev.cwd.as_deref(), Some("/ws/b"));

            let unmatched_ide = serde_json::json!({
                "hookEventName": "Stop",
                "fullyIdle": true,
                "conversationId": IDE_ID,
                "transcriptPath": ide_tx,
                "workspacePaths": ["/ws/a", "/ws/b"],
                "cwd": "/ws/outside"
            })
            .to_string();
            assert!(super::event_from(Some("antigravity"), &unmatched_ide).is_none());

            let escaped = serde_json::json!({
                "hookEventName": "Stop",
                "fullyIdle": true,
                "conversationId": IDE_ID,
                "transcriptPath": "/tmp/elsewhere/transcript.jsonl",
                "workspacePaths": ["/ws/a"]
            })
            .to_string();
            assert!(super::event_from(Some("antigravity"), &escaped).is_none());
            return;
        }

        let home = tempfile::tempdir().unwrap();
        for (root, id) in [
            (
                ".gemini/antigravity-cli",
                "11111111-1111-4111-8111-111111111111",
            ),
            (
                ".gemini/antigravity",
                "22222222-2222-4222-8222-222222222222",
            ),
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
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "commands::hooks::tests::antigravity_hooks_route_by_transcript_root_and_disambiguate_ide_workspaces",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
