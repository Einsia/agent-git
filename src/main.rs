//! agit entry point.
//!
//! Does exactly three things: restore SIGPIPE, parse the subcommand, dispatch to the matching
//! file under `commands/`. No business logic belongs here.
//!
//! The command groups map one-to-one onto the PRD's "command overview":
//!
//! ```text
//! Auth        login · logout · whoami · config
//! Repos       init · clone · run · repo (create/list/info/visibility/collab/invite/rename/delete/path)
//! Adoption    import · status · switch · branch
//! Recording   commit · tag
//! Inspection  log · show · diff · view
//! Fork/resume fork · new · resume
//! Merging     merge · cherry-pick · revert
//! Remotes     push · pull · fetch
//! Find/share  search · share · privacy · pr
//! Export/ops  export · scan · setup · doctor
//! ```

use agit::commands::{self, Cli, Commands};
use std::process::exit;

fn main() {
    // git-parity: the Rust runtime ignores SIGPIPE by default, so in `agit log | head` the first
    // println! after the pipe closes panics (exit code 101). Restore the default disposition
    // before any output.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    // Before anything else: a child of another build must do nothing at all.
    agit::infra::own_image::refuse_foreign_parent();
    agit::infra::background::keep_inherited_handles_private();
    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    // SAFETY: no threads or helper processes have started on this entry path.
    if let Some(code) = unsafe { commands::hooks::relay_entry(&raw_args) } {
        exit(code);
    }
    if let Some(code) = agit::domain::privacy::bench::entry(&raw_args) {
        exit(code);
    }
    if let Some(code) = agit::domain::privacy::worker::entry(&raw_args) {
        exit(code);
    }
    if raw_args
        .get(1)
        .is_some_and(|arg| arg == "__prepare-session-local-v1" || arg == "__record-pi-local-v1")
    {
        if agit::infra::git_runtime::initialize().is_err() {
            exit(4);
        }
        if let Some(code) = agit::domain::privacy_git::local_preparation_entry(&raw_args) {
            exit(code);
        }
    }
    if let Some(code) = agit::domain::privacy_git::compaction_entry(&raw_args) {
        exit(code);
    }
    // Metadata inspection must enter before Git extraction or telemetry touches local state.
    // Parse failures carrying this option must be equally inert; a literal operand on another
    // valid command does not select the inspection path.
    if raw_args.iter().any(|arg| {
        arg == "--storage"
            || arg == "diagnose-source"
            || arg
                .to_str()
                .is_some_and(|arg| arg.starts_with("--storage="))
    }) {
        match <Cli as clap::Parser>::try_parse_from(&raw_args) {
            Ok(Cli {
                command: Some(Commands::Doctor(args)),
                ..
            }) if args.storage.is_some() => exit(run(raw_args)),
            Ok(Cli {
                command:
                    Some(Commands::Project(commands::project::Args {
                        action: commands::project::Action::DiagnoseSource { .. },
                    })),
                ..
            }) => {
                unsafe {
                    std::env::set_var("GIT_NO_LAZY_FETCH", "1");
                    std::env::set_var("GIT_ALLOW_PROTOCOL", "");
                    std::env::set_var("GIT_OPTIONAL_LOCKS", "0");
                }
                exit(run(raw_args));
            }
            Err(_) => exit(run(raw_args)),
            _ => {}
        }
    }
    // The private transport worker forwards packets without local Git or store state.
    let transport_worker = raw_args.len() == 3 && raw_args[1] == "rc" && raw_args[2] == "tunnel";
    if !transport_worker && let Err(error) = agit::infra::git_runtime::initialize() {
        let code = agit::ExitCode::Precondition.as_i32();
        if raw_args.iter().any(|arg| arg == "--json") {
            exit(commands::json::emit_rejection_version(
                &commands::json::command_from_argv(&raw_args),
                commands::json::Version::from_argv(&raw_args),
                code,
                &format!("{error:#}"),
                Vec::new(),
            ));
        }
        eprintln!("{error:#}");
        exit(code);
    }
    let telemetry_restart = std::env::var(agit::telemetry::RESTART_ENV).ok();
    // Consume invocation state before helpers or the requested command can inherit it.
    unsafe { std::env::remove_var(agit::telemetry::RESTART_ENV) };
    if let Some(code) = commands::status::native_observation_worker(&raw_args) {
        exit(code);
    }
    if raw_args.len() == 2 && raw_args[1] == "--internal-telemetry-flush" {
        let _ = agit::telemetry::transport::flush();
        return;
    }
    if raw_args
        .get(1)
        .is_some_and(|arg| arg == "--internal-install-completed")
        && (raw_args.len() == 2 || (raw_args.len() == 3 && raw_args[2] == "--defer-notice"))
    {
        let _ = agit::telemetry::acquisition::installed(raw_args.len() == 3);
        return;
    }
    if raw_args.len() == 3 && raw_args[1] == "--internal-install-stage" {
        if let Some(raw) = raw_args[2].to_str() {
            let _ = agit::telemetry::installation::record(raw);
        }
        return;
    }
    agit::telemetry::begin(&raw_args, telemetry_restart.as_deref());
    let hook = hook_invocation(&raw_args);
    let mut code = run(raw_args);
    // Hook runtimes read exit 2 as "block, and hand stderr to the model". No outcome of a hook
    // means that, so a usage failure leaves a hook as a plain failure.
    if hook && code == agit::ExitCode::Usage.as_i32() {
        code = agit::ExitCode::Failure.as_i32();
    }
    agit::domain::privacy::service::shutdown();
    agit::telemetry::finish(code);
    exit(code);
}

/// Whether a runtime started this process as a hook. Judged from argv before parsing, so an
/// argument this build cannot parse is still a hook's failure: every hook command agit writes
/// starts with `hooks`, and the retired Stop hook is `commit --from-hook`.
fn hook_invocation(raw_args: &[std::ffi::OsString]) -> bool {
    match raw_args.get(1).and_then(|arg| arg.to_str()) {
        Some("hooks") => true,
        Some("commit") => raw_args.iter().any(|arg| arg == "--from-hook"),
        _ => false,
    }
}

fn run(raw_args: Vec<std::ffi::OsString>) -> i32 {
    let skip_update = std::env::var_os(commands::upgrade::RESTART_ENV).is_some();
    // Consume the restart marker before any command can pass its environment to another CLI.
    unsafe { std::env::remove_var(commands::upgrade::RESTART_ENV) };
    let json_hint = raw_args.iter().any(|arg| arg == "--json");
    let json_version_hint = commands::json::Version::from_argv(&raw_args);
    let cli = match <Cli as clap::Parser>::try_parse_from(raw_args.clone()) {
        Ok(cli) => cli,
        Err(error) => {
            agit::telemetry::observe(agit::telemetry::Observation::Stage("parse"));
            agit::telemetry::observe(agit::telemetry::Observation::Parse(error.kind()));
            use clap::error::ErrorKind;
            if json_hint
                && !matches!(
                    error.kind(),
                    ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
                )
            {
                return commands::json::emit_parse_error_version(
                    commands::json::command_from_argv(&raw_args),
                    json_version_hint,
                    error.exit_code(),
                    &error.to_string(),
                );
            }
            let code = error.exit_code();
            let _ = error.print();
            return code;
        }
    };
    let json_version = cli.json_version.unwrap_or_default();
    let json = cli.command.as_ref().map_or(cli.json, |command| {
        commands::json_requested(cli.json, command)
    });
    if cli.json_version.is_some() && !json {
        let error = <Cli as clap::CommandFactory>::command().error(
            clap::error::ErrorKind::MissingRequiredArgument,
            "--json-version requires --json",
        );
        agit::telemetry::observe(agit::telemetry::Observation::Stage("parse"));
        let code = error.exit_code();
        let _ = error.print();
        return code;
    }
    if cli.no_color {
        unsafe { std::env::set_var("NO_COLOR", "1") };
    }
    if cli.yes {
        unsafe { std::env::set_var("AGIT_YES", "1") };
    }
    if cli.quiet {
        unsafe { std::env::set_var("AGIT_QUIET", "1") };
    }
    // Three states: a flag that is given states its position, an absent flag writes nothing —
    // writing nothing and writing "0" are different things, and the latter overrides the AGIT_TUI
    // the user exported themselves.
    if cli.tui {
        unsafe { std::env::set_var("AGIT_TUI", "1") };
    }
    if cli.no_tui {
        unsafe { std::env::set_var("AGIT_TUI", "0") };
    }
    // `--json` turns the TUI off, and **overrides `--tui`** — so it is written after it.
    //
    // The fourth entry test has no `AGIT_JSON` environment variable to read: JSON is a parameter
    // passed down through `dispatch`. Without this line, `agit --json <cmd>` opens the full-screen
    // interface in a terminal while `json::capture` is collecting its stdout into the JSON
    // envelope — a screenful of escape sequences poured into it.
    //
    // The global flag is enough: the subcommand-level forms `scan --json` / `view --json` have no
    // TUI entry point. Once they do, this has to follow `json_requested` instead.
    if cli.json {
        unsafe { std::env::set_var("AGIT_TUI", "0") };
    }

    // Bare `agit` shows the overview. Only an explicit `--tui` still opens the session picker.
    let command = match cli.command {
        None if !cli.tui => Some(Commands::Overview),
        command => command,
    };
    let Some(command) = command else {
        // No subcommand: **arbitrate first, then decide whether to touch the store**.
        //
        // Only actually entering the interface needs the cd and the startup migration. In a pipe,
        // in CI and in an agent session this command takes clap's help path and exits, and in this
        // binary that is a parse error — it happens before any store access. Migrating first puts
        // migration warnings ahead of the help and pays for a full scan on a command that does
        // nothing.
        match agit::tui::should_enter() {
            agit::tui::Verdict::Enter => {
                if !skip_update {
                    commands::upgrade::maybe_startup_nudge("resume");
                }
                if let Some(code) =
                    prepare_startup(cli.directory.as_deref(), Startup::Migrate, || {
                        commands::migration::Reads::Every
                    })
                {
                    return code;
                }
                return dispatch(Commands::Resume(Default::default()), false);
            }
            verdict => return bare_help(verdict, cli.json, json_version),
        }
    };

    // The JSON path moves the cd and the startup migration inside the envelope: migration
    // warnings are part of this output too, and left outside the envelope they become bare text
    // ahead of the JSON that the consumer cannot parse.
    if !json && matches!(&command, Commands::Push(args) if args.audit) {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            agit::ui::error(
                "push --audit requires an interactive terminal for review and final confirmation",
            );
            exit(agit::ExitCode::Interactive.as_i32());
        }
        if let Err(error) = commands::push::check_audit_environment() {
            agit::ui::error(&error.to_string());
            exit(agit::ExitCode::Usage.as_i32());
        }
    }
    let command_name = commands::command_name(&command);
    let startup = startup_for(&command);
    if json && let Some(reason) = commands::json::incompatible(&command) {
        agit::telemetry::observe(agit::telemetry::Observation::Stage("json_admission"));
        return commands::json::emit_rejection_version(
            command_name,
            json_version,
            agit::ExitCode::Interactive.as_i32(),
            reason,
            if json_version == commands::json::Version::V2 {
                commands::json::incompatible_fixes(
                    &command,
                    cli.directory.as_deref(),
                    &[
                        ("--yes", cli.yes),
                        ("--quiet", cli.quiet),
                        ("--no-color", cli.no_color),
                        ("--no-tui", cli.no_tui),
                    ],
                )
            } else {
                Vec::new()
            },
        );
    }
    // Admitted commands report updates outside JSON capture, keeping notices on process stderr.
    // A background upload has nobody to tell, and with automatic upload off asks the Hub nothing;
    // a sign-out that does not ask the Hub to revoke sends it nothing at all.
    if !skip_update
        && startup.allows_nudge()
        && !matches!(
            command,
            Commands::PushAutomatic(_)
                | Commands::Logout(commands::logout::Args {
                    local_only: true,
                    ..
                })
        )
    {
        commands::upgrade::maybe_startup_nudge(command_name);
    }
    // A hook's output reaches its runtime, and hooks run where setup already happened. The command
    // shows the notice itself once it has passed its checks, so a refused one says nothing.
    if !json
        && let Some(may_ask) = setup_notice(&command)
        && !hook_invocation(&raw_args)
    {
        commands::setup::presence::arm(may_ask);
    }
    if json {
        let directory = cli.directory.clone();
        let code = commands::json::capture_version(command_name, json_version, || {
            if let Some(code) = prepare_startup(directory.as_deref(), startup, || reads(&command)) {
                return code;
            }
            dispatch(command, true)
        });
        return code;
    }

    if let Some(code) = prepare_startup(cli.directory.as_deref(), startup, || reads(&command)) {
        return code;
    }
    dispatch(command, false)
}

/// Apply the working directory before inspecting storage. Read-only inspection must refuse
/// pending recovery without performing it; JSON callers keep failures inside their envelope.
fn prepare_startup(
    directory: Option<&std::path::Path>,
    startup: Startup,
    reads: impl FnOnce() -> commands::migration::Reads,
) -> Option<i32> {
    agit::telemetry::observe(agit::telemetry::Observation::Stage("startup"));
    if let Some(d) = directory
        && let Err(e) = std::env::set_current_dir(d)
    {
        agit::ui::error(&format!("cannot enter {}: {e}", d.display()));
        return Some(agit::ExitCode::Usage.as_i32());
    }
    let prepared = match startup {
        Startup::Inspect => commands::migration::check_readonly_startup(reads),
        Startup::Migrate | Startup::CaptureWorker => {
            commands::migration::migrate_startup().map(|_| ())
        }
        Startup::Finish => commands::migration::finish_interrupted(),
        Startup::ScopedDoctor
        | Startup::ScopedDiff
        | Startup::ScopedImport
        | Startup::ScopedReview
        | Startup::RemoteSearch
        | Startup::RemoteOrganization
        | Startup::LocalSearch
        | Startup::ScopedActivity
        | Startup::OfflineListing
        | Startup::StopAdmission
        | Startup::ToolDispatcher => Ok(()),
    };
    if let Err(e) = prepared {
        if let Some(interrupted) = e.downcast_ref::<commands::migration::Interrupted>() {
            agit::ui::error(&interrupted.to_string());
            agit::ui::hint(interrupted.step());
        } else {
            agit::ui::error(&format!("local storage preparation failed: {e:#}"));
            if let Some(step) = commands::migration::uninspectable_step(&e) {
                agit::ui::hint(&step);
            }
        }
        return Some(agit::ExitCode::Precondition.as_i32());
    }
    // A conversation can send the memory index its folder held when it started, so the first
    // process of a version that prepares local state, a hook's included, takes agit's old
    // sections out of every index. A read-only command changes no local state, so it doesn't.
    if matches!(
        startup,
        Startup::Migrate | Startup::CaptureWorker | Startup::Finish
    ) {
        commands::memory::sweep_once_per_version();
    }
    None
}

/// What a read-only command reads, asked only once a repository can't be inspected: status and
/// the overview read this folder's repositories, doctor names each one as a finding, and any
/// other command reads them all.
fn reads(command: &Commands) -> commands::migration::Reads {
    match command {
        // Repairing objects writes to the repository it names.
        Commands::Doctor(args) if args.repair_objects.is_none() => {
            commands::migration::Reads::Findings
        }
        Commands::Status(args) => commands::status::reads_here(args.repo.as_deref()),
        Commands::Overview => commands::status::reads_here(None),
        _ => commands::migration::Reads::Every,
    }
}

/// Commands that prepare local storage also judge existing project claims, once per machine. A
/// hook's output does not reach the user, so what was dropped is said by the next other command.
/// A listing changes nothing: a tool that polls it would otherwise take the judgement, and the
/// one notice of what it dropped, away from the user.
fn recheck_project_claims(command: &Commands) {
    match command {
        Commands::Hooks(_) if startup_for(command) == Startup::StopAdmission => {}
        Commands::Project(commands::project::Args {
            action: commands::project::Action::List,
        }) => {}
        Commands::Hooks(_)
        | Commands::Project(commands::project::Args {
            action: commands::project::Action::Capture { .. },
        }) => commands::project::recheck_claims(false),
        Commands::Project(_) => commands::project::recheck_claims(true),
        _ if startup_for(command) == Startup::Migrate => commands::project::recheck_claims(true),
        _ => {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Startup {
    Migrate,
    /// A project worker prepares deferred hook state without asking the version service.
    CaptureWorker,
    Inspect,
    /// The hook selects Archive, project capture or a direct claim before preparing storage.
    StopAdmission,
    /// The command validates its explicit local scope before inspecting recovery evidence.
    ScopedDoctor,
    ScopedDiff,
    /// Explicit import inspection checks only its selected local repository before discovery.
    ScopedImport,
    /// The front door's on, off and save finish what a command that stopped part-way left behind,
    /// never what a running one holds, and otherwise prepare nothing, like an explicit import.
    Finish,
    /// Review and guarded edits inspect recovery only after selecting their repository.
    ScopedReview,
    /// Search queries the Hub without inspecting or migrating local repositories.
    RemoteSearch,
    /// Organization invitations use explicit Hub targets and do not inspect local repositories.
    RemoteOrganization,
    /// Offline search must not run update checks or create migration/cache state.
    LocalSearch,
    /// Activity checks recovery only for the repository it reads locally; a Hub query reads none.
    ScopedActivity,
    /// Each dispatched tool prepares its own storage; the protocol parent has no local scope.
    ToolDispatcher,
    /// A listing read offline from one checkout's configuration prepares nothing: no migration,
    /// update check or claim judgement. It checks recovery for that checkout alone, so another
    /// repository's interrupted state never blocks it and the listing never writes.
    OfflineListing,
}

/// Whether a command carries the not-set-up notice, and if so whether it may put the question to
/// a person. The commands that carry it start or record capture, where "nothing is captured" is
/// what the person needs to know, and write local state by design; `login`, the first step a new
/// installation is pointed to, carries the line only, since its own sign-in flow holds the
/// terminal. The notice may write its record, so a read never carries it, and a command added
/// later carries it only once it is named here.
fn setup_notice(command: &Commands) -> Option<bool> {
    match command {
        Commands::On(_)
        | Commands::Save(_)
        | Commands::New(_)
        | Commands::Resume(_)
        | Commands::Run(_)
        | Commands::Commit(_) => Some(true),
        // A lineage proposal only previews.
        Commands::Import(args) if !args.propose_lineage => Some(true),
        Commands::Login(_) => Some(false),
        _ => None,
    }
}

impl Startup {
    fn allows_nudge(self) -> bool {
        !matches!(
            self,
            Self::ScopedDoctor
                | Self::ScopedImport
                | Self::Finish
                | Self::ScopedReview
                | Self::RemoteSearch
                | Self::RemoteOrganization
                | Self::LocalSearch
                | Self::ScopedActivity
                | Self::OfflineListing
                | Self::ToolDispatcher
                | Self::StopAdmission
                | Self::CaptureWorker
        )
    }
}

fn startup_for(command: &Commands) -> Startup {
    match command {
        Commands::Hooks(args)
            if matches!(
                args.action,
                Some(commands::hooks::Action::Settle { await_reply: false })
            ) =>
        {
            Startup::StopAdmission
        }
        Commands::Rc(args) if matches!(args.action, commands::rc::Action::Tunnel) => {
            Startup::ToolDispatcher
        }
        Commands::Rc(args) if matches!(args.action, commands::rc::Action::Local(_)) => {
            Startup::ToolDispatcher
        }
        Commands::Status(_) | Commands::Overview => Startup::Inspect,
        Commands::On(_) | Commands::Off(_) | Commands::Save(_) => Startup::Finish,
        Commands::Project(commands::project::Args {
            action:
                commands::project::Action::Capture { .. } | commands::project::Action::Recover { .. },
        }) => Startup::CaptureWorker,
        Commands::Project(_) => Startup::ScopedImport,
        Commands::Search(args) if args.local => Startup::LocalSearch,
        Commands::Search(_) => Startup::RemoteSearch,
        Commands::Org(_) => Startup::RemoteOrganization,
        Commands::Activity(_) => Startup::ScopedActivity,
        Commands::Remote(_) => Startup::OfflineListing,
        Commands::Mcp(_) => Startup::ToolDispatcher,
        // A relay touches only its own message queue.
        Commands::Hooks(args)
            if matches!(args.action, Some(commands::hooks::Action::Relay { .. })) =>
        {
            Startup::ToolDispatcher
        }
        Commands::Diff(args) if args.range.is_none() => Startup::ScopedDiff,
        // Moving a worktree back is how a repository the read-only check can't inspect is
        // repaired, so that check never stands in front of it.
        Commands::Doctor(args)
            if args.storage.is_some()
                || args.repo.is_some()
                || args.repair_permissions.is_some()
                || args.repair_worktrees.is_some() =>
        {
            Startup::ScopedDoctor
        }
        Commands::Doctor(_) => Startup::Inspect,
        Commands::Show(args)
            if args.raw
                && args.log_only
                && args
                    .target
                    .as_deref()
                    .is_some_and(|target| target.contains('@')) =>
        {
            Startup::ScopedReview
        }
        Commands::Scan(args) if args.sensitive => Startup::ScopedReview,
        Commands::Push(args) if args.audit => Startup::ScopedReview,
        Commands::Revert(args) if args.expected_head.is_some() => Startup::ScopedReview,
        Commands::Import(args) if commands::import::needs_readonly_startup(args) => {
            Startup::ScopedImport
        }
        _ => Startup::Migrate,
    }
}

/// What to do when no subcommand is given and the interface is **not** entered.
///
/// The branch that enters the interface sits at the call site: it has to cd and run the startup
/// migration first, and this path must not touch the store. It prints the help, which is what
/// `arg_required_else_help` does: in a pipe, in CI and in an agent session, `agit`'s output is
/// unchanged down to the byte.
fn bare_help(verdict: agit::tui::Verdict, json: bool, version: commands::json::Version) -> i32 {
    match verdict {
        // `--tui` asks for the interface explicitly and there is no terminal: error out, do not
        // silently degrade into a help page. A silent degradation lets a script believe the flag
        // took effect.
        agit::tui::Verdict::NoTerminal => return agit::ExitCode::Interactive.as_i32(),
        agit::tui::Verdict::Explain(note) => agit::tui::warn_skipped(&note),
        agit::tui::Verdict::Enter | agit::tui::Verdict::Skip => {}
    }
    // clap prints the help itself.
    //
    // A hand-written `print_help()` has the same content, but clap's `arg_required_else_help` goes
    // down the **error** channel: stderr, exit code 2. Printing it here writes stdout instead, so
    // `agit 2>/dev/null` turns from "prints nothing" into "prints the whole help". Behavior on the
    // pipe side must not change by a single byte, so reuse clap's own path rather than reproducing
    // its output. A `--json` consumer reads an envelope, not a screenful of help text.
    //
    // With the subcommand required, `agit --json` is itself a parse failure and the block at the
    // top of `main` wraps it into a `parse_error` envelope. With the subcommand optional it parses
    // **successfully**, that path is bypassed entirely, and the caller gets text it cannot parse.
    //
    // So this branch takes the definition that requires a subcommand and parses the real argv with
    // it, which yields exactly that error. The help branch cannot do the same: for a person
    // sitting at a terminal the subcommand really is optional, and a usage line reading
    // `<COMMAND>` is a lie.
    if json {
        let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
        let mut strict = agit::commands::cli_def().subcommand_required(true);
        let code = match strict.try_get_matches_from_mut(&argv) {
            Err(e) => commands::json::emit_parse_error_version(
                commands::json::command_from_argv(&argv),
                version,
                e.exit_code(),
                &e.to_string(),
            ),
            // Impossible: this definition requires a subcommand, and reaching here means there
            // is none.
            Ok(_) => agit::ExitCode::Usage.as_i32(),
        };
        return code;
    }

    let mut cmd = agit::commands::cli_def().arg_required_else_help(true);
    match cmd.try_get_matches_from_mut(["agit"]) {
        Err(e) => {
            let _ = e.print();
            e.exit_code()
        }
        // Impossible: with no subcommand this definition always raises that error. Reaching here
        // anyway counts as a usage error.
        Ok(_) => agit::ExitCode::Usage.as_i32(),
    }
}

/// The dispatch table. Deliberately too boring to get wrong — every change lives in the file
/// being called.
fn dispatch(cmd: Commands, json: bool) -> i32 {
    let metadata_only = matches!(&cmd, Commands::Doctor(args) if args.storage.is_some())
        || matches!(
            &cmd,
            Commands::Project(commands::project::Args {
                action: commands::project::Action::DiagnoseSource { .. }
            })
        );
    if !metadata_only
        && !matches!(
            cmd,
            Commands::Hooks(_) | Commands::Setup(_) | Commands::Skill(_)
        )
    {
        commands::setup::refresh_claude_relay();
    }
    agit::telemetry::observe(agit::telemetry::Observation::Stage("dispatch"));
    if !metadata_only {
        recheck_project_claims(&cmd);
    }
    // A folder's upload that is due to be tried again starts its worker from the front door's
    // commands there, for a worker that was stopped or a computer that slept through the try.
    if matches!(
        cmd,
        Commands::Status(_) | Commands::Overview | Commands::On(_) | Commands::Save(_)
    ) && let Ok(cwd) = std::env::current_dir()
    {
        commands::project::start_due_retries_here(&cwd);
    }
    let _echo = (!metadata_only).then(|| commands::echo::Invocation::enter(&cmd, json));
    let result = match cmd {
        Commands::On(a) => commands::front::on::on(a),
        Commands::Off(a) => commands::front::on::off(a),
        Commands::Save(a) => commands::front::save::run(a),
        Commands::Overview => commands::front::overview::run(),
        Commands::Login(a) => commands::login::run(a),
        Commands::Rc(a) => commands::rc::run(a),
        Commands::Logout(a) => commands::logout::run(a),
        Commands::Whoami(a) => commands::whoami::run(a, json),
        Commands::Config(a) => commands::config::run(a),

        Commands::Init(a) => commands::init::run(a),
        Commands::Clone(a) => commands::clone::run(a),
        Commands::Run(a) => commands::run::run(a),
        Commands::Repo(a) => commands::repo::run(a),
        Commands::Org(a) => commands::org::run(a, json),

        Commands::Import(a) => commands::import::run_with_output(a, json),
        Commands::Project(a) => commands::project::run(a),
        Commands::Status(a) => commands::status::run(a),
        Commands::Memory(a) => commands::memory::run(a),
        Commands::Distill(a) => commands::memory::run_distill(a),
        Commands::Branch(a) => commands::branch::run(a),

        Commands::Commit(a) => commands::commit::run(a),
        Commands::File(a) => commands::file::run(a),
        Commands::Tag(a) => commands::tag::run(a),

        Commands::Log(a) => commands::log::run(a),
        Commands::Show(a) => commands::show::run(a),
        Commands::Diff(a) => commands::diff::run(a),
        Commands::View(a) => commands::view::run(a),

        Commands::Fork(a) => commands::fork::run(a),
        Commands::New(a) => commands::new::run(a),
        Commands::Resume(a) => commands::resume::run(a),

        Commands::Merge(a) => commands::merge::run(a),
        Commands::CherryPick(a) => commands::cherry_pick::run(a),
        Commands::Revert(a) => commands::revert::run(a),

        Commands::Push(a) => commands::push::run(a),
        Commands::PushAutomatic(a) => commands::push::run_automatic(a),
        Commands::Fetch(a) => commands::fetch::run(a),
        Commands::Pull(a) => commands::pull::run(a),
        Commands::Remote(a) => commands::remote::run(a),

        Commands::Search(a) => commands::search::run(*a),
        Commands::Activity(a) => commands::activity::run(*a),
        Commands::Month(a) => commands::month::run(a),
        Commands::Share(a) => commands::share::run(a),
        Commands::Privacy(a) => commands::privacy::run(a),
        Commands::Pr(a) => commands::pr::run(a),

        Commands::Export(a) => commands::export::run(a),
        Commands::Scan(a) => commands::scan::run(a),
        Commands::Secrets(a) => commands::secret_vault::run(a),
        Commands::Repair(a) => commands::repair::run(a),
        Commands::Setup(a) => commands::setup::run(a),
        Commands::Skill(a) => commands::skill::archive(a),
        Commands::Upgrade(a) => commands::upgrade::run(a),
        Commands::Doctor(a) => commands::doctor::run(a),
        Commands::Hooks(a) => commands::hooks::run(a),
        Commands::Mcp(a) => commands::mcp::run(a),
    };

    match result {
        Ok(code) => code.as_i32(),
        Err(e) if e.is::<commands::Cancelled>() => {
            println!("{}", commands::Cancelled::MESSAGE);
            agit::ExitCode::Ok.as_i32()
        }
        Err(e) => {
            commands::fix::register_terminal_error(&e);
            agit::ui::error(&commands::terminal_error_message(&e));
            if let Some(hinted) = e.downcast_ref::<commands::Hinted>() {
                agit::ui::hint(&hinted.hint);
            }
            // A repository a command inspects that another command left part-way names its step.
            if let Some(step) = commands::migration::interrupted_step(&e) {
                agit::ui::hint(step);
            }
            if let Some(step) = commands::migration::uninspectable_step(&e) {
                agit::ui::hint(&step);
            }
            // An unwritable home or a held lock carries its own next steps, including that a
            // lock file must not be deleted while its holder runs.
            for hint in agit::infra::local_state::hints(&e) {
                agit::ui::hint(&hint);
            }
            commands::terminal_error_code(&e, agit::ExitCode::Failure).as_i32()
        }
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;
    use clap::Parser;

    /// The not-set-up notice is carried by the commands that start or record capture, login only
    /// as a line, and by no read: a read that carried it would write its record where the state
    /// must stay as it was, and a login that asked would interrupt its own sign-in.
    #[test]
    fn only_capture_commands_and_login_carry_the_setup_notice() {
        let notice = |arguments: &[&str]| {
            setup_notice(&Cli::try_parse_from(arguments).unwrap().command.unwrap())
        };
        for arguments in [
            &["agit", "on"][..],
            &["agit", "save"],
            &["agit", "new"],
            &["agit", "resume"],
            &["agit", "run", "me/repo@work"],
            &["agit", "commit"],
            &["agit", "import", "abc", "--into", "me/repo@work"],
        ] {
            assert_eq!(notice(arguments), Some(true), "{arguments:?}");
        }
        assert_eq!(notice(&["agit", "login"]), Some(false));
        for arguments in [
            &["agit", "status"][..],
            &["agit", "show", "me/repo@work"],
            &["agit", "log", "me/repo@work"],
            &["agit", "whoami"],
            &["agit", "doctor"],
            &["agit", "diff"],
            &["agit", "fetch"],
            &["agit", "setup"],
            &[
                "agit",
                "import",
                "abc",
                "--from",
                "claude-code",
                "--into",
                "me/repo@work",
                "--propose-lineage",
            ],
        ] {
            assert_eq!(notice(arguments), None, "{arguments:?}");
        }
    }

    #[test]
    fn desktop_protocol_commands_do_not_migrate_unrelated_repositories() {
        for action in ["start", "status", "bridge", "catalog"] {
            let cli = Cli::try_parse_from(["agit", "rc", "local", action]).unwrap();
            let startup = startup_for(&cli.command.unwrap());
            assert_eq!(startup, Startup::ToolDispatcher);
            assert!(!startup.allows_nudge());
        }
    }

    #[test]
    fn audited_push_defers_storage_and_never_admits_an_update_nudge() {
        for arguments in [
            vec!["agit", "push", "me/repo@work", "--audit"],
            vec!["agit", "push", "me/repo@work", "--audit", "--dry-run"],
            vec!["agit", "--yes", "push", "me/repo@work", "--audit"],
        ] {
            let cli = Cli::try_parse_from(arguments).unwrap();
            let startup = startup_for(&cli.command.unwrap());
            assert_eq!(startup, Startup::ScopedReview);
            assert!(!startup.allows_nudge());
        }
        let ordinary = Cli::try_parse_from(["agit", "push", "me/repo@work"]).unwrap();
        assert_eq!(startup_for(&ordinary.command.unwrap()), Startup::Migrate);
    }

    #[test]
    fn explicit_raw_log_review_skips_global_migration_and_nudges() {
        let cli = Cli::try_parse_from([
            "agit",
            "show",
            "audit/source@0123456789012345678901234567890123456789",
            "--log-only",
            "--raw",
            "--no-tui",
        ])
        .unwrap();
        let startup = startup_for(&cli.command.unwrap());
        assert_eq!(startup, Startup::ScopedReview);
        assert!(!startup.allows_nudge());
        for args in [
            vec!["agit", "show", "audit/source@main", "--raw"],
            vec!["agit", "show", "audit/source@main", "--log-only"],
            vec!["agit", "show", "--raw", "--log-only"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert_eq!(startup_for(&cli.command.unwrap()), Startup::Migrate);
        }
    }

    /// Listing remotes is offline: a development build never checks for updates, so only this
    /// classification shows that a release build would not ask the version service either.
    #[test]
    fn listing_remotes_neither_prepares_storage_nor_checks_for_updates() {
        for arguments in [
            vec!["agit", "remote"],
            vec!["agit", "--json", "remote", "-v", "a/b"],
        ] {
            let cli = Cli::try_parse_from(arguments).unwrap();
            let startup = startup_for(&cli.command.unwrap());
            assert_eq!(startup, Startup::OfflineListing);
            assert!(!startup.allows_nudge());
        }
    }

    #[test]
    fn mcp_defers_storage_and_nudges_to_each_tool() {
        let cli = Cli::try_parse_from(["agit", "mcp"]).unwrap();
        let startup = startup_for(&cli.command.unwrap());
        assert_eq!(startup, Startup::ToolDispatcher);
        assert!(!startup.allows_nudge());
        let commit = Cli::try_parse_from(["agit", "commit"]).unwrap();
        assert_eq!(startup_for(&commit.command.unwrap()), Startup::Migrate);
    }

    #[test]
    fn local_search_never_admits_a_startup_nudge_before_validation_or_login() {
        for arguments in [
            vec!["agit", "search", "--local", "needle"],
            vec!["agit", "search", "--local", "--counts", "needle"],
            vec!["agit", "search", "--local", "--query", "\"\""],
            vec!["agit", "--quiet", "search", "--local", "needle"],
            vec!["agit", "--json", "search", "--local", "needle"],
        ] {
            let cli = Cli::try_parse_from(arguments).unwrap();
            let startup = startup_for(&cli.command.unwrap());
            assert_eq!(startup, Startup::LocalSearch);
            assert!(
                !startup.allows_nudge(),
                "TTY and production mode cannot admit a local update request"
            );
        }
        let remote = Cli::try_parse_from(["agit", "search", "needle"]).unwrap();
        let startup = startup_for(&remote.command.unwrap());
        assert_eq!(startup, Startup::RemoteSearch);
        assert!(
            !startup.allows_nudge(),
            "remote search leaves update checks outside its request path"
        );
    }
}
