//! `agit setup` — install every integration in one pass. Idempotent, and installs everything by
//! default except the project `AGENTS.md` section, which only `--agents-md` writes; without it
//! everything still works, at the manual pace.
//!
//! * `--hooks`: settle eligible turns automatically at turn end +
//!   `AGIT_SESSION` injection + registering a newly opened unadopted session inside a bound
//!   workspace as pending adoption. Discovery answers only "which ones exist". Claude Code,
//!   hook-capable Codex and WorkBuddy receive `agit hooks` commands in their hook settings, one
//!   entry per hook whatever path agit runs from; Hermes and OpenClaw receive their native
//!   lifecycle integration; OpenCode receives one plugin file, `opencode/plugin/agit.js` under
//!   `$XDG_CONFIG_HOME` or `~/.config`, that settles a conversation when it goes idle. Other
//!   runtimes keep using the instruction-injected `agit commit` discipline.
//! * `--skill`: install one entrypoint plus command references read on demand into each runtime's
//!   native Skill directory:
//!   - claude-code → `~/.claude/skills/agit/`
//!   - codex → `$CODEX_HOME/skills/agit/` (default `~/.codex/skills/agit/`)
//!   - opencode → `~/.config/opencode/skills/agit/`
//!   - cursor → `~/.cursor/skills/agit/`
//!   - hermes → `$HERMES_HOME/skills/agit/` (default `~/.hermes/skills/agit/`)
//!   - openclaw → `$OPENCLAW_STATE_DIR/skills/agit/` (default `~/.openclaw/skills/agit/`)
//!   - workbuddy → `skills/agit/` under its config directory (default `~/.workbuddy-ai/`)
//!     Every directory holds `SKILL.md`, `VERSION` and `references/commands/`; `--skill` does not
//!     expand the full manual into `AGENTS.md`. Use `--agents-md` for the short adoption rule.
//!     Installing it also removes an agit section from the home-level instruction files every
//!     conversation reads (`~/AGENTS.md`, `~/CLAUDE.md`, the Codex and OpenCode ones), where a
//!     setup run in the home folder once put it: there it reached conversations that have nothing
//!     to do with AgentGit.
//! * `--mcp`: register `agit mcp` (stdio MCP server: search/show/view/status/commit) into each
//!   runtime's native MCP configuration:
//!   - claude-code → `claude mcp add --scope user`, so every folder sees it; local copies the user
//!     entry fully replaces are removed (prints guidance instead of failing when it cannot install)
//!   - codex → `[mcp_servers.agit]` in `~/.codex/config.toml`
//!   - opencode → `mcp.agit` in `~/.config/opencode/opencode.json`
//!   - cursor → `mcpServers.agit` in `~/.cursor/mcp.json`
//!   - workbuddy → `mcpServers.agit` in its MCP file under the config directory
//!   - hermes → its native MCP configuration; OpenClaw needs none beside its lifecycle plugin
//! * `--agents-md`: append a marked, idempotent section to the `AGENTS.md` at the top of the current
//!   Git repository, and say where and what it is for. Outside a repository, or in the home
//!   folder, it writes nothing.
//! * `--completions <shell>`: shell completions.

use super::CmdResult;
use super::skill_bundle;
use crate::{ExitCode, ui};
pub(crate) mod claude_mcp;
#[cfg(unix)]
mod claude_relay;
mod codex_trust;
mod json_text;
mod legacy;
pub(crate) mod native;
pub mod presence;
pub(crate) mod skill_off;

pub(crate) use codex_trust::{CodexHooks, CodexHooksAnswer, codex_hooks};

use clap::Args as ClapArgs;
use std::borrow::Cow;
use std::path::{Path, PathBuf};

#[derive(ClapArgs)]
pub struct Args {
    /// Set up one runtime, e.g. claude-code, codex or agy (Antigravity CLI), even if not installed.
    /// By default, set up the runtimes installed on this computer.
    #[arg(long, value_name = "runtime")]
    pub runtime: Option<String>,
    /// Install for every runtime agit supports, installed or not, such as before the tools are
    /// installed.
    #[arg(long, conflicts_with = "runtime")]
    pub all: bool,
    /// Remove agit's Skill from `--runtime`'s runtime, or from every runtime, and keep it off:
    /// later setups and refreshes leave it out until `agit setup --skill --runtime <runtime>`.
    #[arg(
        long,
        conflicts_with_all = ["hooks", "skill", "installed_only", "mcp", "agents_md", "remove_agents_md", "completions", "auto_push", "all"]
    )]
    pub remove_skill: bool,
    /// Set up the runtimes installed here that carry neither agit's Skill nor its capture hooks
    /// and whose Skill was not turned off, and leave the rest alone. `agit upgrade` runs it, so a
    /// runtime installed after the last setup is set up; with no setup yet, or one the person
    /// declined, it sets nothing up.
    #[arg(
        long,
        hide = true,
        conflicts_with_all = ["runtime", "all", "hooks", "skill", "installed_only", "mcp", "agents_md", "remove_agents_md", "completions", "auto_push", "remove_skill"]
    )]
    pub new_runtimes: bool,
    #[arg(long)]
    pub hooks: bool,
    #[arg(long)]
    pub skill: bool,
    /// Refresh only what is already installed: existing native or legacy Skill installations
    /// with `--skill`; with `--hooks`, repair the existing hooks that name this agit in a form a
    /// shell does not run, and install none.
    #[arg(long, conflicts_with_all = ["mcp", "agents_md", "completions", "auto_push"])]
    pub installed_only: bool,
    #[arg(long)]
    pub mcp: bool,
    #[arg(long = "agents-md")]
    pub agents_md: bool,
    /// Remove agit's section from the `AGENTS.md` and `CLAUDE.md` of a folder (default: this
    /// one), and write nothing else.
    #[arg(
        long,
        value_name = "DIR",
        num_args = 0..=1,
        default_missing_value = ".",
        conflicts_with_all = ["hooks", "skill", "installed_only", "mcp", "agents_md", "completions", "auto_push"]
    )]
    pub remove_agents_md: Option<PathBuf>,
    #[arg(long, value_name = "shell", value_parser = ["bash", "zsh", "fish"])]
    pub completions: Option<String>,
    /// Set the user default for automatically publishing settled turns.
    #[arg(long, num_args = 0..=1, default_missing_value = "true", require_equals = true)]
    pub auto_push: Option<bool>,
}

impl Args {
    /// What `agit setup` with no flags installs.
    pub(crate) fn everything() -> Self {
        Self {
            runtime: None,
            all: false,
            remove_skill: false,
            new_runtimes: false,
            hooks: false,
            skill: false,
            installed_only: false,
            mcp: false,
            agents_md: false,
            remove_agents_md: None,
            completions: None,
            auto_push: None,
        }
    }
}

/// The observable result of one setup run.
///
/// `items` counts what was written and what was already current; `failures` counts what did not
/// persist. With any failure the command must not report "All set" and must not return success —
/// that matters more than reporting how much was written, because a partial write must leave the
/// legacy Skill in place.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SetupReport {
    items: usize,
    failures: usize,
    changed: usize,
}

impl SetupReport {
    fn item() -> Self {
        Self {
            items: 1,
            failures: 0,
            changed: 0,
        }
    }

    fn changed_item() -> Self {
        Self {
            changed: 1,
            ..Self::item()
        }
    }

    fn failure() -> Self {
        Self {
            items: 0,
            failures: 1,
            changed: 0,
        }
    }

    fn merge(&mut self, other: Self) {
        self.items += other.items;
        self.failures += other.failures;
        self.changed += other.changed;
    }

    fn succeeded(self) -> bool {
        self.failures == 0
    }
}

/// The runtimes one setup run writes for. An unknown name is rejected up in `run`, so whatever
/// reaches here is valid: these decide a bool only, and the error happens once, at the entry
/// point.
#[derive(Clone, Copy, Debug)]
enum Targets<'a> {
    /// Every runtime agit supports: `--all`, and the refreshes, which touch only what is there.
    Every,
    /// The runtimes installed on this computer: bare `agit setup`.
    Installed(&'a [&'static str]),
    /// What `--runtime` named: one runtime, installed or not, or `all`.
    Named(&'a str),
}

impl Targets<'_> {
    fn wants(self, runtime: &str) -> bool {
        match self {
            Targets::Every | Targets::Named("all") => true,
            Targets::Installed(installed) => installed.contains(&runtime),
            Targets::Named(named) => named == runtime,
        }
    }

    /// Whether the person named `runtime` itself, so a step it cannot take there is a failure,
    /// not a skip.
    fn named(self, runtime: &str) -> bool {
        matches!(self, Targets::Named(named) if named == runtime)
    }

    /// Whether `runtime` was asked for by name, alone or as `all`.
    fn explicit(self, runtime: &str) -> bool {
        matches!(self, Targets::Named(named) if named == runtime || named == "all")
    }
}

pub fn run(args: Args) -> CmdResult {
    // A hook repair answers `--json` with one value saying what it repaired, so its notices stay
    // off stdout.
    let data = args.completions.is_some() || (repairs_hooks(&args) && super::json::requested());
    ui::with_info_on_stderr(data, || run_setup(args))
}

fn repairs_hooks(args: &Args) -> bool {
    args.hooks && args.installed_only
}

fn run_setup(mut args: Args) -> CmdResult {
    if let Some(runtime) = args.runtime.as_deref()
        && let Ok(runtime) = crate::adapter::normalize(runtime)
    {
        args.runtime = Some(runtime.into());
    }
    // Reject an unknown runtime on the spot: silently installing nothing is the most expensive
    // class of configuration bug — the user believes the integration is in place and finds out
    // only at the next session.
    if let Some(rt) = args.runtime.as_deref()
        && rt != "all"
        && !crate::adapter::setup_runtimes().any(|id| id == rt)
    {
        ui::error(&format!(
            "unknown runtime `{rt}` (expected one of: {})",
            std::iter::once("all")
                .chain(crate::adapter::setup_runtimes())
                .collect::<Vec<_>>()
                .join(" / ")
        ));
        return Ok(ExitCode::Usage);
    }
    if args.installed_only && !args.skill && !args.hooks {
        ui::error("`--installed-only` refreshes `--skill` or `--hooks`; name one of them");
        return Ok(ExitCode::Usage);
    }
    if let Some(dir) = &args.remove_agents_md {
        return remove_agents_sections(dir);
    }
    if args.remove_skill {
        return remove_skill(match args.runtime.as_deref() {
            Some(runtime) => Targets::Named(runtime),
            None => Targets::Every,
        });
    }

    if args.completions.is_none() && !args.installed_only && !args.new_runtimes {
        if crate::telemetry::state::onboarding().is_err() {
            eprintln!("Usage statistics remain off because their settings could not be saved.");
        }
        crate::telemetry::activate(true);
    }

    // No flag = install everything (except completions — that one takes a shell argument).
    let all =
        !args.hooks && !args.skill && !args.mcp && !args.agents_md && args.completions.is_none();
    // The AGENTS.md section is a project's choice, so only `--agents-md` writes it: run from
    // wherever setup happens to start, it would land in an unrelated project or the home folder.
    let (mut hooks, mut skill, mut mcp, am) = (
        args.hooks || all,
        args.skill || all,
        args.mcp || all,
        args.agents_md,
    );
    // Bare setup writes only for the runtimes installed here, so it creates no configuration
    // folder for a tool the person does not have; what an earlier setup wrote stays. A refresh
    // touches only what is already there, so it looks at every runtime.
    let mut installed = presence::installed();
    if args.new_runtimes {
        // It follows a setup that happened: with none yet, or once the person declined it at the
        // setup notice, an upgrade sets nothing up, since upgrading agit is no answer to that.
        let off = skill_off::read();
        if !off.contains("opencode")
            && let Some(path) = native::opencode_plugin_path()
            && path.is_file()
        {
            let Some(exe) = durable_exe() else {
                return Ok(missing_executable(
                    Targets::Named("opencode"),
                    true,
                    false,
                    false,
                ));
            };
            if native::opencode_plugin_state(&path, exe) == native::OpencodePlugin::Older
                && !native::opencode_at(&path, exe).succeeded()
            {
                return Ok(ExitCode::Precondition);
            }
        }
        if presence::record().declined_at.is_some()
            || (off.is_empty() && !crate::adapter::setup_runtimes().any(runtime_set_up))
        {
            return Ok(ExitCode::Ok);
        }
        installed.retain(|id| !off.contains(*id) && !runtime_set_up(id));
        // Nothing new is no news: `agit upgrade` runs this on every upgrade.
        if installed.is_empty() {
            return Ok(ExitCode::Ok);
        }
    }
    let rt = match args.runtime.as_deref() {
        Some(runtime) => Targets::Named(runtime),
        None if args.all || args.installed_only => Targets::Every,
        None => Targets::Installed(&installed),
    };
    // Resolve before any installer runs: even a failed registration can remove old entries.
    let exe = if (hooks || mcp) && !matches!(rt, Targets::Installed([])) {
        let Some(exe) = durable_exe() else {
            return Ok(missing_executable(rt, hooks, mcp, repairs_hooks(&args)));
        };
        Some(exe)
    } else {
        None
    };

    // Team memory reaches a conversation on its command line. A team-memory section in a Claude
    // Code memory index would reach every conversation started in that folder, whatever its
    // repository, so every setup takes out any it finds.
    let cleaned = super::memory::take_out_every_section().cleaned;
    if cleaned > 0 && !super::json::requested() {
        ui::info(format!(
            "took agit's team-memory sections out of {cleaned} Claude Code memory index{}; each conversation is now told of its own repository's team memory when it starts",
            if cleaned == 1 { "" } else { "es" }
        ));
    }

    if let Some(value) = args.auto_push {
        super::config::apply("push.auto", Some(if value { "true" } else { "false" }))?;
    } else if all
        && !args.new_runtimes
        && !super::json::requested()
        && ui::prompt::can_ask()
        && !crate::telemetry::state::positive("AGIT_YES")
    {
        let current = crate::infra::config::auto_push_default()?;
        if let Some(value) = ui::prompt::confirm(
            "Automatically push settled turns by default? Each repository can override this",
            current,
        )? {
            super::config::apply("push.auto", Some(if value { "true" } else { "false" }))?;
        }
    }

    if matches!(rt, Targets::Installed([])) && (hooks || skill || mcp) {
        ui::info(format_args!(
            "No runtime agit sets up is installed on this computer, so nothing was written for one. Set up one with `agit setup --runtime <runtime>`, or every runtime agit supports with `agit setup --all`."
        ));
        // What the same request asks for outside the runtimes still happens.
        if !am && args.completions.is_none() {
            return Ok(ExitCode::Ok);
        }
        (hooks, skill, mcp) = (false, false, false);
    }
    let mut report = SetupReport::default();
    if let Some(exe) = exe.filter(|_| hooks) {
        if repairs_hooks(&args) {
            let repaired = repair_hooks(rt, exe);
            report.merge(repaired);
            if super::json::requested() {
                println!(
                    "{}",
                    serde_json::json!({"hook_files_repaired": repaired.changed})
                );
            }
        } else {
            report.merge(install_hooks(rt, exe));
        }
    }
    if skill {
        report.merge(install_skill(rt, args.installed_only));
        report.merge(remove_home_sections());
    }
    if let Some(exe) = exe.filter(|_| mcp) {
        report.merge(register_mcp(rt, exe));
    }
    if am {
        report.merge(append_agents_md());
    }
    if let Some(sh) = &args.completions {
        report.merge(print_completions(sh));
    }

    if report.failures > 0 {
        ui::error(&format!(
            "Setup incomplete: {} item(s) failed; run `agit doctor` to inspect the installation.",
            report.failures
        ));
        return Ok(ExitCode::Precondition);
    }
    if args.new_runtimes {
        // The upgrade that runs this says which runtimes it set up.
        presence::forget();
        println!("{}", presence::labels(&installed));
        return Ok(ExitCode::Ok);
    }
    if report.items > 0 {
        // A person who has now set agit up, or declined and then set it up, is past the notice.
        if (hooks || skill || mcp) && !args.installed_only {
            presence::forget();
        }
        ui::success(&format!(
            "All set ({} items). Idempotent: re-running writes nothing twice.",
            report.items
        ));
    } else {
        ui::info(format_args!("Nothing to install."));
    }
    // OpenCode loads the plugin from outside agit's own folders, so a caller reading JSON is told
    // where it is, as a person reads it in the lines above.
    if let Some(exe) = exe.filter(|_| hooks)
        && super::json::requested()
        && let Some(path) = native::opencode_plugin_path().filter(|path| {
            native::opencode_plugin_state(path, exe) == native::OpencodePlugin::Current
        })
    {
        println!("{}", serde_json::json!({"opencode_plugin": path}));
    }
    // The installer that ran this setup says the next steps itself, last.
    if all
        && !args.installed_only
        && !super::json::requested()
        && !ui::quiet()
        && std::env::var("AGIT_INSTALL_CHANNEL").as_deref() != Ok("create_agit")
    {
        println!();
        for line in next_steps(crate::infra::credentials::current_user().is_some()) {
            println!("{line}");
        }
    }
    Ok(ExitCode::Ok)
}

fn missing_executable(runtime: Targets<'_>, hooks: bool, mcp: bool, repair: bool) -> ExitCode {
    let reason = "No persistent agit executable found outside temporary and cache directories";
    ui::error(&format!(
        "{reason}. Hooks and MCP were left unchanged. Install agit with `npx -y create-agit@latest` and run `agit setup` again."
    ));
    if super::json::requested() {
        let mut files = Vec::new();
        let mut add = |id: &str, kind: &str, path: Option<PathBuf>| {
            if runtime.wants(id) {
                files.push(serde_json::json!({
                    "runtime": id, "kind": kind, "path": path,
                    "configured": false, "reason": reason
                }));
            }
        };
        if hooks {
            for (id, _, path, _) in hook_files() {
                add(id, "hooks", path);
            }
            for id in ["antigravity-cli", "antigravity-ide"] {
                add(id, "hooks", native::agy_hook_file());
            }
            if !repair {
                add("opencode", "hooks", native::opencode_plugin_path());
                add("pi", "hooks", native::pi_extension_path());
                add(
                    "openclaw",
                    "hooks",
                    crate::adapter::openclaw::home()
                        .ok()
                        .map(|h| h.join("openclaw.json")),
                );
                add("hermes", "hooks", None);
            }
        }
        if mcp {
            add("claude-code", "mcp", claude_mcp::config_path());
            add(
                "codex",
                "mcp",
                codex_home_path().map(|h| h.join("config.toml")),
            );
            add(
                "opencode",
                "mcp",
                home().map(|h| h.join(".config/opencode/opencode.json")),
            );
            add("cursor", "mcp", home().map(|h| h.join(".cursor/mcp.json")));
            add("workbuddy", "mcp", native::workbuddy_mcp_path());
            for id in ["antigravity-cli", "antigravity-ide"] {
                add(
                    id,
                    "mcp",
                    home().map(|h| h.join(".gemini/config/mcp_config.json")),
                );
            }
            add(
                "gemini-cli",
                "mcp",
                crate::adapter::gemini_cli::home()
                    .ok()
                    .map(|h| h.join("settings.json")),
            );
            add("hermes", "mcp", None);
        }
        let mut result = serde_json::json!({"files": files});
        if repair {
            result["hook_files_repaired"] = 0.into();
        }
        println!("{result}");
    }
    ExitCode::Precondition
}

/// What a person does after setup: sign in, turn a project folder on, and the quickstart. The
/// create-agit installer prints the same lines (npm/create-agit/bin.mjs); `agit on` is described
/// by what it uploads, where, and how to stop it.
pub(crate) fn next_steps(signed_in: bool) -> Vec<&'static str> {
    let mut lines = vec!["Next:"];
    if !signed_in {
        lines.push("  agit login   sign in to the Hub");
    }
    lines.push(
        "  agit on      in a project folder: each new conversation there uploads after each turn to a Hub repository it names first, and asks you before it starts; `agit off` stops it",
    );
    lines.push("  Quickstart:  https://agent-git.com/docs/quickstart/");
    lines
}

// ── hooks ─────────────────────────────────────────────────────────────

/// The hooks installed into settings.json: event → agit's argv (exe excluded).
///
/// argv rather than one whole command string, so a test can push the same data through clap. A
/// command agit cannot parse makes every SessionStart fail with exit code 2, and the harness
/// swallows that with no symptom at all. Nothing else proves that "the command written out parses
/// on its own", which is why this table exists.
const HOOKS: &[(&str, &[&str])] = &[
    ("SessionStart", &["hooks", "ingest"]),
    ("Stop", &["hooks", "settle"]),
];

/// The hooks installed into Gemini CLI's settings.json, under Gemini's own event names: its agent
/// loop ends with `AfterAgent`, and a session that ends between loops ends with `SessionEnd`.
const GEMINI_HOOKS: &[(&str, &[&str])] = &[
    ("SessionStart", &["hooks", "ingest"]),
    ("AfterAgent", &["hooks", "settle"]),
    ("SessionEnd", &["hooks", "settle"]),
];

/// Refresh the inbox hook for existing local Claude integrations during ordinary startup.
pub fn refresh_claude_relay() {
    #[cfg(unix)]
    claude_relay::refresh();
}

/// Hooks installed for Claude Code alone. A PermissionRequest
/// hook waits for an answer a person gives in shared control while the terminal's dialog stays
/// up beside it. Claude Code goes on when the terminal answers but leaves the hook running, so
/// the hook leaves once the daemon says the session moved past its ask; its timeout only bounds
/// how long a remote answer may still arrive. Claude Code passes user plugins over on its
/// classic events where an organization's security default is seated, so this ask reaches agit
/// only through settings.
#[cfg(unix)]
const CLAUDE_HOOKS: &[(&str, &[&str], HookOptions)] = &[
    (
        "PermissionRequest",
        &["hooks", "native-permission"],
        HookOptions::Timeout(86_400),
    ),
    ("SessionStart", &["hooks", "relay"], HookOptions::Async),
];
#[cfg(not(unix))]
const CLAUDE_HOOKS: &[(&str, &[&str], HookOptions)] = &[];

/// Async hook output becomes model context, so its descriptors are discarded by the shell.
const RELAY_OUTPUT: &str = " >/dev/null 2>&1";

#[derive(Clone, Copy)]
#[cfg_attr(not(unix), allow(dead_code))]
enum HookOptions {
    Default,
    Timeout(u64),
    Async,
}

impl HookOptions {
    fn apply(self, entry: &mut serde_json::Value) -> bool {
        match self {
            Self::Default => false,
            Self::Timeout(timeout) => {
                let changed = entry.get("timeout").and_then(|v| v.as_u64()) != Some(timeout);
                entry["timeout"] = timeout.into();
                changed
            }
            Self::Async => {
                let changed = entry.get("async").and_then(|v| v.as_bool()) != Some(true)
                    || entry.get("timeout").is_some();
                entry["async"] = true.into();
                entry.as_object_mut().unwrap().remove("timeout");
                changed
            }
        }
    }
}

/// Hooks agit no longer installs and must retire. **Matched by argv, without the exe path** —
/// once the install location moves (npm's `/usr/local/bin` ↔ `setup.sh`'s `~/.local/bin`),
/// matching on the whole command string retires nothing, and one Stop settles twice.
///
/// `commands/hooks.rs` carries the reason `hooks settle` replaces `commit --from-hook`: the latter
/// does not read stdin and can only locate the branch through a possibly stale `AGIT_SESSION`.
const RETIRED_HOOKS: &[(&str, &str)] = &[("Stop", "commit --from-hook")];

/// The command string of one hook. Every runtime that takes a hook as one string (Claude Code,
/// Codex, WorkBuddy) hands it to a shell, so the executable is written as one shell word.
fn hook_command(exe: &str, argv: &[&str], runtime: Option<&str>) -> String {
    let mut command = format!("{} {}", shell_word(exe), hook_arguments(argv, runtime));
    if argv == ["hooks", "relay"] && runtime.is_none() {
        command.push_str(RELAY_OUTPUT);
    }
    command
}

/// `exe` as one word of a shell command line. Left bare, a path with a space
/// (`~/Library/Application Support/…`, a Windows user folder with a space) is split there: the
/// shell looks for a program named by the part before the space, and the hook fails on every
/// event without anything showing the user why.
fn shell_word(exe: &str) -> Cow<'_, str> {
    shell_word_for(exe, cfg!(windows))
}

/// On Windows a backslash separates directories and the hook shell may be `cmd`, which knows
/// only double quotes; a Windows path cannot contain one. Elsewhere POSIX single quotes keep
/// every character, with `'\''` for a quote inside.
fn shell_word_for(exe: &str, windows: bool) -> Cow<'_, str> {
    let plain =
        |c: char| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c) || (windows && c == '\\');
    if !exe.is_empty() && exe.chars().all(plain) {
        Cow::Borrowed(exe)
    } else if windows {
        Cow::Owned(format!("\"{exe}\""))
    } else {
        Cow::Owned(format!("'{}'", exe.replace('\'', "'\\''")))
    }
}

/// The executable a hook command runs before `arguments`, read back from the forms
/// [`shell_word`] writes: one bare word, one double-quoted word, or one single-quoted word.
/// `None` for anything else, such as a chain, a wrapper or a path whose space splits it, which
/// is not one program a shell would run. A double-quoted word counts only when the shell reads
/// it as written: a `$` or a backtick expands inside double quotes, so a hook that chooses its
/// path at run time is the user's, and claiming it would replace their choice with ours.
fn hook_program<'a>(command: &'a str, arguments: &str) -> Option<Cow<'a, str>> {
    let command = command.trim();
    let command = if arguments == "hooks relay" {
        command.strip_suffix(RELAY_OUTPUT).unwrap_or(command)
    } else {
        command
    };
    let rest = command.strip_suffix(arguments)?;
    let word = rest.trim_end();
    // A real separator must sit between the executable and the arguments; otherwise a matching
    // tail like `.../notagit-commit --from-hook` counts too.
    if word.is_empty() || word.len() == rest.len() {
        return None;
    }
    if let Some(inner) = word.strip_prefix('"') {
        let inner = inner.strip_suffix('"')?;
        // A backslash before an ordinary character stays literal in double quotes, which keeps a
        // Windows path as written; before another backslash the shell drops one of the two.
        let literal = !inner.contains(['"', '$', '`']) && !inner.contains("\\\\");
        return literal.then_some(Cow::Borrowed(inner));
    }
    if word.starts_with('\'') {
        let mut value = String::new();
        let mut rest = word;
        loop {
            let body = rest.strip_prefix('\'')?;
            let end = body.find('\'')?;
            value.push_str(&body[..end]);
            rest = &body[end + 1..];
            if rest.is_empty() {
                return Some(Cow::Owned(value));
            }
            rest = rest.strip_prefix("\\'")?;
            value.push('\'');
            if rest.is_empty() {
                return Some(Cow::Owned(value));
            }
        }
    }
    (!word.contains(|c: char| c.is_whitespace() || c == '"' || c == '\''))
        .then_some(Cow::Borrowed(word))
}

/// What identifies one agit hook regardless of where the executable lives: the argument string
/// after the executable.
fn hook_arguments(argv: &[&str], runtime: Option<&str>) -> String {
    let mut arguments = argv.join(" ");
    if let Some(runtime) = runtime {
        arguments.push_str(&format!(" --runtime {runtime}"));
    }
    arguments
}

/// Runtime hook configuration. Each runtime-owned file is merged idempotently, so one hook is
/// never written twice, including when agit now runs from another executable path.
fn install_hooks(runtime: Targets<'_>, exe: &str) -> SetupReport {
    let mut report = SetupReport::default();
    let mut configured_files = false;

    if runtime.wants("claude-code") {
        match claude_settings() {
            Some(path) => {
                let installed = install_hook_file(&path, "Claude Code", exe, None, CLAUDE_HOOKS);
                configured_files |= installed.items > 0;
                report.merge(installed);
            }
            None => {
                ui::warning("cannot install Claude Code hooks: HOME is not set");
                report.merge(SetupReport::failure());
            }
        }
        #[cfg(unix)]
        report.merge(native::claude());
    }

    if runtime.wants("codex") {
        let explicit = runtime.explicit("codex");
        match codex_hooks_capability() {
            Some(capability) => match codex_home_path().map(|h| h.join("hooks.json")) {
                Some(path) => {
                    let installed = install_hook_file(&path, "Codex", exe, Some("codex"), &[]);
                    configured_files |= installed.items > 0;
                    report.merge(installed);
                    if installed.succeeded() {
                        ui::info(
                            "  Review and control AgentGit's Codex hooks in Codex's /hooks menu.",
                        );
                        if capability.enabled {
                            report_codex_review(installed.changed > 0);
                        } else {
                            ui::warning(
                                "Codex hooks are configured but its `hooks` feature is disabled",
                            );
                        }
                    }
                }
                None => {
                    ui::warning("cannot install Codex hooks: HOME and CODEX_HOME are not set");
                    report.merge(SetupReport::failure());
                }
            },
            None if explicit => {
                ui::warning("cannot install Codex hooks: this Codex does not report hook support");
                report.merge(SetupReport::failure());
            }
            None => ui::info(format_args!(
                "  {} Codex hooks unavailable; skipping",
                ui::dim("·")
            )),
        }
    }

    if runtime.wants("workbuddy") {
        match crate::adapter::workbuddy::home() {
            Ok(root) => {
                let installed = install_hook_file(
                    &root.join("settings.json"),
                    "WorkBuddy",
                    exe,
                    Some("workbuddy"),
                    &[],
                );
                configured_files |= installed.items > 0;
                report.merge(installed);
            }
            Err(_) => report.merge(SetupReport::failure()),
        }
    }
    // The user's own settings: Gemini does not run AfterAgent from a project's settings.
    if runtime.wants("gemini-cli") {
        match crate::adapter::gemini_cli::home() {
            Ok(root) => {
                let installed = install_hook_events(
                    &root.join("settings.json"),
                    "Gemini CLI",
                    exe,
                    Some("gemini-cli"),
                    GEMINI_HOOKS,
                    &[],
                );
                configured_files |= installed.items > 0;
                report.merge(installed);
            }
            Err(_) => report.merge(SetupReport::failure()),
        }
    }
    if runtime.wants("antigravity-cli") || runtime.wants("antigravity-ide") {
        report.merge(native::agy(exe, false));
    }
    for id in ["hermes", "openclaw"] {
        if runtime.wants(id)
            && (runtime.named(id)
                || crate::adapter::get(id).is_ok_and(|adapter| adapter.available()))
        {
            report.merge(if id == "hermes" {
                native::hermes(exe, "hooks")
            } else {
                native::openclaw(exe)
            });
        }
    }
    if runtime.wants("opencode")
        && (runtime.named("opencode")
            || crate::adapter::get("opencode").is_ok_and(|adapter| adapter.available()))
    {
        report.merge(native::opencode(exe));
    }
    if runtime.wants("pi")
        && (runtime.named("pi")
            || crate::adapter::get("pi").is_ok_and(|adapter| adapter.available()))
    {
        report.merge(native::pi(exe));
    }

    if configured_files {
        ui::info("  Inspect: open the hook entries in the files above.");
        ui::info(
            "  Pause this folder's automatic capture: agit off (explicitly linked sessions can still save locally).",
        );
        ui::info("  Stop automatic turn saving: agit config --global commit.auto false");
        ui::info(
            "  These controls leave hooks installed and do not undo queued work. To stop an invocation, disable/remove only that AgentGit hook entry in the runtime.",
        );
    }
    report
}

/// Codex runs a hook only once the person has approved its exact command, so after a change, or
/// while Codex still reports a hook as unapproved, setup says that nothing from Codex is saved
/// until then. Codex's own answer is preferred; a changed command always needs a new approval.
fn report_codex_review(changed: bool) {
    let cwd = std::env::current_dir().ok().or_else(home);
    match cwd
        .as_deref()
        .and_then(codex_hooks)
        .and_then(CodexHooksAnswer::listed)
    {
        Some(hooks) => {
            if let Some(problem) = hooks.problem() {
                ui::warning(&problem);
            }
        }
        None if changed => ui::warning(
            "Codex will ask you to review the AgentGit hooks when it next starts; nothing from Codex is saved until you approve them",
        ),
        None => {}
    }
}

fn claude_settings() -> Option<PathBuf> {
    crate::adapter::claude_code::projects_dir()
        .ok()
        .and_then(|projects| {
            projects
                .parent()
                .map(|profile| profile.join("settings.json"))
        })
}

/// The events of agit's own hooks that Claude Code's settings carry no agit entry for, or `None`
/// where Claude Code has no profile folder or its settings cannot be read as JSON.
pub(crate) fn claude_hooks_missing() -> Option<Vec<&'static str>> {
    let path = claude_settings()?;
    path.parent()?.symlink_metadata().ok()?;
    let settings: serde_json::Value = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).ok()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(_) => return None,
    };
    Some(hooks_missing(&settings))
}

/// The events of [`HOOKS`] with no agit entry in Claude Code's settings, whatever path the entry
/// names agit by. A retired hook is not one of them.
fn hooks_missing(settings: &serde_json::Value) -> Vec<&'static str> {
    HOOKS
        .iter()
        .filter(|(event, argv)| !carries_hook(settings, event, &hook_arguments(argv, None)))
        .map(|(event, _)| *event)
        .collect()
}

/// Whether a hook file's `event` holds an agit hook with `arguments`, whatever path names agit.
fn carries_hook(settings: &serde_json::Value, event: &str, arguments: &str) -> bool {
    settings["hooks"][event].as_array().is_some_and(|groups| {
        groups.iter().any(|group| {
            group["hooks"].as_array().is_some_and(|hooks| {
                hooks.iter().any(|hook| {
                    hook["command"]
                        .as_str()
                        .is_some_and(|command| is_our_hook(command, arguments))
                })
            })
        })
    })
}

/// `setup --hooks --installed-only`: repair, in each runtime's hook file, the agit hooks that name
/// `exe` in a form a shell does not run as that program, such as a path with a space written
/// bare. It runs unattended (the menu bar app runs it once per new agit), so it installs nothing,
/// touches no native integration, and leaves alone every hook that runs another program, even
/// another agit: pointing those at this one would replace a choice the person made.
fn repair_hooks(runtime: Targets<'_>, exe: &str) -> SetupReport {
    let mut report = SetupReport::default();
    if (runtime.wants("antigravity-cli") || runtime.wants("antigravity-ide"))
        && native::agy_installed()
    {
        report.merge(native::agy(exe, true));
    }
    for (id, label, path, runtime_flag) in hook_files() {
        if runtime.wants(id)
            && let Some(path) = path
        {
            report.merge(repair_hook_file(&path, label, exe, runtime_flag));
        }
    }
    report
}

/// A JSON hook file `agit setup --hooks` writes: runtime, label, path, and the runtime flag agit's
/// hook commands in that file carry.
type HookFile = (
    &'static str,
    &'static str,
    Option<PathBuf>,
    Option<&'static str>,
);

fn hook_files() -> [HookFile; 4] {
    [
        ("claude-code", "Claude Code", claude_settings(), None),
        (
            "codex",
            "Codex",
            codex_home_path().map(|home| home.join("hooks.json")),
            Some("codex"),
        ),
        (
            "workbuddy",
            "WorkBuddy",
            crate::adapter::workbuddy::home()
                .ok()
                .map(|root| root.join("settings.json")),
            Some("workbuddy"),
        ),
        (
            "gemini-cli",
            "Gemini CLI",
            crate::adapter::gemini_cli::home()
                .ok()
                .map(|root| root.join("settings.json")),
            Some("gemini-cli"),
        ),
    ]
}

/// The most of a hook file read to learn whether it carries agit's hooks. A larger file counts as
/// carrying none, which can only bring the not-set-up notice back, never silence it.
const HOOK_FILE_LIMIT: usize = 16 << 20;

/// Whether `agit setup --hooks` left agit's hooks for some runtime: an agit hook entry in one of
/// [`hook_files`], whatever path names agit, agit's hook in Hermes' configuration, or OpenClaw's
/// agit plugin directory. Hooks capture adopted sessions without the Skill, so such a computer is
/// set up. Only that yes or no is used; nothing read is kept.
pub(crate) fn hooks_installed() -> bool {
    crate::adapter::setup_runtimes().any(runtime_hooks_installed)
}

/// [`hooks_installed`] for one runtime: whether agit's capture hooks are in that runtime's own
/// configuration. A runtime agit writes no hooks for has none.
pub(crate) fn runtime_hooks_installed(runtime: &str) -> bool {
    match runtime {
        "antigravity-cli" | "antigravity-ide" => native::agy_installed(),
        "hermes" => crate::adapter::hermes::home().is_ok_and(|root| {
            crate::domain::storage::read_bytes_capped(&root.join("config.yaml"), HOOK_FILE_LIMIT)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .is_some_and(|text| hermes_carries_agit_hooks(&text))
        }),
        "openclaw" => crate::adapter::openclaw::home().is_ok_and(|root| {
            root.join("extensions/agit/openclaw.plugin.json")
                .symlink_metadata()
                .is_ok()
        }),
        _ => hook_files()
            .into_iter()
            .filter(|(id, _, _, _)| *id == runtime)
            .any(|(_, _, path, runtime_flag)| {
                path.is_some_and(|path| carries_agit_hooks(&path, runtime_flag))
            }),
    }
}

/// Whether `runtime` carries agit at all: its Skill, an older release's inline Skill, or agit's
/// capture hooks.
pub(crate) fn runtime_set_up(runtime: &str) -> bool {
    skill_path(runtime).is_some_and(|skill| skill.join("SKILL.md").symlink_metadata().is_ok())
        || legacy_skill_installed(runtime)
        || runtime_hooks_installed(runtime)
}

/// Whether Hermes' YAML configuration holds one of agit's hook commands, found by the arguments
/// agit's Hermes hooks carry. Hermes writes the file itself and may fold a long command over
/// several lines: a plain scalar breaks at a space, and a double-quoted one ends the line with an
/// escaped break and may start the next with an escaped space. The text is unfolded that way
/// before it is searched, so a folded command still counts. agit has no YAML parser, and a match
/// elsewhere in the file can only silence the not-set-up notice, never write anything.
fn hermes_carries_agit_hooks(text: &str) -> bool {
    let mut unfolded = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('\\', Some('\n' | '\r')) => {
                while chars.next_if(|next| next.is_whitespace()).is_some() {}
            }
            ('\\', Some(' ')) => {
                chars.next();
                unfolded.push(' ');
            }
            _ => unfolded.push(c),
        }
    }
    let words = unfolded.split_whitespace().collect::<Vec<_>>().join(" ");
    HOOKS
        .iter()
        .any(|(_, argv)| words.contains(&hook_arguments(argv, Some("hermes"))))
}

/// Whether the hook file at `path` holds one of agit's hooks carrying `runtime_flag`. A file that
/// cannot be read within [`HOOK_FILE_LIMIT`] or parsed holds none, and nothing about why, or about
/// what the file holds, reaches any output: these files can carry secrets, such as Claude Code's
/// `env` block.
fn carries_agit_hooks(path: &Path, runtime_flag: Option<&str>) -> bool {
    crate::domain::storage::read_bytes_capped(path, HOOK_FILE_LIMIT)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|settings| {
            HOOKS.iter().any(|(event, argv)| {
                carries_hook(&settings, event, &hook_arguments(argv, runtime_flag))
            })
        })
}

/// Repair one hook file in its own text: only the command strings of agit's hooks for `exe`
/// change, and every other byte stays as it was, so nothing the person or another tool wrote is
/// added, reordered, reformatted or removed. Parsing and writing the document back would sort its
/// keys and reflow it. The file as it was before the first repair is kept beside it.
fn repair_hook_file(
    path: &Path,
    label: &str,
    exe: &str,
    runtime_flag: Option<&str>,
) -> SetupReport {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return SetupReport::default();
        }
        Err(_) => {
            ui::warning(&format!(
                "cannot repair {label} hooks: failed to read {}",
                path.display()
            ));
            return SetupReport::failure();
        }
    };
    let Ok(mut expected) = serde_json::from_str::<serde_json::Value>(&text) else {
        ui::warning(&format!(
            "cannot repair {label} hooks: {} is not valid JSON",
            path.display()
        ));
        return SetupReport::failure();
    };
    let mut present = false;
    let mut rewrites: Vec<(String, String)> = Vec::new();
    for (event, argv) in HOOKS {
        let command = hook_command(exe, argv, runtime_flag);
        let arguments = hook_arguments(argv, runtime_flag);
        let bare = format!("{exe} {arguments}");
        let entries = expected
            .get_mut("hooks")
            .and_then(|hooks| hooks.get_mut(event))
            .and_then(|groups| groups.as_array_mut())
            .into_iter()
            .flatten()
            .filter_map(|group| group.get_mut("hooks").and_then(|list| list.as_array_mut()))
            .flatten()
            .filter(|entry| entry.get("type").and_then(|value| value.as_str()) == Some("command"));
        for entry in entries {
            let Some(current) = entry.get("command").and_then(|value| value.as_str()) else {
                continue;
            };
            let names_exe = current.trim() == bare
                || hook_program(current, &arguments).is_some_and(|program| program == exe);
            if !names_exe {
                continue;
            }
            present = true;
            if current != command {
                rewrites.push((current.to_owned(), command.clone()));
                entry["command"] = serde_json::Value::String(command.clone());
            }
        }
    }
    if rewrites.is_empty() {
        return if present {
            SetupReport::item()
        } else {
            SetupReport::default()
        };
    }
    let repaired = rewrite_command_values(&text, &rewrites);
    // The same text as the value of another `command` key is rewritten too; the document would
    // then differ from the one only agit's hooks changed in, and nothing is written.
    if serde_json::from_str::<serde_json::Value>(&repaired)
        .ok()
        .as_ref()
        != Some(&expected)
    {
        ui::warning(&format!(
            "cannot repair {label} hooks: {} uses the same command outside agit's hooks",
            path.display()
        ));
        return SetupReport::failure();
    }
    if keep_original(path, &text).is_err() {
        ui::warning(&format!(
            "cannot repair {label} hooks: failed to keep a copy of {}",
            path.display()
        ));
        return SetupReport::failure();
    }
    if std::fs::write(path, repaired).is_err() {
        ui::warning(&format!("failed to write {}", path.display()));
        return SetupReport::failure();
    }
    ui::info(format_args!(
        "  {} {label} hooks repaired → {}",
        ui::ok(ui::theme::symbols().check),
        ui::tilde(path)
    ));
    SetupReport::changed_item()
}

/// Keeps `text`, the hook file at `path` as read, beside it with `.agit-backup` added to the name,
/// before agit rewrites it. An existing copy is never replaced, so the copy is the file as it was
/// before agit first changed it and may predate later edits. Without the copy, a rewrite the person
/// did not expect has nothing to compare against.
fn keep_original(path: &Path, text: &str) -> std::io::Result<()> {
    keep_copy(path, text, ".agit-backup", true)
}

fn keep_copy(path: &Path, text: &str, suffix: &str, accept_existing: bool) -> std::io::Result<()> {
    let mut backup = path.as_os_str().to_owned();
    backup.push(suffix);
    let mut options = crate::infra::config::state_file_options();
    options.write(true).create_new(true);
    // The copy is for its owner only, and never more readable than the original: a hook file can
    // hold credentials in its environment block, and group bits copied onto a file whose group
    // differs from the original's would hand it to another group.
    #[cfg(unix)]
    if let Ok(metadata) = std::fs::metadata(path) {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        options.mode(metadata.permissions().mode() & 0o600);
    }
    match options
        .open(&backup)
        .and_then(|mut file| std::io::Write::write_all(&mut file, text.as_bytes()))
    {
        Err(error) if accept_existing && error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(())
        }
        kept => kept,
    }
}

/// `text` with each string that is the value of a `command` key and equals the left side of a
/// rewrite replaced by its right side; every other byte is copied as is. `text` must be valid
/// JSON, so outside strings it holds no quote, and the text between a key and its value is a
/// colon and whitespace.
fn rewrite_command_values(text: &str, rewrites: &[(String, String)]) -> String {
    let bytes = text.as_bytes();
    let mut strings = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'"' {
            index += 1;
            continue;
        }
        let start = index;
        index += 1;
        while index < bytes.len() && bytes[index] != b'"' {
            index += if bytes[index] == b'\\' { 2 } else { 1 };
        }
        index = (index + 1).min(bytes.len());
        strings.push(start..index);
    }
    let decode =
        |range: &std::ops::Range<usize>| serde_json::from_str::<String>(&text[range.clone()]).ok();
    let mut repaired = String::with_capacity(text.len());
    let mut copied = 0;
    for pair in strings.windows(2) {
        let (key, value) = (&pair[0], &pair[1]);
        if text[key.end..value.start].trim() != ":" || decode(key).as_deref() != Some("command") {
            continue;
        }
        let Some(current) = decode(value) else {
            continue;
        };
        let Some((_, replacement)) = rewrites.iter().find(|(old, _)| *old == current) else {
            continue;
        };
        repaired.push_str(&text[copied..value.start]);
        repaired.push_str(&serde_json::Value::String(replacement.clone()).to_string());
        copied = value.end;
    }
    repaired.push_str(&text[copied..]);
    repaired
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CodexHooksCapability {
    enabled: bool,
}

/// Whether the installed Codex reports its hooks feature as enabled.
pub(crate) fn codex_hooks_enabled() -> bool {
    codex_hooks_capability().is_some_and(|c| c.enabled)
}

/// Ask the installed Codex whether it knows the hooks feature. Presence is the compatibility
/// boundary; the version string is not, because downstream builds may add or remove capabilities
/// without sharing the release numbering of the public binary.
///
/// A Codex that doesn't answer within [`codex_trust::ANSWER_LIMIT`] is taken not to have it, as
/// one that can't be run is. It is asked from the folder agit runs in: Codex applies a trusted
/// project's own configuration there, which can turn the feature on or off for that project.
fn codex_hooks_capability() -> Option<CodexHooksCapability> {
    let exe = crate::adapter::which("codex")?;
    let mut command = std::process::Command::new(exe);
    command.args(["features", "list"]);
    if let Ok(folder) = std::env::current_dir() {
        command.current_dir(folder);
    }
    let listed = crate::adapter::probe::output(command, codex_trust::ANSWER_LIMIT, 1 << 20)?;
    parse_codex_hooks_capability(&String::from_utf8_lossy(&listed))
}

/// What the installed Codex says about its hooks feature in `folder`, asked within `limit`:
/// `Some(true)` when it is on, `Some(false)` when it is off or this Codex has none, and `None` when
/// Codex couldn't be asked in time. It is asked from `folder` itself, since Codex applies a trusted
/// project's own configuration there, and a listing that asked from one place would give that
/// place's answer for every folder. A listing runs often, so a Codex that hangs costs it no more
/// than `limit`.
pub(super) fn codex_hooks_enabled_within(
    folder: &std::path::Path,
    limit: std::time::Duration,
) -> Option<bool> {
    let exe = crate::adapter::which("codex")?;
    let mut command = std::process::Command::new(exe);
    command.args(["features", "list"]).current_dir(folder);
    let listed = crate::adapter::probe::output(command, limit, 1 << 20)?;
    Some(
        parse_codex_hooks_capability(&String::from_utf8_lossy(&listed))
            .is_some_and(|capability| capability.enabled),
    )
}

pub(crate) fn antigravity_runtimes() -> impl Iterator<Item = &'static str> {
    let cli = crate::adapter::get("agy").is_ok_and(|a| a.available());
    let ide = crate::adapter::antigravity_ide::any_root_exists();
    [
        cli.then_some("antigravity-cli"),
        ide.then_some("antigravity-ide"),
    ]
    .into_iter()
    .flatten()
}

/// Both surfaces share a hook group. Only refresh it once, and never opt in a
/// machine just because an Antigravity installation is visible.
pub(crate) fn antigravity_capture_runtime() -> Option<&'static str> {
    antigravity_runtimes().find(|id| runtime_hooks_installed(id))
}

/// The runtimes whose hooks can capture project sessions automatically. Codex counts only when
/// it reports an enabled hooks feature; a Codex that cannot does not take Claude Code capture
/// down with it, and its sessions remain available to manual project sync. OpenCode counts when
/// it is installed: binding sets it up with `--hooks`, which writes its plugin, and its
/// conversations then upload once the plugin ran for each of them.
pub(crate) fn project_hook_runtimes() -> crate::Result<Vec<&'static str>> {
    let mut runtimes = Vec::new();
    if crate::adapter::get("claude-code")?.available() {
        runtimes.push("claude-code");
    }
    if crate::adapter::get("codex")?.available() {
        if codex_hooks_capability().is_some_and(|c| c.enabled) {
            runtimes.push("codex");
        } else {
            ui::warning(
                "Codex does not report an enabled hooks feature; its sessions in this project are published by `agit project sync` instead of automatically",
            );
        }
    }
    if crate::adapter::get("opencode")?.available() {
        runtimes.push("opencode");
    }
    if crate::adapter::get("pi")?.available() {
        runtimes.push("pi");
    }
    runtimes.extend(antigravity_capture_runtime());
    if runtimes.is_empty() {
        let text = "no agent here can save its conversations by itself: install Claude Code, OpenCode or Pi, enable Codex hooks, or set up Antigravity hooks; `agit project sync` uploads by hand meanwhile";
        super::fix::refuse("no_capture_runtime", text, serde_json::json!({}));
        anyhow::bail!("{text}");
    }
    Ok(runtimes)
}

fn parse_codex_hooks_capability(output: &str) -> Option<CodexHooksCapability> {
    output.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != "hooks" {
            return None;
        }
        let enabled = fields.last()?.parse().ok()?;
        Some(CodexHooksCapability { enabled })
    })
}

/// Add agit's hooks to one runtime-owned JSON file without replacing malformed or non-object
/// user configuration. `runtime_flag` makes the payload parser independent of transcript paths.
/// The file is changed in its own text: only agit's hook entries and the groups and events that
/// hold them are written, and every other byte stays as it was. A change that cannot be placed
/// that way is refused rather than written as a whole document, which would sort the person's keys
/// and reflow their file. The file as it was before agit first changed it is kept beside it, and a
/// change that cannot keep it does not happen.
fn install_hook_file(
    path: &Path,
    label: &str,
    exe: &str,
    runtime_flag: Option<&str>,
    extra: &[(&str, &[&str], HookOptions)],
) -> SetupReport {
    install_hook_events(path, label, exe, runtime_flag, HOOKS, extra)
}

/// [`install_hook_file`] with the runtime's own `events` in place of [`HOOKS`]. Every other key of
/// the file is kept as it is, and the file keeps its permissions.
fn install_hook_events(
    path: &Path,
    label: &str,
    exe: &str,
    runtime_flag: Option<&str>,
    events: &[(&str, &[&str])],
    extra: &[(&str, &[&str], HookOptions)],
) -> SetupReport {
    let original = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => {
            ui::warning(&format!(
                "cannot install {label} hooks: failed to read {}",
                path.display()
            ));
            return SetupReport::failure();
        }
    };
    let mut doc = match original
        .as_deref()
        .map(serde_json::from_str::<serde_json::Value>)
    {
        None => serde_json::json!({}),
        Some(Ok(doc)) => doc,
        Some(Err(_)) => {
            ui::warning(&format!(
                "cannot install {label} hooks: {} is not valid JSON",
                path.display()
            ));
            return SetupReport::failure();
        }
    };
    let Some(root) = doc.as_object() else {
        ui::warning(&format!(
            "cannot install {label} hooks: {} must contain a JSON object",
            path.display()
        ));
        return SetupReport::failure();
    };
    let hooks = root.get("hooks");
    if hooks.is_some_and(|hooks| !hooks.is_object()) {
        ui::warning(&format!(
            "cannot install {label} hooks: `hooks` in {} must be an object",
            path.display()
        ));
        return SetupReport::failure();
    }

    for event in events
        .iter()
        .map(|(event, _)| *event)
        .chain(RETIRED_HOOKS.iter().map(|(event, _)| *event))
        .chain(extra.iter().map(|(event, _, _)| *event))
    {
        if hooks
            .and_then(|hooks| hooks.get(event))
            .is_some_and(|value| !value.is_array())
        {
            ui::warning(&format!(
                "cannot install {label} hooks: `{event}` in {} must be an array",
                path.display()
            ));
            return SetupReport::failure();
        }
    }

    let added = add_hooks(&mut doc, exe, runtime_flag, events, extra);
    let result = if added > 0 {
        ui::info(format_args!(
            "  Updating {label} hooks in {}",
            ui::tilde(path)
        ));
        let text = match &original {
            None => serde_json::to_string_pretty(&doc).unwrap(),
            Some(text) => {
                let Some(edited) = json_text::edit(text, &doc, |copy| {
                    add_hooks(copy, exe, runtime_flag, events, extra);
                }) else {
                    ui::warning(&format!(
                        "cannot install {label} hooks: {} cannot take them without rewriting the rest of it",
                        path.display()
                    ));
                    return SetupReport::failure();
                };
                if keep_original(path, text).is_err() {
                    ui::warning(&format!(
                        "cannot install {label} hooks: failed to keep a copy of {}",
                        path.display()
                    ));
                    return SetupReport::failure();
                }
                edited
            }
        };
        if write_append_overwrite(path, &text).is_err() {
            ui::warning(&format!("failed to write {}", path.display()));
            return SetupReport::failure();
        }
        ui::info(format_args!(
            "  {} {label} hooks updated in {}",
            ui::ok(ui::theme::symbols().check),
            ui::tilde(path)
        ));
        SetupReport::changed_item()
    } else {
        ui::info(format_args!(
            "  {} {label} hooks already configured in {}",
            ui::dim("·"),
            ui::tilde(path)
        ));
        SetupReport::item()
    };
    for (event, argv) in events
        .iter()
        .copied()
        .chain(extra.iter().map(|(event, argv, _)| (*event, *argv)))
    {
        let purpose = match argv {
            ["hooks", "ingest"] => "connect session state and show capture/upload notices",
            ["hooks", "settle"] => "save eligible turns; upload follows your settings",
            ["hooks", "native-permission"] => "relay remote-control permission requests",
            ["hooks", "relay"] => "receive remote-control messages",
            _ => "run the configured AgentGit integration",
        };
        ui::info(format_args!(
            "    {event}: {} — {purpose}",
            hook_arguments(argv, runtime_flag)
        ));
    }
    result
}

/// Retires the hooks agit no longer installs and puts in agit's current ones, in `doc`, an object
/// whose `hooks`, if present, is an object holding an array under each event agit uses. Returns
/// how many entries were added, rewritten or removed.
fn add_hooks(
    doc: &mut serde_json::Value,
    exe: &str,
    runtime_flag: Option<&str>,
    events: &[(&str, &[&str])],
    extra: &[(&str, &[&str], HookOptions)],
) -> usize {
    let hooks = doc
        .as_object_mut()
        .expect("the hook file holds an object")
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    let mut added = 0;
    for (event, argv) in RETIRED_HOOKS {
        added += retire_hook(hooks, event, argv);
    }
    let on_path = agit_on_path();
    for (event, argv) in events {
        added += upsert_hook(
            hooks,
            event,
            &hook_command(exe, argv, runtime_flag),
            &hook_arguments(argv, runtime_flag),
            HookOptions::Default,
            on_path.as_deref(),
        );
    }
    for (event, argv, options) in extra {
        added += upsert_hook(
            hooks,
            event,
            &hook_command(exe, argv, runtime_flag),
            &hook_arguments(argv, runtime_flag),
            *options,
            on_path.as_deref(),
        );
    }
    added
}

/// Retire a hook that is no longer used. Returns how many commands were removed.
///
/// Without this step, a machine that still carries the old command runs both on Stop: the old one
/// locates the branch through `AGIT_SESSION`, the new one through the payload, and after a session
/// switch the two point at different branches — one conversation settles into two histories,
/// which is harder to clean up than not settling at all.
///
/// # What is removed is the command, not the whole group
///
/// Under one event `settings.json` holds several **group**s, each with its own matcher and a
/// `hooks` array. The group agit writes holds a single command, so "delete the whole group" looks
/// right on the install-and-retire-your-own path — but as soon as the user folds agit's command
/// into their own group (or another tool merges `settings.json`), deleting the group takes **the
/// user's hook with it**, and does so silently.
///
/// So this removes only the matching entry from the `hooks` array; a group goes away with it only
/// once it has been emptied, leaving no idle shell behind in the file.
///
/// Matching is by **argv substring**, without the exe path: once the install location moves (npm's
/// `/usr/local/bin` ↔ `setup.sh`'s `~/.local/bin`), matching on the whole command string retires
/// nothing, and one Stop settles twice.
/// Whether this command is the one hook **we wrote ourselves**.
///
/// Retiring is a destructive write, so the test is narrow enough to admit only the shape
/// [`hook_command`] builds: an executable named `agit` followed by exactly this argument string.
///
/// Under a substring test, the user's own wrapper, our command spliced into a shell chain, even
/// another tool merely passing this text as an argument (`echo "commit --from-hook"`), all get
/// deleted **whole**. And a hook can only be deleted whole — there is no way to lift out just the
/// middle of it, so anything not recognized must be left alone.
///
/// When in doubt, keep it: a stale hook stays visible and the user can deal with it at the next
/// `agit setup`; deleting someone else's configuration is one of the hardest kinds of damage agit
/// can do on this machine to track down.
fn is_our_hook(command: &str, argv: &str) -> bool {
    // It must be a single word. In `some earlier command && /bin/agit commit --from-hook` ours
    // is one link of the chain, and deleting the entry takes the user's first half with it.
    let Some(exe) = hook_program(command, argv) else {
        return false;
    };
    let name = exe.rsplit(['/', '\\']).next().unwrap_or(&exe);
    matches!(name, "agit" | "agit.exe")
}

fn retire_hook(hooks: &mut serde_json::Value, event: &str, argv: &str) -> usize {
    let Some(arr) = hooks
        .as_object_mut()
        .expect("hooks must be an object")
        .get_mut(event)
        .and_then(|v| v.as_array_mut())
    else {
        return 0;
    };
    let mut removed = 0;
    for group in arr.iter_mut() {
        let Some(list) = group.get_mut("hooks").and_then(|v| v.as_array_mut()) else {
            continue;
        };
        let before = list.len();
        list.retain(|h| {
            !h.get("command")
                .and_then(|c| c.as_str())
                .is_some_and(|c| is_our_hook(c, argv))
        });
        removed += before - list.len();
    }
    // Drop only the groups that were emptied. Every other group stays unchanged, including the
    // ones nothing was removed from.
    arr.retain(|group| {
        group
            .get("hooks")
            .and_then(|v| v.as_array())
            .map(|l| !l.is_empty())
            .unwrap_or(true)
    });
    removed
}

/// Install one agit hook under an event, keeping exactly one entry for it. Returns how many
/// entries were added, rewritten or removed.
///
/// An entry is agit's own when it is this exact command, or when [`is_our_hook`] recognizes it
/// as an `agit` executable followed by `arguments`. Installs from different executable paths
/// (npm's global bin, `setup.sh`'s `~/.local/bin`, a package-runner cache) therefore land on the
/// same entry: the first one found is pointed at the current executable and the others are
/// removed. Keeping them would run the same hook once per stale path, concurrently, on every
/// event. Other entries, including ones that merely mention the arguments, are left untouched.
///
/// An entry whose executable is `on_path`, the `agit` a shell runs by name, also stays as it is
/// when setup runs from another copy of agit: Codex approves a hook by its exact command, and
/// pointing an approved hook at the copy that ran setup leaves it unapproved, saving nothing.
fn upsert_hook(
    hooks: &mut serde_json::Value,
    event: &str,
    cmd: &str,
    arguments: &str,
    options: HookOptions,
    on_path: Option<&Path>,
) -> usize {
    let arr = hooks
        .as_object_mut()
        .expect("hooks must be an object")
        .entry(event)
        .or_insert_with(|| serde_json::json!([]));
    let arr = arr.as_array_mut().expect("hook event must be an array");
    // The same executable joined bare: what this command was written as before its executable
    // was quoted. Its space split it, so it never ran; it is rewritten, not kept beside the new
    // one. Matching its exact text claims no entry another tool wrote.
    let unquoted = hook_program(cmd, arguments)
        .map(|exe| format!("{exe} {arguments}"))
        .filter(|unquoted| unquoted != cmd);
    let ours = |entry: &serde_json::Value| {
        entry.get("type").and_then(|value| value.as_str()) == Some("command")
            && entry
                .get("command")
                .and_then(|value| value.as_str())
                .is_some_and(|command| {
                    command == cmd
                        || is_our_hook(command, arguments)
                        || unquoted.as_deref() == Some(command.trim())
                })
    };
    let exact = |entry: &serde_json::Value| {
        entry
            .get("command")
            .and_then(|value| value.as_str())
            .is_some_and(|command| {
                command == cmd
                    || ((arguments != "hooks relay" || command.ends_with(RELAY_OUTPUT))
                        && hook_program(command, arguments).is_some_and(|exe| {
                            on_path.is_some_and(|on_path| Path::new(&*exe) == on_path)
                                || runs_this_agit(&exe)
                        }))
            })
    };
    // Prefer an entry that already carries the current command, so a settled file stays as is.
    let keep = arr
        .iter()
        .enumerate()
        .flat_map(|(group, value)| {
            value
                .get("hooks")
                .and_then(|entries| entries.as_array())
                .into_iter()
                .flatten()
                .enumerate()
                .filter(|(_, entry)| ours(entry))
                .map(move |(index, entry)| (group, index, exact(entry)))
        })
        .min_by_key(|(_, _, exact)| !exact)
        .map(|(group, index, _)| (group, index));
    let Some((keep_group, keep_index)) = keep else {
        let mut entry = serde_json::json!({"type": "command", "command": cmd});
        options.apply(&mut entry);
        arr.push(serde_json::json!({ "hooks": [entry] }));
        return 1;
    };
    let mut changed = 0;
    let mut emptied = Vec::new();
    for (group_index, group) in arr.iter_mut().enumerate() {
        let Some(entries) = group
            .get_mut("hooks")
            .and_then(|value| value.as_array_mut())
        else {
            continue;
        };
        let before = entries.len();
        let mut index = 0;
        entries.retain(|entry| {
            let kept = (group_index, index) == (keep_group, keep_index) || !ours(entry);
            index += 1;
            kept
        });
        changed += before - entries.len();
        if before > 0 && entries.is_empty() {
            emptied.push(group_index);
        }
    }
    let kept = arr[keep_group]["hooks"]
        .as_array_mut()
        .and_then(|entries| entries.iter_mut().find(|entry| ours(entry)))
        .expect("the kept hook entry remains in its group");
    if !exact(kept) {
        kept["command"] = serde_json::Value::String(cmd.to_owned());
        changed += 1;
    }
    changed += usize::from(options.apply(kept));
    // Only groups this call emptied go away; every other group stays as it was.
    let mut group_index = 0;
    arr.retain(|_| {
        let kept = !emptied.contains(&group_index);
        group_index += 1;
        kept
    });
    changed
}

// ── skill / instruction install ───────────────────────────────────────

/// The agit skill lands in each runtime's native Skill directory. Beyond how many files were
/// written, this also reports whether the install is complete.
fn install_skill(runtime: Targets<'_>, installed_only: bool) -> SetupReport {
    let mut report = SetupReport::default();
    let mut off = skill_off::read();
    for name in crate::adapter::setup_runtimes() {
        if !runtime.wants(name) {
            continue;
        }
        if name == "doubao-work"
            && !skill_path(name)
                .and_then(|path| path.parent().map(Path::to_path_buf))
                .is_some_and(|parent| parent.is_dir())
        {
            if runtime.named(name) {
                ui::warning(
                    "Doubao Work's Skill directory was not found. Open Doubao Work first, then retry setup.",
                );
                report.merge(SetupReport::failure());
            }
            continue;
        }
        if off.contains(name) {
            // Turned off by the person; only setting it up for this runtime by name turns it on.
            if installed_only || !runtime.named(name) {
                ui::info(format_args!(
                    "  {} agit's Skill is off for {name}; skipped",
                    ui::dim("·")
                ));
                continue;
            }
            off.remove(name);
            if let Err(error) = skill_off::write(&off) {
                ui::warning(&format!(
                    "cannot record that agit's Skill is on again for {name}: {error:#}"
                ));
                report.merge(SetupReport::failure());
                continue;
            }
        }
        let Some(dir) = skill_path(name) else {
            ui::warning(&format!("cannot install {name} Skill: HOME is not set"));
            report.merge(SetupReport::failure());
            continue;
        };
        if installed_only && !dir.exists() && !legacy_skill_installed(name) {
            continue;
        }
        let skill_report = install_skill_dir(&dir, name);
        report.merge(skill_report);
        // Older releases placed the full entrypoint in an AGENTS.md marker. Remove
        // only that self-owned block after the native Skill is present; user content
        // and the separate short --agents-md block are preserved. The closure is
        // deliberately gated on a complete bundle result so a failed install cannot
        // destroy the only working copy of the Skill.
        merge_legacy_cleanup(&mut report, skill_report, || {
            let mut cleanup = remove_legacy_inline_skill(name);
            // The home manual is a Cursor entrypoint; another runtime's bundle cannot replace it.
            if name == "cursor" {
                cleanup.merge(remove_legacy_home_skill());
            }
            cleanup
        });
    }
    report
}

/// `setup --remove-skill`: remove agit's Skill from each runtime `targets` names and keep it off.
/// Only the files of agit's bundle go, with the folders they leave empty, and the block an older
/// release wrote into an instruction file; files the person keeps beside them stay, and hooks and
/// MCP stay, since they are switches of their own.
fn remove_skill(targets: Targets<'_>) -> CmdResult {
    let mut off = skill_off::read();
    let mut failed = false;
    for name in crate::adapter::setup_runtimes() {
        if !targets.wants(name) {
            continue;
        }
        if let Some(dir) = skill_path(name)
            && let Err(error) = remove_skill_files(&dir)
        {
            ui::warning(&format!(
                "cannot remove agit's Skill from {}: {error}",
                dir.display()
            ));
            failed = true;
            continue;
        }
        if name == "opencode"
            && let Some(path) = native::opencode_plugin_path()
            && let Err(error) = native::remove_opencode(&path)
        {
            ui::warning(&format!(
                "cannot remove agit's OpenCode plugin {}: {error}",
                path.display()
            ));
            failed = true;
            continue;
        }
        if name == "pi"
            && let Some(path) = native::pi_extension_path()
            && let Err(error) = native::remove_pi(&path)
        {
            ui::warning(&format!(
                "cannot remove agit's Pi extension {}: {error}",
                path.display()
            ));
            failed = true;
            continue;
        }
        let mut legacy = remove_legacy_inline_skill(name);
        if name == "cursor" {
            legacy.merge(remove_legacy_home_skill());
        }
        if !legacy.succeeded() {
            failed = true;
            continue;
        }
        off.insert(name.to_owned());
        ui::info(format_args!(
            "agit's Skill is off for {name}; `agit setup --skill --runtime {name}` turns it back on"
        ));
    }
    skill_off::write(&off)?;
    Ok(if failed {
        ExitCode::Precondition
    } else {
        ExitCode::Ok
    })
}

/// Remove the files of agit's Skill bundle from `dir`, and then each of its folders that is left
/// empty.
fn remove_skill_files(dir: &Path) -> std::io::Result<()> {
    let refs = dir.join(skill_bundle::REFERENCES_DIR);
    let files = skill_bundle::SUBSKILLS
        .iter()
        .map(|(name, _)| refs.join(format!("{name}.md")))
        .chain([dir.join("SKILL.md"), dir.join(skill_bundle::VERSION_FILE)]);
    for file in files {
        match std::fs::remove_file(&file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    let mut folder = refs.as_path();
    while folder.starts_with(dir) {
        // A folder that still holds the person's files stays, and so do those above it.
        if std::fs::remove_dir(folder).is_err() {
            break;
        }
        match folder.parent() {
            Some(parent) => folder = parent,
            None => break,
        }
    }
    Ok(())
}

fn legacy_skill_installed(runtime: &str) -> bool {
    legacy_inline_skill_path(runtime).is_some_and(|path| legacy_inline_skill_exists(&path, runtime))
        || (runtime == "cursor" && legacy_home_skill_exists())
}

pub(crate) fn legacy_home_skill_path() -> Option<PathBuf> {
    home().map(|home| home.join("AGENTS.md"))
}

pub(crate) fn legacy_home_skill_exists() -> bool {
    legacy_home_skill_path().is_some_and(|path| {
        legacy_inline_skill_exists(&path, "codex") || legacy_inline_skill_exists(&path, "cursor")
    })
}

pub(crate) fn legacy_inline_skill_exists(path: &Path, runtime: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let (begin, end) = if runtime == "cursor" {
        (
            skill_bundle::CURSOR_BEGIN_MARKER,
            skill_bundle::CURSOR_END_MARKER,
        )
    } else {
        (skill_bundle::BEGIN_MARKER, skill_bundle::END_MARKER)
    };
    legacy::without_versioned_blocks(&text, begin, end).is_some()
}

fn remove_legacy_home_skill() -> SetupReport {
    let Some(path) = legacy_home_skill_path() else {
        return SetupReport::default();
    };
    let mut report = remove_marked_block_if_versioned(
        &path,
        skill_bundle::BEGIN_MARKER,
        skill_bundle::END_MARKER,
        "legacy home AGENTS.md skill",
    );
    report.merge(remove_marked_block_if_versioned(
        &path,
        skill_bundle::CURSOR_BEGIN_MARKER,
        skill_bundle::CURSOR_END_MARKER,
        "legacy home AGENTS.md skill",
    ));
    report
}

/// Resolve the native global Skill directory for a runtime.
pub(crate) fn skill_path(runtime: &str) -> Option<PathBuf> {
    (crate::adapter::registration(runtime)?.skill_dir?)().ok()
}

#[cfg(test)]
fn skill_path_for_home(home: &Path, runtime: &str) -> PathBuf {
    match runtime {
        "claude-code" => home.join(".claude/skills/agit"),
        "codex" => home.join(".codex/skills/agit"),
        "opencode" => home.join(".config/opencode/skills/agit"),
        "cursor" => home.join(".cursor/skills/agit"),
        _ => unreachable!("unknown runtime: {runtime}"),
    }
}

fn configured_codex_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn codex_home_for(home: Option<&Path>, configured: Option<&Path>) -> Option<PathBuf> {
    configured
        .filter(|path| !path.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| home.map(|path| path.join(".codex")))
}

fn codex_home_path() -> Option<PathBuf> {
    let configured = configured_codex_home();
    codex_home_for(home().as_deref(), configured.as_deref())
}

/// Path used by releases before native Skill directories were installed.
pub(crate) fn legacy_inline_skill_path(runtime: &str) -> Option<PathBuf> {
    let home = home()?;
    match runtime {
        // The old layout always used the default Codex home, even when a later
        // process sets CODEX_HOME for the native Skill location.
        "codex" => Some(home.join(".codex/AGENTS.md")),
        "opencode" => Some(home.join(".config/opencode/AGENTS.md")),
        "cursor" => std::env::current_dir()
            .ok()
            .map(|cwd| cwd.join("AGENTS.md")),
        _ => None,
    }
}

pub(crate) fn write_skill_bundle(dir: &Path) -> bool {
    install_skill_dir(dir, "archive").succeeded() && skill_bundle_complete(dir)
}

fn install_skill_dir(dir: &Path, runtime: &str) -> SetupReport {
    let mut report = SetupReport::default();
    report.merge(write_if_changed(
        &dir.join("SKILL.md"),
        skill_bundle::entrypoint(),
        &format!("skill {runtime} entrypoint"),
    ));
    report.merge(write_if_changed(
        &dir.join(skill_bundle::VERSION_FILE),
        &format!("{}\n", skill_bundle::version()),
        &format!("skill {runtime} version"),
    ));

    let refs = dir.join(skill_bundle::REFERENCES_DIR);
    let expected: std::collections::BTreeSet<&str> = skill_bundle::SUBSKILLS
        .iter()
        .map(|(name, _)| *name)
        .collect();
    for (name, body) in skill_bundle::SUBSKILLS {
        report.merge(write_if_changed(
            &refs.join(format!("{name}.md")),
            body,
            &format!("skill {runtime} reference {name}"),
        ));
    }

    // references/commands is a directory agit owns: stale `*.md` files are removed, while any
    // other file the user may keep alongside them is left untouched.
    match std::fs::read_dir(&refs) {
        Ok(entries) => {
            for entry in entries {
                let Ok(entry) = entry else {
                    ui::warning(&format!(
                        "failed to inspect skill references in {}",
                        refs.display()
                    ));
                    report.merge(SetupReport::failure());
                    continue;
                };
                let path = entry.path();
                let is_stale = path.extension().and_then(|x| x.to_str()) == Some("md")
                    && path
                        .file_stem()
                        .and_then(|x| x.to_str())
                        .is_some_and(|name| !expected.contains(name));
                if !is_stale {
                    continue;
                }
                match std::fs::remove_file(&path) {
                    Ok(()) => {
                        report.merge(SetupReport::changed_item());
                    }
                    Err(error) => {
                        ui::warning(&format!(
                            "failed to remove stale skill reference {}: {error}",
                            path.display()
                        ));
                        report.merge(SetupReport::failure());
                    }
                }
            }
        }
        Err(error) => {
            ui::warning(&format!(
                "failed to inspect skill references {}: {error}",
                refs.display()
            ));
            report.merge(SetupReport::failure());
        }
    }
    if report.succeeded() && !skill_bundle_complete(dir) {
        ui::warning(&format!(
            "skill {runtime} bundle verification failed: {}",
            dir.display()
        ));
        report.merge(SetupReport::failure());
    }
    if report.succeeded() {
        let status = if report.changed == 0 {
            "is up to date"
        } else {
            "updated"
        };
        ui::info(format_args!(
            "  {} skill {runtime} {status} → {}",
            ui::ok(ui::theme::symbols().check),
            ui::tilde(dir)
        ));
    }
    report
}

fn merge_legacy_cleanup(
    report: &mut SetupReport,
    skill_report: SetupReport,
    cleanup: impl FnOnce() -> SetupReport,
) {
    if skill_report.succeeded() {
        report.merge(cleanup());
    }
}

/// Verify every file owned by the native bundle before deleting any legacy copy.
fn skill_bundle_complete(dir: &Path) -> bool {
    if std::fs::read_to_string(dir.join("SKILL.md"))
        .ok()
        .as_deref()
        != Some(skill_bundle::entrypoint())
    {
        return false;
    }
    if std::fs::read_to_string(dir.join(skill_bundle::VERSION_FILE))
        .ok()
        .map(|version| version.trim().to_owned())
        .as_deref()
        != Some(skill_bundle::version())
    {
        return false;
    }
    let refs = dir.join(skill_bundle::REFERENCES_DIR);
    let expected: std::collections::BTreeSet<&str> = skill_bundle::SUBSKILLS
        .iter()
        .map(|(name, _)| *name)
        .collect();
    for (name, body) in skill_bundle::SUBSKILLS {
        if std::fs::read_to_string(refs.join(format!("{name}.md")))
            .ok()
            .as_deref()
            != Some(*body)
        {
            return false;
        }
    }
    let Ok(entries) = std::fs::read_dir(refs) else {
        return false;
    };
    entries.flatten().all(|entry| {
        let path = entry.path();
        path.extension().and_then(|x| x.to_str()) != Some("md")
            || path
                .file_stem()
                .and_then(|x| x.to_str())
                .is_some_and(|name| expected.contains(name))
    })
}

/// Remove a full, version-marked Skill block emitted by pre-native-layout releases.
/// The short integration block written by `--agents-md` has no skill-version marker,
/// so it is deliberately left alone.
fn remove_legacy_inline_skill(runtime: &str) -> SetupReport {
    let (path, begin, end, label) = match runtime {
        "codex" => {
            let Some(path) = legacy_inline_skill_path("codex") else {
                return SetupReport::default();
            };
            (
                path,
                skill_bundle::BEGIN_MARKER,
                skill_bundle::END_MARKER,
                "legacy codex AGENTS.md skill",
            )
        }
        "opencode" => {
            let Some(path) = legacy_inline_skill_path("opencode") else {
                return SetupReport::default();
            };
            (
                path,
                skill_bundle::BEGIN_MARKER,
                skill_bundle::END_MARKER,
                "legacy opencode AGENTS.md skill",
            )
        }
        "cursor" => {
            let Some(path) = legacy_inline_skill_path("cursor") else {
                return SetupReport::default();
            };
            (
                path,
                skill_bundle::CURSOR_BEGIN_MARKER,
                skill_bundle::CURSOR_END_MARKER,
                "legacy cursor AGENTS.md skill",
            )
        }
        _ => return SetupReport::default(),
    };
    remove_marked_block_if_versioned(&path, begin, end, label)
}

fn remove_marked_block_if_versioned(
    path: &Path,
    begin_marker: &str,
    end_marker: &str,
    label: &str,
) -> SetupReport {
    match legacy::remove(path, begin_marker, end_marker) {
        Ok(Some(backup)) => {
            ui::info(format_args!(
                "  {} {label} removed → {} (backup: {})",
                ui::ok(ui::theme::symbols().check),
                ui::tilde(path),
                ui::tilde(&backup)
            ));
            SetupReport::changed_item()
        }
        Ok(None) => SetupReport::default(),
        Err(error) => {
            ui::warning(&format!(
                "{label} removal failed: {}: {error}",
                path.display()
            ));
            SetupReport::failure()
        }
    }
}

// ── MCP registration ──────────────────────────────────────────────────

/// MCP registration writes each runtime's native configuration. All of it is idempotent, and a
/// failed configuration write propagates.
fn register_mcp(runtime: Targets<'_>, exe: &str) -> SetupReport {
    let mut report = SetupReport::default();

    if runtime.wants("claude-code") {
        report.merge(claude_mcp::register(exe));
    }

    if runtime.wants("codex") {
        if let Some(p) = codex_home_path().map(|h| h.join("config.toml")) {
            report.merge(upsert_codex_mcp(&p, exe));
        } else {
            ui::warning("cannot install Codex MCP: HOME and CODEX_HOME are not set");
            report.merge(SetupReport::failure());
        }
    }

    if runtime.wants("opencode") {
        if let Some(p) = home().map(|h| h.join(".config/opencode/opencode.json")) {
            report.merge(upsert_json_mcp(
                &p,
                "mcp",
                "agit",
                serde_json::json!({
                    "type": "local", "command": [exe, "mcp"], "enabled": true,
                }),
            ));
        } else {
            ui::warning("cannot install OpenCode MCP: HOME is not set");
            report.merge(SetupReport::failure());
        }
    }

    if runtime.wants("cursor") {
        if let Some(p) = home().map(|h| h.join(".cursor/mcp.json")) {
            report.merge(upsert_json_mcp(
                &p,
                "mcpServers",
                "agit",
                serde_json::json!({
                    "command": exe, "args": ["mcp"],
                }),
            ));
        } else {
            ui::warning("cannot install Cursor MCP: HOME is not set");
            report.merge(SetupReport::failure());
        }
    }

    if runtime.wants("workbuddy") {
        report.merge(native::workbuddy_mcp(exe));
    }
    if runtime.wants("gemini-cli") {
        report.merge(native::gemini_mcp(exe));
    }
    if runtime.wants("antigravity-cli") || runtime.wants("antigravity-ide") {
        report.merge(native::antigravity_mcp(exe));
    }
    if runtime.wants("hermes")
        && (runtime.named("hermes")
            || crate::adapter::get("hermes").is_ok_and(|adapter| adapter.available()))
    {
        report.merge(native::hermes(exe, "mcp"));
    }
    if runtime.named("openclaw") {
        ui::info(format_args!(
            "  OpenClaw uses the native lifecycle plugin and Skill; a stdio MCP registration is not required."
        ));
    }

    report
}

/// Registration is determined by parsed TOML keys, and executable paths remain literal strings.
/// An invalid namespace is user-owned configuration and cannot be repaired by replacing it.
fn upsert_codex_mcp(path: &Path, exe: &str) -> SetupReport {
    let label = path.display().to_string();
    let mut doc = match std::fs::read_to_string(path) {
        Ok(text) => match text.parse::<toml::Table>() {
            Ok(doc) => doc,
            Err(_) => {
                ui::warning(&format!(
                    "cannot install Codex MCP: {label} is not valid TOML"
                ));
                return SetupReport::failure();
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(_) => {
            ui::warning(&format!("cannot install Codex MCP: failed to read {label}"));
            return SetupReport::failure();
        }
    };
    let namespace = doc
        .entry("mcp_servers")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let Some(servers) = namespace.as_table_mut() else {
        ui::warning(&format!(
            "cannot install Codex MCP: `mcp_servers` in {label} must be a table"
        ));
        return SetupReport::failure();
    };
    if let Some(existing) = servers.get("agit") {
        if !existing.is_table() {
            ui::warning(&format!(
                "cannot install Codex MCP: `mcp_servers.agit` in {label} must be a table"
            ));
            return SetupReport::failure();
        }
        ui::info(format_args!(
            "  {} mcp({}) already in place",
            ui::dim("·"),
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
        return SetupReport::item();
    }
    servers.insert(
        "agit".into(),
        toml::Value::Table(toml::Table::from_iter([
            ("command".into(), toml::Value::String(exe.into())),
            (
                "args".into(),
                toml::Value::Array(vec![toml::Value::String("mcp".into())]),
            ),
        ])),
    );
    let rendered = match toml::to_string_pretty(&doc) {
        Ok(rendered) => rendered,
        Err(_) => {
            ui::warning(&format!(
                "cannot serialize Codex MCP configuration for {label}"
            ));
            return SetupReport::failure();
        }
    };
    if write_append_overwrite(path, &rendered).is_err() {
        ui::warning(&format!("failed to write {label}"));
        return SetupReport::failure();
    }
    ui::info(format_args!(
        "  {} mcp → {}",
        ui::ok(ui::theme::symbols().check),
        ui::tilde(path)
    ));
    SetupReport::item()
}

/// Upsert one MCP entry into a JSON config: <root_key>.<name> = entry.
/// An entry that already carries the name counts as registered (contents are not compared — an
/// upgrade that changes the path edits in place, and comparing contents only yields false
/// positives). An empty or whitespace-only placeholder file starts from an empty JSON object;
/// any non-empty malformed content is refused so user configuration is never overwritten.
fn upsert_json_mcp(
    path: &Path,
    root_key: &str,
    name: &str,
    entry: serde_json::Value,
) -> SetupReport {
    let label = path.display().to_string();
    let mut doc = match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => serde_json::json!({}),
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(doc) => doc,
            Err(_) => {
                ui::warning(&format!("cannot install MCP: {label} is not valid JSON"));
                return SetupReport::failure();
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(_) => {
            ui::warning(&format!("cannot install MCP: failed to read {label}"));
            return SetupReport::failure();
        }
    };
    let Some(root) = doc.as_object_mut() else {
        ui::warning(&format!(
            "cannot install MCP: {label} must contain a JSON object"
        ));
        return SetupReport::failure();
    };
    let namespace = root
        .entry(root_key)
        .or_insert_with(|| serde_json::json!({}));
    let Some(map) = namespace.as_object_mut() else {
        ui::warning(&format!(
            "cannot install MCP: `{root_key}` in {label} must be an object"
        ));
        return SetupReport::failure();
    };
    if map.contains_key(name) {
        ui::info(format_args!(
            "  {} mcp({}) already in place",
            ui::dim("·"),
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
        return SetupReport::item();
    }
    map.insert(name.to_string(), entry);
    if write_json(path, &doc).is_err() {
        ui::warning(&format!("failed to write {label}"));
        return SetupReport::failure();
    }
    ui::info(format_args!(
        "  {} mcp → {}",
        ui::ok(ui::theme::symbols().check),
        ui::tilde(&std::path::PathBuf::from(path))
    ));
    SetupReport::item()
}

// ── project AGENTS.md ─────────────────────────────────────────────────

/// AGENTS.md: a marked, idempotent section at the top of the current Git repository. Every
/// conversation in the project reads it, so it goes nowhere else: outside a repository, or in a
/// repository at the home folder, every conversation under that folder would read it.
fn append_agents_md() -> SetupReport {
    let Some(top) = crate::infra::config::repo_root() else {
        ui::warning(
            "`--agents-md` writes into a Git repository's top level; run it inside the project",
        );
        return SetupReport::failure();
    };
    if home().is_some_and(|home| same_dir(&home, &top)) {
        ui::warning(
            "`--agents-md` writes nothing into the home folder: every conversation under it would read it",
        );
        return SetupReport::failure();
    }
    let path = project_agents_path_for(&top);
    let report = upsert_marked_block(&path, include_str!("setup_agents_section.md"), "AGENTS.md");
    if report.failures == 0 {
        ui::info(format_args!(
            "  {} tells coding agents in this project when to use agit. Commit it if your \
             teammates' agents should follow it; delete the agit section to remove it.",
            ui::tilde(&path)
        ));
    }
    report
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The instruction files that every conversation of a runtime under the home folder reads,
/// whatever its project: Claude Code reads `CLAUDE.md` in every parent folder.
fn home_instruction_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = home()
        .map(|home| {
            [
                "AGENTS.md",
                "CLAUDE.md",
                ".claude/CLAUDE.md",
                ".codex/AGENTS.md",
                ".config/opencode/AGENTS.md",
            ]
            .iter()
            .map(|file| home.join(file))
            .collect()
        })
        .unwrap_or_default();
    if let Some(codex) = codex_home_path().map(|home| home.join("AGENTS.md"))
        && !files.contains(&codex)
    {
        files.push(codex);
    }
    files
}

/// The home-level instruction files that hold an agit section, which `agit setup --skill`
/// removes.
pub(crate) fn home_sections() -> Vec<PathBuf> {
    home_instruction_files()
        .into_iter()
        .filter(|path| {
            std::fs::read_to_string(path).is_ok_and(|text| {
                legacy::without_sections(
                    &text,
                    skill_bundle::BEGIN_MARKER,
                    skill_bundle::END_MARKER,
                )
                .is_some()
            })
        })
        .collect()
}

/// An agit section in a home-level instruction file reaches every conversation, also the ones
/// that have nothing to do with AgentGit (CLI #211). Only the section goes, and a backup of the
/// file stays beside it; the user's own text and a legacy skill block, which a native skill
/// install removes once it has replaced it, are kept.
fn remove_home_sections() -> SetupReport {
    let mut report = SetupReport::default();
    for path in home_instruction_files() {
        match legacy::remove_sections(&path, skill_bundle::BEGIN_MARKER, skill_bundle::END_MARKER) {
            Ok(Some(backup)) => {
                ui::info(format_args!(
                    "  {} agit section removed from {}, which every conversation reads (backup: {})",
                    ui::ok(ui::theme::symbols().check),
                    ui::tilde(&path),
                    ui::tilde(&backup)
                ));
                report.merge(SetupReport::changed_item());
            }
            Ok(None) => {}
            Err(error) => {
                ui::warning(&format!(
                    "agit section removal failed: {}: {error}",
                    path.display()
                ));
                report.merge(SetupReport::failure());
            }
        }
    }
    report
}

/// The instruction files in a folder that a setup run there once wrote agit's section into.
const FOLDER_INSTRUCTION_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

/// `setup --remove-agents-md`: removes agit's section from the instruction files of one folder,
/// with a backup beside each, and changes nothing else. A file that Git tracks is a change the
/// person commits, so their teammates' agents stop reading it too.
fn remove_agents_sections(dir: &Path) -> CmdResult {
    let Ok(folder) = dir.canonicalize() else {
        ui::error(&format!("{} does not exist", dir.display()));
        return Ok(ExitCode::Usage);
    };
    let mut removed = Vec::new();
    let mut failed = false;
    for name in FOLDER_INSTRUCTION_FILES {
        let path = folder.join(name);
        match legacy::remove_sections(&path, skill_bundle::BEGIN_MARKER, skill_bundle::END_MARKER) {
            Ok(Some(backup)) => {
                let tracked = tracked_in_git(&folder, name);
                if !super::json::requested() {
                    ui::success(&format!(
                        "agit section removed from {} (backup: {})",
                        ui::tilde(&path),
                        ui::tilde(&backup)
                    ));
                    if tracked {
                        ui::hint(&format!(
                            "{name} is tracked in Git: commit this change so your teammates' agents stop reading the section too"
                        ));
                    }
                }
                removed
                    .push(serde_json::json!({"file": path, "backup": backup, "tracked": tracked}));
            }
            Ok(None) => {}
            Err(error) => {
                ui::warning(&format!(
                    "agit section removal failed: {}: {error}",
                    path.display()
                ));
                failed = true;
            }
        }
    }
    if super::json::requested() {
        println!(
            "{}",
            serde_json::json!({"folder": folder, "removed": removed})
        );
    } else if removed.is_empty() && !failed {
        println!(
            "No agit section in {}'s AGENTS.md or CLAUDE.md.",
            ui::tilde(&folder)
        );
    }
    Ok(if failed {
        ExitCode::Failure
    } else {
        ExitCode::Ok
    })
}

/// An instruction file in a folder agit knows that still holds the section agit's setup wrote
/// from 0.8.0 until 09-10, which tells agents to run `agit status` at every session start.
pub(crate) struct LegacyFolderSection {
    pub(crate) file: PathBuf,
    pub(crate) tracked: bool,
    /// The command that removes it, and nothing else.
    pub(crate) command: String,
}

/// Each instruction file in a folder agit set up (a project policy or a workspace binding) that
/// holds that old section. Nothing is changed: these files are often committed, so removing the
/// section is the person's step.
pub(crate) fn legacy_folder_sections() -> Vec<LegacyFolderSection> {
    let home = home().and_then(|home| home.canonicalize().ok());
    let mut folders: Vec<PathBuf> = super::project::policy_roots();
    if let Ok((bindings, _)) = crate::domain::workspace::all() {
        folders.extend(
            bindings
                .into_iter()
                .map(|binding| PathBuf::from(binding.dir)),
        );
    }
    let mut folders: Vec<PathBuf> = folders
        .into_iter()
        .filter_map(|folder| folder.canonicalize().ok())
        .filter(|folder| home.as_ref() != Some(folder))
        .collect();
    folders.sort();
    folders.dedup();
    let mut found = Vec::new();
    for folder in folders {
        for name in FOLDER_INSTRUCTION_FILES {
            let file = folder.join(name);
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            if legacy::has_legacy_section(
                &text,
                skill_bundle::BEGIN_MARKER,
                skill_bundle::END_MARKER,
            ) {
                found.push(LegacyFolderSection {
                    tracked: tracked_in_git(&folder, name),
                    command: format!(
                        "agit setup --remove-agents-md {}",
                        shell_word(&folder.to_string_lossy())
                    ),
                    file,
                });
            }
        }
    }
    found
}

/// The one line that names an old section and the step that removes it, for `agit doctor` and
/// the `agit` overview.
pub(crate) fn legacy_folder_section_line(section: &LegacyFolderSection) -> String {
    format!(
        "{} still holds an old agit section that tells agents to run `agit status` at every session start; to remove it: `{}`{}",
        ui::tilde(&section.file),
        section.command,
        if section.tracked {
            ", then commit the change, as the file is tracked in Git"
        } else {
            ""
        }
    )
}

fn tracked_in_git(folder: &Path, name: &str) -> bool {
    crate::infra::git_runtime::command()
        .arg("-C")
        .arg(folder)
        .args(["ls-files", "--error-unmatch", "--", name])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn project_agents_path_for(cwd: &Path) -> PathBuf {
    if cwd.join("CLAUDE.md").exists() && !cwd.join("AGENTS.md").exists() {
        cwd.join("CLAUDE.md")
    } else {
        cwd.join("AGENTS.md")
    }
}

// ── shared primitives ─────────────────────────────────────────────────

fn home() -> Option<PathBuf> {
    crate::infra::config::user_home()
}

/// A command stays approved across upgrades only if it names the lasting launcher, not the
/// versioned file behind it. Neither a temporary executable nor a link to it can outlive cleanup.
pub(crate) fn durable_exe() -> Option<&'static str> {
    static CHOSEN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CHOSEN.get_or_init(|| {
        let path = std::env::var_os("PATH");
        let Ok(current) = std::env::current_exe() else {
            return agit_on_path()?.into_os_string().into_string().ok();
        };
        let chosen = match hook_executable(&current, path.as_deref()) {
            Chosen::Link(link) => link,
            Chosen::Itself => {
                if !ui::quiet() {
                    ui::hint(&format!(
                        "hooks and MCP run {}, which is not on PATH; run `agit setup` again if you move it",
                        current.display()
                    ));
                }
                current
            }
            Chosen::OtherOnPath(other) => {
                ui::warning(&format!(
                    "this agit runs from {}, which a cache cleanup removes; hooks and MCP run {} from PATH instead",
                    current.display(), other.display()
                ));
                other
            }
            Chosen::Ephemeral => return None,
        };
        chosen.into_os_string().into_string().ok()
    }).as_deref()
}

/// Read-only plugin comparisons also work when there is no lasting installation.
pub(crate) fn exe_str() -> String {
    durable_exe().unwrap_or("agit").to_owned()
}

#[derive(Debug, PartialEq)]
enum Chosen {
    /// An entry on `PATH` that resolves to this executable.
    Link(PathBuf),
    /// This executable, at a path that survives an update.
    Itself,
    /// Another `agit` on `PATH`, because this one sits where a cleanup removes it.
    OtherOnPath(PathBuf),
    /// This executable, in a temporary or cache directory, with no other `agit` on `PATH`.
    Ephemeral,
}

fn hook_executable(current: &Path, path: Option<&std::ffi::OsStr>) -> Chosen {
    choose_executable(current, path, &ephemeral)
}

fn choose_executable(
    current: &Path,
    path: Option<&std::ffi::OsStr>,
    ephemeral: &dyn Fn(&Path) -> bool,
) -> Chosen {
    let mut candidates = lasting_candidates(path, ephemeral);
    if ephemeral(current) {
        return candidates
            .next()
            .map_or(Chosen::Ephemeral, Chosen::OtherOnPath);
    }
    let Ok(target) = current.canonicalize() else {
        return candidates
            .next()
            .map_or(Chosen::Ephemeral, Chosen::OtherOnPath);
    };
    candidates
        .find(|candidate| {
            candidate.canonicalize().ok().as_ref() == Some(&target)
                || launches(candidate, current, &target)
        })
        .map_or(Chosen::Itself, Chosen::Link)
}

fn lasting_candidates<'a>(
    path: Option<&'a std::ffi::OsStr>,
    ephemeral: &'a dyn Fn(&Path) -> bool,
) -> impl Iterator<Item = PathBuf> + 'a {
    let name = format!("agit{}", std::env::consts::EXE_SUFFIX);
    path.map(std::env::split_paths)
        .into_iter()
        .flatten()
        .filter(|dir| dir.is_absolute())
        .map(move |dir| dir.join(&name))
        .filter(move |candidate| {
            let Ok(meta) = candidate.metadata() else {
                return false;
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 == 0 {
                    return false;
                }
            }
            meta.is_file() && !ephemeral(candidate)
        })
}

/// Check both names: a disposable link to a stable file and a stable link to a disposable file
/// both stop working after cleanup. Installer launchers can also name a cache in a shell exec.
fn ephemeral(path: &Path) -> bool {
    if disposable_path(path) || path.canonicalize().is_ok_and(|p| disposable_path(&p)) {
        return true;
    }
    launcher_text(path).is_some_and(|text| {
        text.lines().filter_map(exec_program).any(|program| {
            let target = Path::new(&program);
            disposable_path(target) || target.canonicalize().is_ok_and(|p| disposable_path(&p))
        })
    })
}

fn disposable_path(path: &Path) -> bool {
    let text = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if [
        "/tmp/",
        "/private/tmp/",
        "/var/tmp/",
        "/private/var/tmp/",
        "/var/folders/",
        "/private/var/folders/",
    ]
    .iter()
    .any(|root| text.starts_with(root))
        || [
            "/_npx/",
            "/.npm/",
            "/npm-cache/",
            "/_cacache/",
            "/.cache/",
            "/library/caches/",
            "/pnpm/dlx/",
            "/pnpm/store/",
            "/.pnpm-store/",
            "/.yarn/cache/",
            "/yarn/cache/",
            "/.bun/install/cache/",
            "/.bunx/",
            "/pnpm-cache/",
            "/yarn-cache/",
        ]
        .iter()
        .any(|part| text.contains(part))
    {
        return true;
    }
    let roots = [
        "XDG_CACHE_HOME",
        "npm_config_cache",
        "NPM_CONFIG_CACHE",
        "YARN_CACHE_FOLDER",
        "PNPM_STORE_DIR",
        "BUN_INSTALL_CACHE_DIR",
        "UV_CACHE_DIR",
    ];
    std::iter::once(std::env::temp_dir())
        .chain(
            roots
                .into_iter()
                .filter_map(std::env::var_os)
                .map(PathBuf::from),
        )
        .filter(|root| root.is_absolute())
        .any(|root| {
            path.starts_with(&root) || root.canonicalize().is_ok_and(|p| path.starts_with(p))
        })
}

/// The `agit` a person's shell runs by name: the first one on `PATH` outside the places a cleanup
/// removes. An installer that `npx` runs puts its cached copy first on `PATH`; stopping there finds
/// no lasting `agit`, and the person's approved hooks are then moved to the copy running setup.
fn agit_on_path() -> Option<PathBuf> {
    lasting_candidates(std::env::var_os("PATH").as_deref(), &ephemeral).next()
}

/// Whether an existing hook's executable runs the agit setup would write, so the hook stays byte
/// for byte as it is: a runtime that trusts a hook by its command (Codex) keeps trusting it when
/// setup runs again by another path to the same program, for example from a second AGIT_HOME.
fn runs_this_agit(existing: &str) -> bool {
    let Ok(current) = std::env::current_exe() else {
        return false;
    };
    same_program(Path::new(existing), &current, &ephemeral)
}

fn same_program(existing: &Path, current: &Path, ephemeral: &dyn Fn(&Path) -> bool) -> bool {
    if !existing.is_absolute() || ephemeral(existing) {
        return false;
    }
    let Ok(target) = current.canonicalize() else {
        return false;
    };
    let Ok(resolved) = existing.canonicalize() else {
        return false;
    };
    // Only a lasting entry is kept: a link to this program or a launcher script that runs it. A
    // hook naming the file itself, even the file a wanted link leads to, moves to the link, or it
    // would keep running the old build once the link points elsewhere. A link is told from the
    // file by resolving only its directory: a file in a linked directory (`/var` on macOS) is
    // still the file.
    let unlinked = existing
        .parent()
        .and_then(|dir| dir.canonicalize().ok())
        .zip(existing.file_name())
        .map(|(dir, name)| dir.join(name));
    (resolved == target && unlinked.as_ref() != Some(&resolved))
        || launches(existing, current, &target)
}

/// Whether `candidate` is a launcher script that runs this executable: a short file starting with
/// `#!` whose `exec` line runs it, such as `exec /opt/agit/stable/agit "$@"`. Only the program an
/// `exec` line names counts, resolved to its file; a path in a comment or inside another word does
/// not. The script stays where it is when an update points it at another build, so hooks that run
/// it keep their command.
fn launches(candidate: &Path, current: &Path, target: &Path) -> bool {
    launcher_text(candidate).is_some_and(|text| {
        text.lines().filter_map(exec_program).any(|program| {
            let program = Path::new(&program);
            program == current || program.canonicalize().ok().as_deref() == Some(target)
        })
    })
}

fn launcher_text(candidate: &Path) -> Option<String> {
    const LAUNCHER_LIMIT: u64 = 4096;
    if !candidate
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() <= LAUNCHER_LIMIT)
    {
        return None;
    }
    let text = std::fs::read_to_string(candidate).ok()?;
    text.starts_with("#!").then_some(text)
}

/// The program a shell `exec` line runs: its first word, with quotes and backslashes removed the
/// way the shell removes them. `None` when the word depends on an expansion (`$`, a backtick, a
/// glob), whose result cannot be read from the text.
fn exec_program(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix("exec ")?.trim_start();
    let mut word = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => break,
            '\'' => loop {
                match chars.next()? {
                    '\'' => break,
                    c => word.push(c),
                }
            },
            '"' => loop {
                match chars.next()? {
                    '"' => break,
                    // Inside double quotes a backslash escapes only these; before any other
                    // character it stays.
                    '\\' => match chars.next()? {
                        c @ ('$' | '`' | '"' | '\\') => word.push(c),
                        c => {
                            word.push('\\');
                            word.push(c);
                        }
                    },
                    '$' | '`' => return None,
                    c => word.push(c),
                }
            },
            '\\' => word.push(chars.next()?),
            '$' | '`' | '*' | '?' | '[' | '~' => return None,
            c => word.push(c),
        }
    }
    (!word.is_empty()).then_some(word)
}

/// Bundle writes report failures individually; successful files contribute to the runtime summary.
fn write_if_changed(path: &Path, body: &str, label: &str) -> SetupReport {
    if std::fs::read_to_string(path).ok().as_deref() == Some(body) {
        return SetupReport::item();
    }
    let ok = path
        .parent()
        .and_then(|d| std::fs::create_dir_all(d).ok())
        .and_then(|_| std::fs::write(path, body).ok());
    if ok.is_none() {
        ui::warning(&format!("{label} write failed: {}", path.display()));
        return SetupReport::failure();
    }
    SetupReport::changed_item()
}

/// Upsert a section marked with `<!-- agit:begin/end -->`: an existing marked section is replaced
/// whole (so a content upgrade lands), and otherwise the section is appended.
fn upsert_marked_block(path: &Path, inner: &str, label: &str) -> SetupReport {
    upsert_marked_block_with_markers(
        path,
        inner,
        label,
        skill_bundle::BEGIN_MARKER,
        skill_bundle::END_MARKER,
    )
}

fn upsert_marked_block_with_markers(
    path: &Path,
    inner: &str,
    label: &str,
    begin_marker: &str,
    end_marker: &str,
) -> SetupReport {
    // Markers are added only here: a body carrying its own pair would end up double-wrapped, and
    // a double wrap makes the next replacement eat only the inner pair while the outer one grows
    // by one on every run.
    let inner = strip_markers(inner.trim(), begin_marker, end_marker);
    let block = format!("{begin_marker}\n{inner}\n{end_marker}");
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    // The replaced span runs from the first begin to the **last** end: a file that already nests
    // several marker layers collapses to one in a single pass instead of leaving the outer layer
    // to accumulate.
    let span = match (existing.find(begin_marker), existing.rfind(end_marker)) {
        (Some(b), Some(e)) if e >= b => Some((b, e)),
        _ => None,
    };
    let new = if let Some((b, e)) = span {
        let mut s = existing[..b].to_string();
        s.push_str(&block);
        s.push_str(&existing[e + end_marker.len()..]);
        s
    } else if existing.trim().is_empty() {
        format!("{block}\n")
    } else {
        format!("{}\n\n{block}\n", existing.trim_end())
    };
    if new == existing && !existing.is_empty() {
        ui::info(format_args!(
            "  {} {label} block already present (idempotent)",
            ui::dim("·")
        ));
        return SetupReport::item();
    }
    if write_append_overwrite(path, &new).is_err() {
        ui::warning(&format!("{label} write failed: {}", path.display()));
        return SetupReport::failure();
    }
    ui::info(format_args!(
        "  {} {label} → {}",
        ui::ok(ui::theme::symbols().check),
        ui::tilde(&PathBuf::from(path))
    ));
    SetupReport::item()
}

/// Strip the leading and trailing markers a body carries (nested layers included); the caller is
/// the one that adds them back.
fn strip_markers<'a>(mut inner: &'a str, begin_marker: &str, end_marker: &str) -> &'a str {
    loop {
        let stripped = inner
            .strip_prefix(begin_marker)
            .unwrap_or(inner)
            .trim_start();
        let stripped = stripped
            .strip_suffix(end_marker)
            .unwrap_or(stripped)
            .trim_end();
        if stripped == inner {
            return inner;
        }
        inner = stripped;
    }
}

fn write_append_overwrite(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, text)
}

fn write_json(path: &Path, doc: &serde_json::Value) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(doc).unwrap())
}

fn print_completions(shell: &str) -> SetupReport {
    let mut cmd = crate::commands::cli_def();
    let name = "agit";
    let mut buf = vec![];
    match shell {
        "bash" => clap_complete::generate(clap_complete::shells::Bash, &mut cmd, name, &mut buf),
        "zsh" => clap_complete::generate(clap_complete::shells::Zsh, &mut cmd, name, &mut buf),
        "fish" => clap_complete::generate(clap_complete::shells::Fish, &mut cmd, name, &mut buf),
        _ => {
            ui::error(&format!("unsupported shell `{shell}` (bash / zsh / fish)."));
            return SetupReport::failure();
        }
    }
    print!("{}", String::from_utf8_lossy(&buf));
    SetupReport::item()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An installer's link or launcher script on PATH is what hooks run, not the file behind it,
    /// so moving that file (an update) leaves the hook command, and a runtime's trust in it,
    /// unchanged. A link or a
    /// binary in a directory a cleanup removes (npx's cache) is never written while a lasting
    /// `agit` is on PATH, and a relative PATH entry is never chosen.
    #[cfg(unix)]
    #[test]
    fn hooks_run_agit_by_a_path_that_outlives_updates() {
        use std::os::unix::fs::PermissionsExt;
        let executable = |file: &Path| {
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let root = tempfile::tempdir().unwrap();
        let dir = |name: &str| {
            let dir = root.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        };
        let (release, bin, cache, other) =
            (dir("release"), dir("bin"), dir("npx-cache"), dir("other"));
        let binary = release.join("agit");
        std::fs::write(&binary, b"").unwrap();
        executable(&binary);
        std::os::unix::fs::symlink(&binary, bin.join("agit")).unwrap();
        let cached = cache.join("agit");
        std::fs::write(&cached, b"").unwrap();
        executable(&cached);
        let in_cache = |path: &Path| path.starts_with(&cache);
        let path = |dirs: &[&Path]| std::env::join_paths(dirs).unwrap();

        let with_link = path(&[Path::new("bin"), &cache, &bin]);
        assert_eq!(
            choose_executable(&binary, Some(&with_link), &in_cache),
            Chosen::Link(bin.join("agit"))
        );
        let launcher = dir("launcher");
        std::fs::write(
            launcher.join("agit"),
            format!("#!/bin/sh\nexec {} \"$@\"\n", binary.display()),
        )
        .unwrap();
        executable(&launcher.join("agit"));
        assert_eq!(
            choose_executable(&binary, Some(&path(&[&launcher])), &in_cache),
            Chosen::Link(launcher.join("agit"))
        );
        assert_eq!(
            choose_executable(&binary, Some(&path(&[&other])), &in_cache),
            Chosen::Itself
        );
        std::fs::write(other.join("agit"), b"").unwrap();
        assert_eq!(
            choose_executable(&cached, Some(&path(&[&other])), &in_cache),
            Chosen::Ephemeral
        );
        executable(&other.join("agit"));
        assert_eq!(
            choose_executable(&cached, Some(&path(&[&cache, &other])), &in_cache),
            Chosen::OtherOnPath(other.join("agit"))
        );
        assert_eq!(
            choose_executable(&cached, Some(&path(&[&cache])), &in_cache),
            Chosen::Ephemeral
        );
        // A hook that already runs this program by a lasting entry, a link or a launcher, is kept
        // as written; one that names the file itself moves to the link, and one that runs another
        // program, or sits in the cache, is not kept.
        let launcher_agit = launcher.join("agit");
        assert!(same_program(&bin.join("agit"), &binary, &in_cache));
        assert!(same_program(&launcher_agit, &binary, &in_cache));
        assert!(
            !same_program(&binary, &binary, &in_cache),
            "a hook naming the file behind a link moves to the link"
        );
        assert!(!same_program(&other.join("agit"), &binary, &in_cache));
        assert!(!same_program(&cached, &cached, &in_cache));
        // Only the program an `exec` line runs makes a launcher: a comment naming this build, or
        // a longer name that contains it, does not.
        let moved = dir("moved");
        std::fs::write(
            moved.join("agit"),
            format!(
                "#!/bin/sh\n# previous build: {}\nexec {}-next \"$@\"\n",
                binary.display(),
                binary.display()
            ),
        )
        .unwrap();
        assert!(!launches(
            &moved.join("agit"),
            &binary,
            &binary.canonicalize().unwrap()
        ));
        assert_eq!(
            exec_program("exec '/opt/agit/a b/agit' \"$@\""),
            Some("/opt/agit/a b/agit".into())
        );
        // A quoted part and what follows it are one word, the program the shell runs.
        assert_eq!(
            exec_program("exec \"/opt/agit/agit\"-next \"$@\""),
            Some("/opt/agit/agit-next".into())
        );
        assert_eq!(exec_program("exec \"$AGIT_BIN\" \"$@\""), None);
        // Inside double quotes a backslash before an ordinary character is part of the path.
        assert_eq!(
            exec_program("exec \"/opt/a\\b/agit\" \"$@\""),
            Some("/opt/a\\b/agit".into())
        );
        assert_eq!(
            exec_program("exec \"/opt/\\\"q\\\"/agit\""),
            Some("/opt/\"q\"/agit".into())
        );
        assert!(ephemeral(&std::env::temp_dir().join("agit")));
        for file in [
            "/Users/me/.npm/_npx/0a1b/node_modules/.bin/agit",
            "/tmp/agit",
            "/private/tmp/agit",
            "/var/folders/x/T/agit",
            "/private/var/folders/x/T/agit",
            "/Users/me/Library/Caches/pnpm/dlx/agit",
            "/home/me/.yarn/cache/agit",
            "/home/me/.bun/install/cache/agit",
        ] {
            assert!(ephemeral(Path::new(file)), "{file}");
        }
        assert!(!ephemeral(Path::new("/usr/local/bin/agit")));
    }

    #[test]
    fn hook_registration_matches_native_arguments_instead_of_serialized_substrings() {
        for command in [r"C:\tools\agit.exe hooks ingest", "agit hooks ingest"] {
            let original = serde_json::json!([
                {"description": command, "hooks": [{"type": "command", "command": "user-hook"}]},
                {"hooks": [{"type": "prompt", "command": command}]},
                {"hooks": [{"type": "command", "command": format!("{command} --extra")}]}
            ]);
            let mut hooks = serde_json::json!({"SessionStart": original.clone()});
            assert_eq!(
                upsert_hook(
                    &mut hooks,
                    "SessionStart",
                    command,
                    "hooks ingest",
                    HookOptions::Default,
                    None
                ),
                1
            );
            let groups = hooks["SessionStart"].as_array().unwrap();
            assert_eq!(&groups[..3], original.as_array().unwrap());
            assert_eq!(groups[3]["hooks"][0]["command"], command);
            let installed = hooks.clone();
            assert_eq!(
                upsert_hook(
                    &mut hooks,
                    "SessionStart",
                    command,
                    "hooks ingest",
                    HookOptions::Default,
                    None
                ),
                0
            );
            assert_eq!(hooks, installed);
        }
    }

    /// A hook command is run by a shell, so an executable whose path holds a space or a quote
    /// still reaches it as one word naming that file. Joined bare, `sh` looks for the program
    /// named by the text before the space and the hook fails on every event; and an entry written
    /// that way is rewritten in place, so the broken copy does not keep failing beside the new one.
    #[cfg(unix)]
    #[test]
    fn a_hook_command_runs_under_sh_from_a_path_with_a_space() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Application Support/it's");
        std::fs::create_dir_all(&folder).unwrap();
        let seen = dir.path().join("argv");
        let exe = folder.join("agit");
        std::fs::write(
            &exe,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", seen.display()),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let exe = exe.to_str().unwrap();
        let (event, argv) = HOOKS[1];
        let arguments = hook_arguments(argv, None);
        let mut hooks = serde_json::json!({
            event: [{"hooks": [{"type": "command", "command": format!("{exe} {arguments}")}]}]
        });
        // The bare join is not one program, so it never counts as already installed, not even
        // when it names the agit that runs setup.
        assert_eq!(
            hook_program(&format!("{exe} {arguments}"), &arguments),
            None
        );
        let command = hook_command(exe, argv, None);
        assert_eq!(
            upsert_hook(
                &mut hooks,
                event,
                &command,
                &arguments,
                HookOptions::Default,
                None
            ),
            1
        );
        assert_eq!(
            hooks[event],
            serde_json::json!([{"hooks": [{"type": "command", "command": command}]}])
        );
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", &command])
            .status()
            .unwrap();
        assert!(status.success(), "{command}");
        assert_eq!(
            std::fs::read_to_string(&seen).unwrap(),
            format!("{}\n", argv.join("\n"))
        );
        // A Windows path keeps its backslashes and stays one word for a POSIX hook shell too.
        let windows = r"C:\Users\Jo Smith\AppData\Roaming\npm\agit.cmd";
        let word = shell_word_for(windows, true);
        let output = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                &format!("set -- {word} {arguments}; printf '%s' \"$1\""),
            ])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), windows);
        assert_eq!(
            hook_program(&format!("{word} {arguments}"), &arguments).as_deref(),
            Some(windows)
        );
    }

    #[test]
    fn runtime_filter_accepts_none_all_and_exact_match() {
        assert!(Targets::Every.wants("codex"));
        assert!(Targets::Named("all").wants("cursor"));
        assert!(Targets::Named("cursor").wants("cursor"));
        assert!(!Targets::Named("cursor").wants("codex"));
        assert!(!Targets::Named("codex").wants("all")); // a runtime name is no synonym for "all"
        assert!(Targets::Installed(&["cursor"]).wants("cursor"));
        assert!(!Targets::Installed(&["cursor"]).wants("codex"));
        // Only a runtime named, alone or as `all`, makes a step it cannot take a failure.
        assert!(
            Targets::Named("codex").explicit("codex") && Targets::Named("all").explicit("codex")
        );
        assert!(
            !Targets::Every.explicit("codex") && !Targets::Installed(&["codex"]).explicit("codex")
        );
        assert!(Targets::Named("hermes").named("hermes") && !Targets::Named("all").named("hermes"));
    }

    /// Capability presence, not a release number, decides whether writing Codex hooks is safe.
    #[test]
    fn codex_hook_capability_comes_from_the_feature_table() {
        assert_eq!(
            parse_codex_hooks_capability(
                "goals stable true\nhooks stable true\nplugins stable true\n"
            ),
            Some(CodexHooksCapability { enabled: true })
        );
        assert_eq!(
            parse_codex_hooks_capability("hooks under-development false\n"),
            Some(CodexHooksCapability { enabled: false })
        );
        assert_eq!(parse_codex_hooks_capability("plugins stable true\n"), None);
    }

    /// Hermes' configuration counts as carrying agit's hooks when it holds agit's Hermes hook
    /// command, as written plainly, folded as a plain scalar, or folded as a double-quoted one with
    /// escaped breaks and spaces. A search of the raw text misses both folded forms, and one that
    /// ignored the runtime flag would take Claude Code's arguments, or an unrelated `hooks:` key,
    /// for Hermes' hooks.
    #[test]
    fn hermes_configuration_carries_agit_hooks_however_hermes_folds_them() {
        let plain = "hooks:\n  on_session_start:\n  - name: agit\n    command: /home/me/.local/bin/agit hooks ingest --runtime hermes\n    timeout: 60\n";
        let folded = "hooks:\n  on_session_end:\n  - name: agit\n    command: /home/me/Library/Application/a/very/long/path/to/the/agit hooks\n      settle --runtime hermes\n";
        let quoted = "hooks:\n  on_session_start:\n  - name: agit\n    command: \"'/home/me/Library/Application Support/agit' hooks\\\n      \\ ingest --runtime hermes\"\n";
        for (name, text) in [("plain", plain), ("folded", folded), ("quoted", quoted)] {
            assert!(hermes_carries_agit_hooks(text), "{name}");
        }
        for text in [
            "hooks:\n  on_session_start:\n  - name: notify\n    command: ~/bin/notify\n",
            "hooks:\n  on_session_start:\n  - command: /usr/bin/agit hooks ingest\n",
            "model: hermes-4\n",
        ] {
            assert!(!hermes_carries_agit_hooks(text), "{text}");
        }
    }

    /// Installing into Codex keeps unrelated hooks, names the runtime explicitly, and is
    /// idempotent. A malformed file is preserved byte for byte instead of being replaced with an
    /// empty object, because configuration owned by another program is not repairable by guessing.
    /// The not-set-up check reads the same file: only after the install does it carry agit's hooks,
    /// and a malformed one carries none. A check that looked for Claude Code's arguments, without
    /// the runtime flag, would call a Codex computer set up only with hooks not set up.
    #[test]
    fn codex_hook_file_is_merged_without_repairing_user_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "hooks": {
                    "UserPromptSubmit": [{"hooks": [{
                        "type": "command",
                        "command": "/usr/bin/user-hook"
                    }]}]
                }
            })
            .to_string(),
        )
        .unwrap();

        assert!(!carries_agit_hooks(&path, Some("codex")));
        assert!(install_hook_file(&path, "Codex", "/usr/bin/agit", Some("codex"), &[]).succeeded());
        assert!(carries_agit_hooks(&path, Some("codex")));
        let once = std::fs::read_to_string(&path).unwrap();
        assert!(once.contains("/usr/bin/user-hook"), "{once}");
        assert!(once.contains("agit hooks ingest --runtime codex"), "{once}");
        assert!(once.contains("agit hooks settle --runtime codex"), "{once}");
        assert!(install_hook_file(&path, "Codex", "/usr/bin/agit", Some("codex"), &[]).succeeded());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), once);

        std::fs::write(&path, "not json\n").unwrap();
        assert_eq!(
            install_hook_file(&path, "Codex", "/usr/bin/agit", Some("codex"), &[]).failures,
            1
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json\n");
        assert!(!carries_agit_hooks(&path, Some("codex")));
    }

    /// Installs from different executable paths keep one entry per hook: the stale path is
    /// replaced and extra copies are removed, while a user's hook sharing the group stays. Matching
    /// on the whole command string instead adds one more concurrent hook per install location. The
    /// install that rewrites the file keeps the file it read beside it; one that wrote without it
    /// would leave the person no copy of the settings it sorted.
    #[test]
    fn hooks_installed_from_another_path_are_replaced_instead_of_stacked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "hooks": {
                    "SessionStart": [
                        {"hooks": [
                            {"type": "command", "command": "/usr/bin/user-hook"},
                            {"type": "command", "command": "/opt/agit-old/bin/agit hooks ingest --runtime workbuddy"}
                        ]},
                        {"hooks": [{"type": "command", "command": "/tmp/npx-cache/agit hooks ingest --runtime workbuddy"}]}
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();

        let original = std::fs::read_to_string(&path).unwrap();
        let exe = "/home/me/.local/bin/agit";
        assert!(install_hook_file(&path, "WorkBuddy", exe, Some("workbuddy"), &[]).succeeded());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("settings.json.agit-backup")).unwrap(),
            original
        );
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let commands = |event: &str| -> Vec<String> {
            doc["hooks"][event]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|group| group["hooks"].as_array().unwrap().iter())
                .map(|entry| entry["command"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(
            commands("SessionStart"),
            [
                "/usr/bin/user-hook",
                "/home/me/.local/bin/agit hooks ingest --runtime workbuddy"
            ]
        );
        assert_eq!(
            commands("Stop"),
            ["/home/me/.local/bin/agit hooks settle --runtime workbuddy"]
        );
        let once = std::fs::read_to_string(&path).unwrap();
        assert!(install_hook_file(&path, "WorkBuddy", exe, Some("workbuddy"), &[]).succeeded());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), once);
    }

    /// An install changes a hook file only where agit's hooks go. The person's key order,
    /// indentation and one-line entries stay as written; the retired hook leaves its group and the
    /// stale path is rewritten where they stand; and agit's new group and new event come in the
    /// file's own layout. An install that parsed and wrote back the document would move `model`
    /// below `hooks` and reflow the one-line entry, and one that ignored the layout would misalign
    /// what it adds. A file whose text holds what a parse reads differently, such as a key given
    /// twice, is refused and left without a copy beside it: falling back to writing the document
    /// would be the rewrite this rules out. Doctor reads the same file: before the install, an
    /// agit hook at a stale path counts as installed and the retired one does not, and after it
    /// nothing is missing; a check that matched whole commands, or any mention of agit, would
    /// call this file set up or not set up wrongly.
    #[test]
    fn an_install_changes_the_hook_file_only_where_agit_hooks_go() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let exe = "/home/me/.local/bin/agit";
        let extra: &[(&str, &[&str], HookOptions)] = &[(
            "PermissionRequest",
            &["hooks", "native-permission"],
            HookOptions::Timeout(86_400),
        )];
        std::fs::write(
            &path,
            r#"{
    "model": "opus",
    "hooks": {
        "Stop": [
            {
                "matcher": "",
                "hooks": [
                    { "type": "command", "command": "~/bin/notify" },
                    { "type": "command", "command": "/usr/local/bin/agit commit --from-hook" }
                ]
            }
        ],
        "SessionStart": [
            {
                "hooks": [
                    {
                        "type": "command",
                        "command": "/opt/old/agit hooks ingest"
                    }
                ]
            }
        ]
    },
    "permissions": {
        "allow": ["Bash(ls:*)"]
    }
}
"#,
        )
        .unwrap();
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
        };
        assert_eq!(hooks_missing(&read()), ["Stop"]);
        assert!(install_hook_file(&path, "Claude Code", exe, None, extra).succeeded());
        assert!(hooks_missing(&read()).is_empty());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{
    "model": "opus",
    "hooks": {
        "Stop": [
            {
                "matcher": "",
                "hooks": [
                    { "type": "command", "command": "~/bin/notify" }
                ]
            },
            {
                "hooks": [
                    {
                        "command": "/home/me/.local/bin/agit hooks settle",
                        "type": "command"
                    }
                ]
            }
        ],
        "SessionStart": [
            {
                "hooks": [
                    {
                        "type": "command",
                        "command": "/home/me/.local/bin/agit hooks ingest"
                    }
                ]
            }
        ],
        "PermissionRequest": [
            {
                "hooks": [
                    {
                        "command": "/home/me/.local/bin/agit hooks native-permission",
                        "timeout": 86400,
                        "type": "command"
                    }
                ]
            }
        ]
    },
    "permissions": {
        "allow": ["Bash(ls:*)"]
    }
}
"#
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let twice = r#"{"model": "opus", "model": "sonnet"}"#;
        std::fs::write(&path, twice).unwrap();
        assert!(!install_hook_file(&path, "Claude Code", exe, None, extra).succeeded());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), twice);
        assert!(!dir.path().join("settings.json.agit-backup").exists());
    }

    /// SessionStart must return without waiting for the relay, and no hook output may become
    /// model context. Reinstalling deduplicates only owned commands and keeps the user's hooks.
    #[cfg(unix)]
    #[test]
    fn the_claude_relay_hook_is_async_silent_and_idempotent() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let exe = root.path().join("agit");
        std::fs::write(
            &exe,
            "#!/bin/sh\nprintf 'synthetic-message'\nprintf 'synthetic-token' >&2\n",
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut doc = serde_json::json!({"hooks": {"SessionStart": [{"hooks": [
            {"type": "command", "command": "/old/agit hooks relay", "timeout": 10},
            {"type": "command", "command": "/other/agit hooks relay >/dev/null 2>&1"},
            {"type": "command", "command": "echo user-hook"}
        ]}]}});
        assert!(add_hooks(&mut doc, exe.to_str().unwrap(), None, HOOKS, CLAUDE_HOOKS) > 0);
        let hooks: Vec<_> = doc["hooks"]["SessionStart"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|group| group["hooks"].as_array().unwrap())
            .collect();
        let relays: Vec<_> = hooks
            .iter()
            .filter(|hook| {
                hook["command"]
                    .as_str()
                    .is_some_and(|command| is_our_hook(command, "hooks relay"))
            })
            .collect();
        assert_eq!(relays.len(), 1);
        assert_eq!(relays[0]["async"], true);
        assert!(relays[0].get("timeout").is_none());
        assert!(hooks.iter().any(|hook| hook["command"] == "echo user-hook"));
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(relays[0]["command"].as_str().unwrap())
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        let before = doc.clone();
        assert_eq!(
            add_hooks(&mut doc, exe.to_str().unwrap(), None, HOOKS, CLAUDE_HOOKS),
            0
        );
        assert_eq!(doc, before);
        assert!(!is_our_hook(
            "/bin/agit hooks relay >/tmp/user-output",
            "hooks relay"
        ));
    }

    /// A hook repair (`setup --hooks --installed-only`) changes only the command text of agit's
    /// hooks for this program: the bare path the shell split becomes the quoted command, while
    /// the file keeps its key order, its layout, the person's hooks and a hook that runs another
    /// agit, and the first original is kept beside it, for its owner only even when the original
    /// is group-readable. A repair that parsed and rewrote the document would sort the person's
    /// settings, and one that installed would turn capture on where they never enabled it; the
    /// menu bar app runs the repair without asking.
    #[test]
    fn a_hook_repair_changes_only_the_broken_command_text() {
        let dir = tempfile::tempdir().unwrap();
        let exe = "/opt/Agent Git/agit-dev";
        let missing = dir.path().join("absent/settings.json");
        assert_eq!(
            repair_hook_file(&missing, "Claude Code", exe, None),
            SetupReport::default()
        );
        assert!(!missing.exists());

        let (event, argv) = HOOKS[1];
        let broken = format!("{exe} {}", hook_arguments(argv, None));
        let other = format!("/usr/local/bin/agit {}", hook_arguments(HOOKS[0].1, None));
        let original = format!(
            "{{\n  \"model\": \"opus\",\n  \"hooks\": {{\n    \"SessionStart\": [{{\"hooks\": [{{\"type\": \"command\", \"command\": \"{other}\"}}]}}],\n    \"{event}\": [ {{ \"hooks\": [ {{ \"command\": \"{broken}\", \"type\": \"command\" }}, {{\"type\": \"command\", \"command\": \"/usr/bin/user-hook\"}} ] }} ]\n  }},\n  \"env\": {{\"A\": \"1\"}}\n}}\n"
        );
        let path = dir.path().join("settings.json");
        std::fs::write(&path, &original).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o640))
            .unwrap();
        let report = repair_hook_file(&path, "Claude Code", exe, None);
        assert_eq!((report.items, report.changed, report.failures), (1, 1, 0));
        let command = serde_json::Value::String(hook_command(exe, argv, None)).to_string();
        let repaired = original.replace(&format!("\"{broken}\""), &command);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), repaired);
        let backup = dir.path().join("settings.json.agit-backup");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(
                &std::fs::metadata(&backup).unwrap().permissions()
            ) & 0o777,
            0o600
        );

        let report = repair_hook_file(&path, "Claude Code", exe, None);
        assert_eq!((report.items, report.changed, report.failures), (1, 0, 0));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), repaired);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), original);

        // The same text as another `command` value: rewriting it would change that setting too.
        let shared = original.replace(
            "\"env\": {\"A\": \"1\"}",
            &format!("\"statusLine\": {{\"type\": \"command\", \"command\": \"{broken}\"}}"),
        );
        std::fs::write(&path, &shared).unwrap();
        assert_eq!(
            repair_hook_file(&path, "Claude Code", exe, None).failures,
            1
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), shared);
    }

    /// **The command written out must parse as an agit invocation.**
    ///
    /// This is the root-cause guard for B1: a hook whose subcommand takes no positional argument
    /// makes every SessionStart trigger exit with code 2, the harness swallows that silently, and
    /// nobody sees a thing. A command string written into a configuration file is the only thing
    /// in this repository that really runs without passing through CI, so it is run once here.
    #[test]
    fn every_installed_hook_command_parses_as_a_real_agit_invocation() {
        use clap::Parser as _;
        let claude = CLAUDE_HOOKS.iter().map(|(event, argv, _)| (*event, *argv));
        for (event, argv) in HOOKS
            .iter()
            .copied()
            .chain(claude)
            .chain(GEMINI_HOOKS.iter().copied())
        {
            let mut cli: Vec<&str> = vec!["agit"];
            cli.extend_from_slice(argv);
            crate::commands::Cli::try_parse_from(&cli).unwrap_or_else(|e| {
                panic!(
                    "hook {event} installs `{}`, which agit cannot parse: {e}",
                    argv.join(" ")
                )
            });
        }
        // The command string itself must round-trip to the same argv (the join swallows no
        // argument).
        assert_eq!(
            hook_command("/usr/bin/agit", HOOKS[0].1, None),
            "/usr/bin/agit hooks ingest"
        );
        assert_eq!(
            hook_command("/usr/bin/agit", HOOKS[0].1, Some("codex")),
            "/usr/bin/agit hooks ingest --runtime codex"
        );
    }

    /// Gemini CLI's hooks go under its own event names, each naming the runtime, into the user's
    /// settings file without disturbing anything else in it: every other key keeps its value and
    /// the file keeps its permissions, since it can hold an API key. Claude's `Stop` is not a
    /// Gemini event, and a file that got it would capture nothing at a turn's end.
    #[test]
    fn gemini_hooks_take_its_event_names_and_leave_the_rest_of_its_settings_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let original = "{\n  \"security\": {\"auth\": {\"selectedType\": \"gemini-api-key\"}},\n  \"general\": {\"vimMode\": true}\n}\n";
        std::fs::write(&path, original).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let exe = "/usr/local/bin/agit";
        let first = install_hook_events(
            &path,
            "Gemini CLI",
            exe,
            Some("gemini-cli"),
            GEMINI_HOOKS,
            &[],
        );
        assert!(first.succeeded() && first.changed > 0);
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["security"]["auth"]["selectedType"], "gemini-api-key");
        assert_eq!(doc["general"]["vimMode"], true);
        assert!(doc["hooks"].get("Stop").is_none());
        for (event, argv) in GEMINI_HOOKS {
            assert!(
                carries_hook(&doc, event, &hook_arguments(argv, Some("gemini-cli"))),
                "{event} lacks agit's hook: {doc}"
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let again = install_hook_events(
            &path,
            "Gemini CLI",
            exe,
            Some("gemini-cli"),
            GEMINI_HOOKS,
            &[],
        );
        assert!(again.succeeded() && again.changed == 0);
    }

    /// What lands in settings.json is the same data as [`HOOKS`] — otherwise the test above only
    /// examines itself.
    #[test]
    fn the_settings_file_gets_exactly_those_commands() {
        let mut hooks = serde_json::json!({});
        for (event, argv) in HOOKS {
            assert_eq!(
                upsert_hook(
                    &mut hooks,
                    event,
                    &hook_command("agit", argv, None),
                    &hook_arguments(argv, None),
                    HookOptions::Default,
                    None,
                ),
                1
            );
        }
        let text = hooks.to_string();
        assert!(text.contains("agit hooks ingest"), "{text}");
        assert!(text.contains("agit hooks settle"), "{text}");
        // Idempotent: the same command is never written twice.
        for (event, argv) in HOOKS {
            assert_eq!(
                upsert_hook(
                    &mut hooks,
                    event,
                    &hook_command("agit", argv, None),
                    &hook_arguments(argv, None),
                    HookOptions::Default,
                    None,
                ),
                0
            );
        }
    }

    /// On a machine that still carries it, the old Stop hook must be retired.
    ///
    /// Leaving it does not merely "run one extra command": the old one locates the branch through
    /// `AGIT_SESSION` and the new one through the payload's session_id, so once the user switches
    /// sessions inside the runtime the two point at **different branches** — one conversation
    /// settles into two histories, which is harder to clean up than not settling at all.
    #[test]
    fn the_old_stop_hook_is_retired_on_upgrade() {
        // The legacy form, with an exe path that differs from this machine's (installed by npm
        // vs installed by setup.sh).
        let mut hooks = serde_json::json!({
            "SessionStart": [{"hooks":[{"type":"command","command":"/usr/local/bin/agit hooks ingest"}]}],
            "Stop": [{"hooks":[{"type":"command","command":"/usr/local/bin/agit commit --from-hook"}]}]
        });
        for (event, argv) in RETIRED_HOOKS {
            assert_eq!(
                retire_hook(&mut hooks, event, argv),
                1,
                "{event} must be retired"
            );
        }
        for (event, argv) in HOOKS {
            upsert_hook(
                &mut hooks,
                event,
                &hook_command("agit", argv, None),
                &hook_arguments(argv, None),
                HookOptions::Default,
                None,
            );
        }
        let text = hooks.to_string();
        assert!(
            !text.contains("commit --from-hook"),
            "the old hook is gone: {text}"
        );
        assert!(text.contains("agit hooks settle"), "{text}");
        // Retiring again after one pass removes nothing — idempotent, so a repeated `agit setup`
        // does not report a change every time.
        for (event, argv) in RETIRED_HOOKS {
            assert_eq!(retire_hook(&mut hooks, event, argv), 0);
        }
    }

    /// Only our own hook shape is recognized; everything else is left untouched.
    ///
    /// Retiring can only delete a hook **whole**. Widen the test by one notch and what disappears
    /// is more than our own fragment: the user's wrapper goes with it, a shell chain loses its
    /// first half, and a tool passing this text as an argument has nothing to do with us at all.
    /// None of these are hypothetical — they are the ordinary ways agit gets fitted into an
    /// existing toolchain.
    #[test]
    fn only_our_own_hook_shape_is_retired() {
        const ARGV: &str = "commit --from-hook";
        for ours in [
            "agit commit --from-hook",
            "/usr/local/bin/agit commit --from-hook",
            "~/.local/bin/agit commit --from-hook",
            "C:\\Users\\me\\agit.exe commit --from-hook",
            "  /usr/local/bin/agit commit --from-hook  ",
            "'/opt/Agent Git/agit' commit --from-hook",
            "\"C:\\Program Files\\agit\\agit.exe\" commit --from-hook",
        ] {
            assert!(
                is_our_hook(ours, ARGV),
                "our own hook is recognized: {ours}"
            );
        }
        for theirs in [
            // wrapper: deleting the entry deletes the wrapper too.
            "/Users/me/bin/wrap agit commit --from-hook",
            // shell chain: ours is only one link of it.
            "/Users/me/bin/before && /usr/local/bin/agit commit --from-hook",
            // another tool passes this text as an argument.
            "/bin/echo commit --from-hook",
            // the name merely ends in agit.
            "/usr/local/bin/notagit commit --from-hook",
            // the path is chosen when the hook runs: the shell expands these in double quotes.
            "\"${AGIT_HOME:-/opt/Agent Git}/agit\" commit --from-hook",
            "\"$(command -v agit)\" commit --from-hook",
            "\"`which agit`\" commit --from-hook",
            // the arguments are incomplete / not at the end.
            "/usr/local/bin/agit commit --from-hook --extra",
            "/usr/local/bin/agit hooks settle",
        ] {
            assert!(
                !is_our_hook(theirs, ARGV),
                "not mistaken for our own: {theirs}"
            );
        }
        // Installing leaves such a hook as written as well, and adds agit's own beside it.
        let theirs = "\"${AGIT_HOME:-/opt/Agent Git}/agit\" hooks settle";
        let mut hooks = serde_json::json!({
            "Stop": [{"hooks": [{"type": "command", "command": theirs}]}]
        });
        assert_eq!(
            upsert_hook(
                &mut hooks,
                "Stop",
                "agit hooks settle",
                "hooks settle",
                HookOptions::Default,
                None
            ),
            1
        );
        assert_eq!(hooks["Stop"][0]["hooks"][0]["command"], theirs);
        assert_eq!(hooks["Stop"][1]["hooks"][0]["command"], "agit hooks settle");
    }

    /// Retiring must not touch the user's own hooks.
    ///
    /// The group agit writes holds a single command, so "delete the whole group" looks right on
    /// the install-and-retire-your-own path. But the user may well have folded agit's command into
    /// their own group, or another tool may have merged `settings.json` — deleting the group is
    /// then **silently deleting someone else's configuration**, one of the hardest kinds of damage
    /// agit can do on a machine to track down: the victim never thinks to suspect agit.
    #[test]
    fn retiring_does_not_take_the_users_own_hooks_with_it() {
        let mut hooks = serde_json::json!({
            "Stop": [
                // The user folded agit's command into their own group, next to a command that
                // carries the same substring but is not ours — that one must stay.
                {"matcher": "*", "hooks": [
                    {"type": "command", "command": "/Users/me/bin/my-notifier"},
                    {"type": "command", "command": "/usr/local/bin/agit commit --from-hook"},
                    {"type": "command", "command": "/Users/me/bin/wrap agit commit --from-hook"},
                    {"type": "command", "command": "/Users/me/bin/log-turn"}
                ]},
                // Another group has nothing to do with agit.
                {"hooks": [{"type": "command", "command": "/Users/me/bin/unrelated"}]}
            ]
        });
        assert_eq!(retire_hook(&mut hooks, "Stop", "commit --from-hook"), 1);

        let stop = hooks["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2, "a group holding no agit command survives");
        let first = stop[0]["hooks"].as_array().unwrap();
        assert_eq!(first.len(), 3, "only our own entry is removed");
        assert_eq!(first[0]["command"], "/Users/me/bin/my-notifier");
        assert_eq!(
            first[1]["command"],
            "/Users/me/bin/wrap agit commit --from-hook"
        );
        assert_eq!(first[2]["command"], "/Users/me/bin/log-turn");
        assert_eq!(hooks["Stop"][0]["matcher"], "*", "the matcher is kept");
        assert_eq!(stop[1]["hooks"].as_array().unwrap().len(), 1);
        // Ours is gone while the wrapper's entry stays — so a substring cannot carry the
        // assertion.
        assert!(
            !hooks
                .to_string()
                .contains("/usr/local/bin/agit commit --from-hook")
        );
    }

    /// A group agit alone occupies goes away with its entry once emptied — an empty shell in the
    /// configuration file is something that does no work, and the next person to read it believes
    /// a hook still runs.
    #[test]
    fn a_group_that_only_held_our_hook_goes_away_entirely() {
        let mut hooks = serde_json::json!({
            "Stop": [
                {"hooks": [{"type": "command", "command": "~/.local/bin/agit commit --from-hook"}]},
                {"hooks": [{"type": "command", "command": "/Users/me/bin/keep-me"}]}
            ]
        });
        assert_eq!(retire_hook(&mut hooks, "Stop", "commit --from-hook"), 1);
        let stop = hooks["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 1, "an emptied group is removed with it");
        assert_eq!(stop[0]["hooks"][0]["command"], "/Users/me/bin/keep-me");
    }

    /// Nothing in the retire table may collide with a hook still in service.
    #[test]
    fn nothing_retired_is_still_installed() {
        for (_, retired) in RETIRED_HOOKS {
            for (_, argv) in HOOKS {
                assert_ne!(
                    &argv.join(" ").as_str(),
                    retired,
                    "`{retired}` must not appear in both HOOKS and RETIRED_HOOKS"
                );
            }
        }
    }

    /// The entrypoint has to keep `import` and `new` apart for an agent that is *not* yet
    /// managed: a skill that only describes `new` sends it off to create an empty session
    /// instead of adopting the transcript it is already running in. The entrypoint sends a
    /// running conversation to `import` and its reference, and says `new` cannot take over; the
    /// import reference pins the discovery command, the adoption command and the lineage choice.
    #[test]
    fn skill_distinguishes_importing_current_session_from_starting_a_new_one() {
        let skill = include_str!("setup_skill.md");
        let new_cannot = "`agit new` cannot take over the session that is already running";
        assert!(skill.contains("adopt it with `agit import` (`import.md`)"));
        assert!(skill.contains(new_cannot));
        let import = include_str!("subskills/import.md");
        assert!(import.contains("agit status --check-missing"));
        assert!(
            import.contains(
                "agit import <session-id> --from <runtime> --repo <owner/repo> -b <branch>"
            )
        );
        assert!(import.contains("`agit import` links that existing transcript"));
        assert!(import.contains("--propose-lineage"));
        assert!(import.contains("pipes, JSON, CI and agent calls return choices without adopting"));
        assert!(import.contains(new_cannot));
    }

    /// A save turns a folder that was never on on, and the user's ruling (ledger 121, choice A)
    /// has the agent ask once afterwards whether new sessions there keep uploading, a no running
    /// `agit off` for that folder. A skill that only says the folder is now on leaves it uploading
    /// without the user ever being asked; one that sends the agent to `agit on` after a refusal
    /// undoes the user's no.
    #[test]
    fn skill_asks_once_after_a_save_turns_a_folder_on() {
        for text in [
            include_str!("setup_skill.md"),
            include_str!("subskills/save.md"),
        ] {
            assert!(text.contains("folders_turned_on[]"), "{text}");
            assert!(text.contains("ask once whether they"), "{text}");
            assert!(text.contains("`agit off --json <folder>`"), "{text}");
            assert!(text.contains("you do not ask again"), "{text}");
            assert!(text.contains("only when the user"), "{text}");
        }
    }

    #[test]
    fn marked_block_upsert_appends_then_replaces_in_place() {
        let dir = std::env::temp_dir().join(format!("agit-setup-test-{}", std::process::id()));
        let p = dir.join("AGENTS.md");
        // First append after existing content
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&p, "# my project\n").unwrap();
        assert_eq!(upsert_marked_block(&p, "rule A", "t").items, 1);
        let v1 = std::fs::read_to_string(&p).unwrap();
        assert!(v1.starts_with("# my project"));
        assert!(v1.contains("<!-- agit:begin -->\nrule A\n<!-- agit:end -->"));
        // A second upsert replaces in place, leaving no earlier rule behind
        upsert_marked_block(&p, "rule B", "t");
        let v2 = std::fs::read_to_string(&p).unwrap();
        assert!(v2.contains("rule B") && !v2.contains("rule A") && v2.starts_with("# my project"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn marker_count(text: &str) -> (usize, usize) {
        (
            text.matches(skill_bundle::BEGIN_MARKER).count(),
            text.matches(skill_bundle::END_MARKER).count(),
        )
    }

    /// When the section body carries its own markers, or the file already nests several layers,
    /// exactly one pair survives the upsert: an implementation replacing only up to "the first
    /// end" leaves the outer end behind and grows the file by a line on every run.
    #[test]
    fn marked_block_upsert_keeps_exactly_one_pair_of_markers() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("AGENTS.md");
        let section = include_str!("setup_agents_section.md");
        std::fs::write(&p, "# my project\n").unwrap();
        upsert_marked_block(&p, section, "t");
        upsert_marked_block(&p, section, "t");
        let v = std::fs::read_to_string(&p).unwrap();
        assert_eq!(marker_count(&v), (1, 1), "{v}");
        assert!(v.contains("Session version control (agit)"));

        // A body carrying its own pair does not become double-wrapped either.
        let wrapped = format!(
            "{}\n{}\n{}",
            skill_bundle::BEGIN_MARKER,
            section.trim(),
            skill_bundle::END_MARKER
        );
        upsert_marked_block(&p, &wrapped, "t");
        assert_eq!(marker_count(&std::fs::read_to_string(&p).unwrap()), (1, 1));

        // A file that has grown several marker layers collapses to one, with the text around it
        // left unchanged.
        std::fs::write(
            &p,
            format!(
                "# my project\n\n{b}\n{b}\nold\n{e}\n{e}\n{e}\n\n## after\n",
                b = skill_bundle::BEGIN_MARKER,
                e = skill_bundle::END_MARKER
            ),
        )
        .unwrap();
        upsert_marked_block(&p, "new", "t");
        let v = std::fs::read_to_string(&p).unwrap();
        assert_eq!(marker_count(&v), (1, 1), "{v}");
        assert!(v.starts_with("# my project"));
        assert!(v.contains("\nnew\n") && !v.contains("old"));
        assert!(v.trim_end().ends_with("## after"));
    }

    #[test]
    fn claude_skill_sync_writes_all_references_and_removes_stale_markdown() {
        let dir = std::env::temp_dir().join(format!("agit-skill-sync-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(install_skill_dir(&dir, "claude-code").succeeded());
        assert_eq!(
            std::fs::read_to_string(dir.join("SKILL.md")).unwrap(),
            skill_bundle::entrypoint()
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(skill_bundle::VERSION_FILE))
                .unwrap()
                .trim(),
            skill_bundle::version()
        );
        for (name, body) in skill_bundle::SUBSKILLS {
            assert_eq!(
                std::fs::read_to_string(
                    dir.join(skill_bundle::REFERENCES_DIR)
                        .join(format!("{name}.md"))
                )
                .unwrap(),
                *body
            );
        }
        std::fs::write(
            dir.join(skill_bundle::REFERENCES_DIR)
                .join("old-command.md"),
            "old",
        )
        .unwrap();
        install_skill_dir(&dir, "claude-code");
        assert!(
            !dir.join(skill_bundle::REFERENCES_DIR)
                .join("old-command.md")
                .exists()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_skill_install_keeps_legacy_inline_skill() {
        let dir = tempfile::tempdir().unwrap();
        // A regular file at the destination path makes every bundle write fail:
        // `dir/SKILL.md` cannot be created beneath a file.
        let blocked_dir = dir.path().join("skill");
        std::fs::write(&blocked_dir, "not a directory").unwrap();

        let legacy = dir.path().join("AGENTS.md");
        let original = format!(
            "before\n{}\n<!-- agit:skill-version:old -->\nold\n{}\nafter\n",
            skill_bundle::BEGIN_MARKER,
            skill_bundle::END_MARKER
        );
        std::fs::write(&legacy, &original).unwrap();

        let skill_report = install_skill_dir(&blocked_dir, "codex");
        assert!(!skill_report.succeeded());
        let mut cleanup_report = SetupReport::default();
        merge_legacy_cleanup(&mut cleanup_report, skill_report, || {
            remove_marked_block_if_versioned(
                &legacy,
                skill_bundle::BEGIN_MARKER,
                skill_bundle::END_MARKER,
                "legacy",
            )
        });
        assert_eq!(std::fs::read_to_string(legacy).unwrap(), original);
    }

    #[test]
    fn skill_paths_use_each_runtime_native_global_directory() {
        let home = Path::new("/tmp/agit-home");
        assert_eq!(
            skill_path_for_home(home, "claude-code"),
            home.join(".claude/skills/agit")
        );
        assert_eq!(
            skill_path_for_home(home, "codex"),
            home.join(".codex/skills/agit")
        );
        assert_eq!(
            skill_path_for_home(home, "opencode"),
            home.join(".config/opencode/skills/agit")
        );
        assert_eq!(
            skill_path_for_home(home, "cursor"),
            home.join(".cursor/skills/agit")
        );
    }

    #[test]
    fn codex_home_prefers_explicit_configuration_without_home() {
        let configured = Path::new("/tmp/configured-codex");
        let home = Path::new("/tmp/agit-home");
        assert_eq!(
            codex_home_for(None, Some(configured)),
            Some(configured.to_path_buf())
        );
        assert_eq!(codex_home_for(Some(home), None), Some(home.join(".codex")));
        assert_eq!(codex_home_for(None, None), None);
    }

    #[test]
    fn legacy_inline_skill_removal_preserves_surrounding_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        let text = format!(
            "before\n{}\n<!-- agit:skill-version:old -->\nold\n{}\nafter\n",
            skill_bundle::BEGIN_MARKER,
            skill_bundle::END_MARKER
        );
        std::fs::write(&path, text).unwrap();
        assert_eq!(
            remove_marked_block_if_versioned(
                &path,
                skill_bundle::BEGIN_MARKER,
                skill_bundle::END_MARKER,
                "legacy"
            )
            .items,
            1
        );
        let result = std::fs::read_to_string(path).unwrap();
        assert_eq!(result, "before\nafter\n");
    }

    #[test]
    fn json_mcp_upsert_preserves_other_servers() {
        let dir = std::env::temp_dir().join(format!("agit-setup-mcp-{}", std::process::id()));
        let p = dir.join("mcp.json");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&p, r#"{"mcpServers":{"other":{"command":"x"}}}"#).unwrap();
        let n = upsert_json_mcp(
            &p,
            "mcpServers",
            "agit",
            serde_json::json!({"command":"agit","args":["mcp"]}),
        );
        assert_eq!(n.items, 1);
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert!(doc.pointer("/mcpServers/agit").is_some());
        assert!(doc.pointer("/mcpServers/other").is_some());
        // Idempotent: a second call changes nothing
        assert_eq!(
            upsert_json_mcp(&p, "mcpServers", "agit", serde_json::json!({})).items,
            1
        );
        // Empty and whitespace-only placeholder files initialize an object; non-empty invalid JSON is refused.
        for empty in ["", "  \n\t"] {
            std::fs::write(&p, empty).unwrap();
            let report = upsert_json_mcp(
                &p,
                "mcpServers",
                "agit",
                serde_json::json!({"command":"agit","args":["mcp"]}),
            );
            assert!(report.succeeded());
            let doc: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
            assert_eq!(doc["mcpServers"]["agit"]["command"], "agit");
        }
        std::fs::write(&p, "{broken").unwrap();
        assert!(!upsert_json_mcp(&p, "mcpServers", "agit", serde_json::json!({})).succeeded());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{broken");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_mcp_paths_roundtrip_without_toml_escape_interpretation() {
        for exe in [
            r"C:\Users\synthetic\agit.exe",
            r"C:\tools\agit.exe",
            "C:\\quoted\\\"agit\".exe",
            "line\ncarriage\rtab\tcontrol\u{1f}\\agit",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("config.toml");
            assert!(upsert_codex_mcp(&path, exe).succeeded());
            let installed = std::fs::read_to_string(&path).unwrap();
            let doc: toml::Table = installed.parse().unwrap();
            assert_eq!(doc["mcp_servers"]["agit"]["command"].as_str(), Some(exe));
            assert_eq!(
                doc["mcp_servers"]["agit"]["args"].as_array().unwrap(),
                &[toml::Value::String("mcp".into())]
            );
            assert!(upsert_codex_mcp(&path, "changed").succeeded());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), installed);
        }
    }

    #[test]
    fn codex_mcp_registration_uses_keys_and_preserves_unrelated_values() {
        for original in [
            "# [mcp_servers.agit] is only a comment\nmodel = 'SYNTHETIC'\n[mcp_servers.other]\ncommand = 'other'\n",
            "mcp_servers = { other = { command = 'other' } }\nmodel = 'SYNTHETIC'\n",
            "['mcp_servers']\nother = { command = 'other' }\n",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("config.toml");
            std::fs::write(&path, original).unwrap();
            let expected: toml::Table = original.parse().unwrap();
            assert!(upsert_codex_mcp(&path, "synthetic-agit").succeeded());
            let mut actual: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
            let entry = actual["mcp_servers"]
                .as_table_mut()
                .unwrap()
                .remove("agit")
                .unwrap();
            assert_eq!(entry["command"].as_str(), Some("synthetic-agit"));
            assert_eq!(actual, expected);
        }
        for original in [
            "['mcp_servers'.'agit']\ncommand = 'user-choice'\n# retained\n",
            "mcp_servers = { agit = { command = 'user-choice' } }\n# retained\n",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("config.toml");
            std::fs::write(&path, original).unwrap();
            assert!(upsert_codex_mcp(&path, "replacement").succeeded());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
    }

    #[test]
    fn codex_mcp_refuses_unreadable_invalid_or_non_table_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        for bytes in [
            b"model = [\n".as_slice(),
            b"mcp_servers = 'user-data'\n".as_slice(),
            b"[mcp_servers]\nagit = 'user-data'\n".as_slice(),
            b"[mcp_servers.agit]\ncommand = 'x'\nmodel = [\n".as_slice(),
            &[0xff, 0xfe],
        ] {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(upsert_codex_mcp(&path, "agit").failures, 1);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(upsert_codex_mcp(&path, "agit").failures, 1);
        assert!(path.is_dir());
        assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0);
    }
}
