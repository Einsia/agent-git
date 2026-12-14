//! `agit commit` — settle: the content the live transcript appended since the last settlement,
//! cut at user turns into turn commits (one per turn).
//!
//! # Semantics (item by item against the PRD's "Recording" section)
//!
//! * The message is the turn's **first line of user prompt** (truncated to 72 characters).
//! * Every commit updates the VIEW on its own (recognizing a compact the harness did itself).
//! * Boundaries fall only at real user speech, leaving no dangling `tool_use`.
//! * **An in-flight trailing turn does not settle** — there is no half-turn commit. "In
//!   flight" has two forms: only a user prompt, with no reply of any kind yet; or a tool call the
//!   agent started whose output has not arrived (when the agent runs `agit commit` from inside a
//!   turn, that call is the open one). Both stay in the runtime until the next settlement, see
//!   [`in_flight_tail`]. A runtime that records where its executions complete (a Claude Code
//!   terminal reply, a Codex `task_complete`) settles up to the last completion only.
//! * **One user turn can land as several commits.** The agent can keep working after a
//!   completion without a new prompt — a background task's notification wakes it, a goal turn
//!   continues. History is never amended, so that work lands as a further commit carrying the
//!   same turn ordinal, on top of the first. `<ref>#n` names the whole turn (its last commit),
//!   and `agit log` marks the later commits with `+n`.
//! * When the content is unchanged, print "nothing new since <version>" and exit 0.
//! * `--milestone` annotates the last commit with a phase summary, `--tag` also tags it,
//!   `--code` additionally makes one commit in the cwd's code repo and records the new sha as
//!   the code anchor.
//! * The `-m` form is legal only when there are no new turns and only shared files
//!   (memory/skills/AGENTS.md...) changed; it lands one file commit, and the message is required.
//! * Ordinary `--from-hook` settlement stays quiet during a merge transaction. Archive hooks
//!   retain exploration until landing and report failures instead of acknowledging lost evidence.
//!
//! # Two settlement modes
//!
//! * **Native continuation** (after `import` adopts it, work continues in the original harness):
//!   the live transcript must carry the committed content as its prefix (the content continuity
//!   check), with the increment at the tail. The baseline is the committed content itself.
//! * **Materialized baseline** (`run`/`resume`/`fork` installs the VIEW into a runtime, which
//!   mints a new id): the link records the byte baseline and the hash at the moment of
//!   materialization; settlement reads only the bytes appended **after** that baseline. Checking
//!   the baseline region (still verbatim, never written non-append) is doctor's job; settlement
//!   refuses outright on a hash mismatch — the provenance of those bytes is branch history, and
//!   they cannot pretend to be something else.
//!
//! # Requires sign-in, but sends no network request itself
//!
//! A commit's author fields (git user.name/email) come from the credentials and cannot be
//! backfilled, so the check runs up front instead of failing halfway through.

pub(crate) mod archive;
mod continuation;
mod large_native;
pub(super) use large_native::CheckpointedImport;
mod native;

use super::CmdResult;
use crate::adapter::{EventKind, OpenCall, Session};
use crate::domain::link::{self, Link};
use crate::domain::mergetx;
use crate::domain::meta::{self, Completeness, Kind, Meta};
use crate::domain::privacy_recovery::RecoveredSnapshot;
use crate::domain::repo::{self, Repo};
use crate::domain::storage;
use crate::domain::store::Store;
use crate::domain::transcript::{self, Continuity};
use crate::infra::credentials;
use crate::{ExitCode, ui};
use anyhow::Context as _;
use clap::Args as ClapArgs;
use std::path::Path;

/// Private handoff from the strict RC commit entry point to its supervisor.
/// The file is written only after a real transcript settlement has published
/// its branch ref; a zero exit without this result is therefore a true no-op.
/// The refusal of a settlement whose native transcript no longer continues the branch's
/// settled content; `agit save` reads it to name the step that keeps both.
pub(crate) const NOT_CONTINUED: &str =
    "the native transcript does not continue this branch's settled content";

pub(crate) const SUPERVISOR_RESULT_ENV: &str = "AGIT_RC_SUPERVISOR_COMMIT_RESULT";

/// A private readiness marker; it proves frozen input, never successful publication.
pub(crate) const SUPERVISOR_PREPARED_ENV: &str = "AGIT_RC_SUPERVISOR_PREPARED";

#[cfg(test)]
type SettlementInterleaveHook = Box<dyn FnOnce(&Repo, &str)>;

#[cfg(test)]
thread_local! {
    static SETTLEMENT_INTERLEAVE_HOOK: std::cell::RefCell<Option<SettlementInterleaveHook>> =
        std::cell::RefCell::new(None);
    static SETTLEMENT_PREPARED_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static SETTLEMENT_PUBLICATION_HOOK: std::cell::RefCell<Option<SettlementInterleaveHook>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
fn interleave_next_settlement(hook: impl FnOnce(&Repo, &str) + 'static) {
    SETTLEMENT_INTERLEAVE_HOOK.with(|slot| {
        let replaced = slot.borrow_mut().replace(Box::new(hook));
        assert!(
            replaced.is_none(),
            "a settlement interleave hook is already installed"
        );
    });
}

#[cfg(test)]
fn maybe_interleave_settlement(repo: &Repo, branch: &str) {
    let hook = SETTLEMENT_INTERLEAVE_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook(repo, branch);
    }
}

#[cfg(not(test))]
fn maybe_interleave_settlement(_repo: &Repo, _branch: &str) {}

#[cfg(test)]
fn interleave_next_publication(hook: impl FnOnce(&Repo, &str) + 'static) {
    SETTLEMENT_PUBLICATION_HOOK.with(|slot| {
        let replaced = slot.borrow_mut().replace(Box::new(hook));
        assert!(
            replaced.is_none(),
            "a publication interleave hook is already installed"
        );
    });
}

#[cfg(test)]
fn maybe_interleave_publication(repo: &Repo, branch: &str) {
    let hook = SETTLEMENT_PUBLICATION_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(hook) = hook {
        hook(repo, branch);
    }
}

#[cfg(not(test))]
fn maybe_interleave_publication(_repo: &Repo, _branch: &str) {}

#[derive(ClapArgs)]
pub struct Args {
    /// Target owner/repo@branch or explicit session id; omitted targets require AGIT_SESSION.
    #[arg(value_name = "owner/repo@branch | branch | @")]
    pub target: Option<String>,

    /// Phase summary, attached to the last turn commit (with --tag it’s a milestone).
    #[arg(long, value_name = "summary")]
    pub milestone: Option<String>,

    /// Tag the last commit after settling.
    #[arg(long, value_name = "tag")]
    pub tag: Option<String>,

    /// Also run one git commit in the cwd’s code repo and record an exact-level code anchor.
    #[arg(long)]
    pub code: bool,

    /// A pure file commit (shared-file changes); message required, legal only when there are no new turns.
    #[arg(short = 'm', long = "message", value_name = "msg")]
    pub message: Option<String>,

    /// Path scope for the file commit.
    #[arg(last = true, value_name = "path")]
    pub paths: Vec<String>,

    /// For runtime hooks: quiet, non-blocking on failure, auto-skipped during merge transactions.
    #[arg(long, hide = true)]
    pub from_hook: bool,

    /// Strict automatic settlement owned by the RC supervisor. Unlike a Stop
    /// hook, failures and a disabled `commit.auto` setting remain non-zero so
    /// the supervisor cannot mistake an old HEAD for a newly settled turn.
    #[arg(long, hide = true, conflicts_with = "from_hook")]
    pub from_supervisor: bool,

    /// Compat: settle under a different repo (default: this session’s own home).
    #[arg(short = 'n', long = "name", value_name = "owner/name or name")]
    pub name: Option<String>,

    /// Compat: settle a legacy session onto this session branch (never `main`).
    #[arg(short = 'b', long = "branch", value_name = "branch")]
    pub branch: Option<String>,
}

/// What a settlement targets.
enum Target {
    /// Branch semantics: exactly which branch to advance is known.
    Branch {
        repo_dir: std::path::PathBuf,
        slug: String,
        branch: String,
        link: Link,
        via: &'static str,
    },
    /// The legacy form: a link resolved from an agent name / session id (the explicit branch,
    /// registered value, or current branch is selected in that order).
    Legacy {
        link: Link,
        agent: String,
        branch: Option<String>,
    },
    /// A `-m` pure file commit on the file line. There is no session link, and there must not be
    /// one: the file line never claims a session, so "no link" is its normal state, not a defect.
    FileLine {
        repo_dir: std::path::PathBuf,
        slug: String,
        branch: String,
        via: &'static str,
    },
}

#[derive(Debug)]
struct ImplicitClaimRefusal(String);

impl std::fmt::Display for ImplicitClaimRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ImplicitClaimRefusal {}

#[derive(Debug)]
struct LocalStoreFailure;

impl std::fmt::Display for LocalStoreFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("cannot open the local session store")
    }
}

impl std::error::Error for LocalStoreFailure {}

pub fn run(args: Args) -> CmdResult {
    let from_hook = args.from_hook;
    match run_inner(args) {
        Ok(c) => super::setup::presence::after(Ok(c)),
        // Ordinary hook failures stay quiet; archive capture failures must remain observable.
        Err(ref error) if from_hook && !archive::is_failure(error) => Ok(ExitCode::Ok),
        // A hand-typed `agit commit` runs the same run_inner, so this arm must test from_hook:
        // swallowing every internal error into a wordless exit 0 shows whoever is diagnosing
        // "the command succeeded and nothing happened". Quiet belongs to hooks alone.
        Err(e) => {
            super::fix::register_terminal_api_error(&e);
            ui::error(&super::terminal_error_message(&e));
            // A capture over its budget stays over it; retrying cannot settle it.
            let over_budget = e.chain().any(|cause| {
                cause
                    .downcast_ref::<crate::adapter::native_snapshot::Unavailable>()
                    .is_some_and(|error| error.is_budget())
            });
            let fallback = if e.is::<ImplicitClaimRefusal>() || over_budget {
                ExitCode::Policy
            } else if e.is::<LocalStoreFailure>() {
                ExitCode::Precondition
            } else {
                ExitCode::Failure
            };
            Ok(super::terminal_error_code(&e, fallback))
        }
    }
}

fn run_inner(args: Args) -> CmdResult {
    let quiet = args.from_hook;
    match delegated_settlement(args.from_hook) {
        Ok(Some(code)) => return Ok(code),
        Ok(None) => {}
        Err(error) => {
            ui::error(&format!("{error:#}"));
            return Ok(ExitCode::Precondition);
        }
    }
    if (args.from_hook || args.from_supervisor)
        && super::config::get("commit.auto").as_deref() == Some("false")
    {
        if args.from_hook {
            return Ok(ExitCode::Ok); // hook settlement is explicitly off: stay quiet
        }
        ui::error("automatic settlement is disabled by `commit.auto = false`");
        return Ok(ExitCode::Precondition);
    }

    let store = match archive::process_store()? {
        Some(store) => store,
        None => match Store::open().map_err(|error| error.context(LocalStoreFailure))? {
            Some(store) => store,
            None => {
                if owner_for_recording(quiet)?.is_none() {
                    return Ok(if quiet { ExitCode::Ok } else { ExitCode::Auth });
                }
                Store::open_or_init().map_err(|error| error.context(LocalStoreFailure))?
            }
        },
    };
    let hook_input = if args.from_hook {
        HookInput::from_stdin()
    } else {
        None
    };
    // Hook payload identity is authoritative even when the launching process still names another
    // runtime or branch. Explicit native IDs and launcher keys never enumerate old generations.
    let payload_id = hook_input
        .as_ref()
        .and_then(|input| input.session_id.as_deref());
    if args.from_hook {
        archive::require_hook_identity(payload_id.is_some())?;
    }
    if hook_input.is_some() && payload_id.is_none() {
        return Ok(ExitCode::Ok);
    }
    let selected = if let Some(session_id) = payload_id {
        archive::exact_session(
            &store,
            session_id,
            hook_input
                .as_ref()
                .and_then(|input| input.runtime.as_deref()),
        )?
    } else if args.from_supervisor && std::env::var_os(archive::NATIVE_ENV).is_some() {
        archive::process_link(&store)?
    } else {
        let explicit = args.target.as_deref().filter(|target| {
            crate::domain::merge_archive::RuntimeLinkKey {
                runtime: "codex".into(),
                session_id: (*target).to_owned(),
            }
            .validate()
            .is_ok()
        });
        match explicit
            .map(|id| archive::exact_session(&store, id, None))
            .transpose()?
            .flatten()
        {
            Some(link) => Some(link),
            None => archive::process_link(&store)?,
        }
    };
    archive::require_selected_role(selected.as_ref())?;
    let is_archive = selected
        .as_ref()
        .is_some_and(|link| link.merge_archive.is_some());
    let owner = owner_for_recording(quiet);
    let owner = if is_archive {
        archive::checked(owner)?
    } else {
        owner?
    };
    let Some(owner) = owner else {
        if is_archive {
            return archive::checked(Err(anyhow::anyhow!("archive settlement requires sign-in")));
        }
        return Ok(if quiet { ExitCode::Ok } else { ExitCode::Auth });
    };
    if let Some(link) = selected.as_ref().filter(|_| is_archive) {
        archive::require_options(&args, link)?;
        return archive::settle(&store, link).map(|code| code.expect("selected archive role"));
    }
    let target = if payload_id.is_some() {
        selected.and_then(hook_link_target)
    } else if args.from_supervisor && std::env::var_os(archive::NATIVE_ENV).is_some() {
        let native = selected.context("supervisor settlement requires its exact native link")?;
        let (slug, branch) = super::context::from_session_env()
            .context("supervisor settlement requires an explicit session branch")?;
        let (owner, name) = super::parse_slug(&slug)?;
        anyhow::ensure!(
            native.is_active() && link::claims_branch(&native, &owner, &name, &branch),
            "supervisor native identity does not own the selected session branch"
        );
        anyhow::ensure!(
            args.target.as_deref().is_none_or(|target| {
                target == "@" || target == format!("{slug}@{branch}") || target == native.session_id
            }),
            "supervisor target conflicts with its exact native identity"
        );
        hook_link_target(native)
    } else {
        resolve_target(&store, &args, quiet)?
    };
    let Some(target) = target else {
        return Ok(if quiet { ExitCode::Ok } else { ExitCode::Ref });
    };
    let source = match args.target.as_deref() {
        None | Some("@") => super::echo::Source::Environment,
        Some(raw) if raw.contains('@') => super::echo::Source::Explicit,
        Some(_) => super::echo::Source::Mixed,
    };

    let opts = SettleOpts {
        milestone: args.milestone,
        milestone_turn: None,
        tag: args.tag,
        code: args.code,
        completed_only: args.from_supervisor,
        native_completions: Vec::new(),
        stop_receipt: None,
        historical: false,
        codex_import: Default::default(),
        message: args.message,
        paths: args.paths,
        quiet,
        capture: false,
    };

    match target {
        Target::Branch {
            repo_dir,
            slug,
            branch,
            link,
            via,
        } => {
            #[cfg(unix)]
            if let Ok(expected) = std::env::var("AGIT_LOCAL_AGENT_ID") {
                anyhow::ensure!(
                    std::env::var_os(crate::hub::identity::EXPECTED_AGENT_ID_ENV).is_none(),
                    "mixed settlement authority is forbidden"
                );
                crate::rc::select_local_authority();
                let lineage = crate::rc::lineage::AgitSession::new(&slug, &expected, &branch)?;
                crate::rc::capture::from_environment(lineage)?;
            }
            if std::env::var_os(crate::hub::identity::EXPECTED_AGENT_ID_ENV).is_some() {
                let repo = Repo::open(&repo_dir).ok_or_else(|| {
                    anyhow::anyhow!(
                        "the identity-fenced settlement checkout {} does not exist",
                        repo_dir.display()
                    )
                })?;
                crate::hub::identity::require_current_expected(
                    &repo,
                    &crate::infra::config::hub_url(),
                )?;
            }
            if !quiet
                && Repo::open(&repo_dir)
                    .is_some_and(|repo| repo.has_ref(&format!("refs/heads/{branch}")))
            {
                super::echo::emit(
                    "commit",
                    &[super::echo::Selection::new(
                        format!("{slug}@{branch}"),
                        source,
                    )],
                );
            }
            if !quiet && super::echo::legacy_output("commit") {
                ui::info(format_args!(
                    "{}",
                    ui::dim(&format!("  target: {slug} @ {branch} ({via})"))
                ));
            }
            settle(&store, &repo_dir, &slug, &branch, link, &owner, opts)
        }
        Target::Legacy {
            link,
            agent,
            branch: requested_branch,
        } => {
            if link.merge_archive.is_some() {
                return archive::checked(Err(anyhow::anyhow!(
                    "archive settlement requires its exact native session id"
                )));
            }
            if std::env::var_os(crate::hub::identity::EXPECTED_AGENT_ID_ENV).is_some() {
                anyhow::bail!(
                    "an identity-fenced RC settlement did not resolve to its exact branch checkout"
                );
            }
            let branch = requested_branch.or(link.branch.clone()).ok_or_else(|| {
                anyhow::anyhow!(
                    "this session has no claimed branch; provide -b <branch> explicitly"
                )
            })?;
            let namespace = link.owner.clone().filter(|owner| !owner.is_empty()).ok_or_else(|| {
                anyhow::anyhow!(
                    "this session has no recorded repository owner; re-adopt it explicitly with `agit import {} --from {} --into <owner>/<repo>@<branch>` before committing",
                    ui::session::shell_arg(&link.session_id),
                    ui::session::shell_arg(&link.source)
                )
            })?;
            let repo_dir = crate::infra::config::repo_dir(&namespace, &agent)?;
            if Repo::open(&repo_dir).is_none() {
                anyhow::bail!(
                    "this session is claimed on {namespace}/{agent}, but that checkout is missing ({}); clone it back with `agit clone {namespace}/{agent}`",
                    repo_dir.display()
                );
            }
            let slug = format!("{namespace}/{agent}");
            // Hooks settle an existing claim without creating or rerouting branches.
            if quiet {
                return settle(&store, &repo_dir, &slug, &branch, link, &owner, opts);
            }
            let mut link = link;
            let landing = match super::import::place_legacy_commit_branch(
                &mut link, &store, &agent, &namespace, &owner, &repo_dir, branch,
            )? {
                super::import::Placed::Ready(landing) => *landing,
                super::import::Placed::Refused(code) => return Ok(code),
            };
            if !quiet {
                super::echo::emit(
                    "commit",
                    &[super::echo::Selection::new(
                        format!("{slug}@{}", landing.branch()),
                        super::echo::Source::Explicit,
                    )],
                );
            }
            let outcome = settle(
                &store,
                landing.repo_dir(),
                &slug,
                landing.branch(),
                link,
                &owner,
                opts,
            );
            if !matches!(outcome, Ok(ExitCode::Ok)) {
                landing.rollback();
            }
            outcome
        }
        Target::FileLine {
            repo_dir,
            slug,
            branch,
            via,
        } => {
            if !quiet {
                super::echo::emit(
                    "commit",
                    &[super::echo::Selection::new(
                        format!("{slug}@{branch}"),
                        source,
                    )],
                );
            }
            if !quiet && super::echo::legacy_output("commit") {
                ui::info(format_args!(
                    "{}",
                    ui::dim(&format!("  target: {slug} @ {branch} ({via}, file line)"))
                ));
            }
            settle_file_line(&repo_dir, &slug, &branch, &owner, opts)
        }
    }
}

/// The delegation gate for settlement: every settlement entry point passes it before touching the
/// store or the repo.
///
/// A harness the supervisor started holds only the environment snapshot it was launched with and
/// cannot see whether the connection is still alive; settling on its own would move the branch
/// outside the supervisor's ACK lease and race the strict watermark. So the gate lives in this one
/// place: no settlement path may go around it, and none may read local state before passing it. A
/// hook yields quietly; an explicit command errors, so a safe no-op is never taken for a settled
/// turn.
///
/// `Some(code)` means this process must not settle and exits with that code.
pub(crate) fn delegated_settlement(from_hook: bool) -> crate::Result<Option<ExitCode>> {
    if !crate::rc::harness::settlement_is_delegated() {
        return Ok(None);
    }
    if from_hook {
        return Ok(Some(ExitCode::Ok));
    }
    anyhow::bail!(
        "{}; finish the turn and let agitd commit it under the live identity lease",
        crate::rc::harness::SUPERVISED_SETTLEMENT_MESSAGE
    );
}

/// The author and committer of a commit recorded under `owner` in `repo`: a device-local
/// repository's own identity, which its local configuration then carries for every other path
/// too, else `owner` with the signed-in email.
pub(crate) fn commit_author(repo: &Repo, owner: &str) -> crate::Result<(String, String)> {
    if let Some(identity) = crate::rc::local_repository::use_commit_identity(repo)? {
        return Ok(identity);
    }
    let email = credentials::current_email().unwrap_or_else(|| format!("{owner}@agit.local"));
    Ok((owner.to_owned(), email))
}

/// The account name a recorded version needs. Under `quiet` (from_hook) it returns None silently.
pub fn owner_for_recording(quiet: bool) -> crate::Result<Option<String>> {
    #[cfg(unix)]
    if let Ok(expected) = std::env::var("AGIT_LOCAL_AGENT_ID") {
        anyhow::ensure!(
            std::env::var_os(crate::hub::identity::EXPECTED_AGENT_ID_ENV).is_none(),
            "mixed settlement authority is forbidden"
        );
        crate::rc::select_local_authority();
        let route = std::env::var("AGIT_SESSION")?;
        let lineage = crate::rc::lineage::AgitSession::parse(&route, &expected)?;
        let lineage = crate::rc::capture::from_environment(lineage)?;
        return Ok(Some(lineage.owner().to_owned()));
    }

    let c = crate::hub::Client::from_env();
    // A hook stays offline; a command run by hand first claims a sign-in the human approved.
    let c = if quiet {
        c
    } else {
        super::with_approved_sign_in(c)
    };
    if !c.has_token() {
        if !quiet {
            ui::error(&format!(
                "sign in to {} first — versions record who wrote them.",
                c.base()
            ));
            ui::hint(
                "a version names its author and repo paths need the account name — neither can be backfilled",
            );
            let required = super::LoginRequired::new(c.base());
            let next = if required.pending {
                super::login::complete_hint(c.base())
            } else {
                "`agit login`".to_owned()
            };
            ui::hint_with_fix(&next, || required.fix());
        }
        return Ok(None);
    }
    match credentials::current_user() {
        Some(o) => Ok(Some(o)),
        None => {
            if !quiet {
                ui::error("no account name in the stored credentials.");
                ui::hint_with_fix("re-run `agit login`", || {
                    super::fix::FixCommand::at_hub(&["login", "--hub", c.base()], c.base(), true)
                });
            }
            Ok(None)
        }
    }
}

/// Settle by one **link that already carries a claim** — the entry point of `agit hooks settle`.
///
/// # Why this does not go through [`resolve_target`]
///
/// That chain starts with context resolution, whose second step is `AGIT_SESSION`: a
/// process-level environment variable that goes stale the moment the user switches sessions with
/// `/resume` / `/clear` in the runtime's TUI (`/clear` mints a new id on the spot, `/resume`
/// switches to the id of the stretch it restored). Settling by it writes session B's content into
/// session A's history.
///
/// The Stop hook's payload already carries the answer to **which session the turn that just
/// ended happened in**, so this goes from the link straight to the branch and guesses nothing.
///
/// Ordinary hook preconditions stay quiet; Archive authority and capture failures propagate.
/// Whether a session that runs in `cwd` may settle into a session line recorded in `line_cwd`:
/// in that folder or below it. A line that records no folder takes any.
fn settles_in_folder(cwd: Option<&str>, line_cwd: &str) -> bool {
    line_cwd.is_empty()
        || cwd.is_some_and(|cwd| {
            within_folder(std::path::Path::new(cwd), std::path::Path::new(line_cwd))
        })
}

/// Whether agit itself wrote `lk` for its branch, by a writer that answers for the folder: a
/// launch's claim, taken only in the launch's folder; the person's confirmation; an import that
/// first bound the link, the person naming the branch (`session_privacy`); agit's own resume
/// (`materialized_from`). What a turn's settlement adds to a link says nothing about who wrote it.
fn written_for_branch(lk: &Link) -> bool {
    matches!(lk.claimed_by.as_deref(), Some("launch" | "confirmed"))
        || lk.materialized_from.is_some()
        || lk.session_privacy.is_some()
}

/// Why a Codex conversation's turns don't settle onto `slug`@`branch`, whichever way the
/// settlement is asked for: its link names the branch without a writer that answers for the
/// folder, and it runs outside the folder the branch's line records.
pub(super) fn outside_folder(repo: &Repo, slug: &str, branch: &str, lk: &Link) -> Option<String> {
    let meta = crate::domain::meta::read_at_ref(repo, &format!("refs/heads/{branch}"))?;
    (lk.source == "codex"
        && !written_for_branch(lk)
        && !settles_in_folder(lk.cwd.as_deref(), &meta.cwd))
    .then(|| {
        format!(
            "this turn isn't saved to {slug}@{branch}: this Codex conversation runs outside the \
             branch's folder, and nothing says it belongs there. If it does, `agit branch confirm \
             {branch} --repo {slug}` says so; or fork at your own last turn: \
             `agit fork {slug}@{branch}#<n> -b <new-name>`"
        )
    })
}

/// Whether `path` is `folder` or lies inside it, as the file system resolves them.
fn within_folder(path: &std::path::Path, folder: &std::path::Path) -> bool {
    let canonical =
        |path: &std::path::Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    canonical(path).starts_with(canonical(folder))
}

/// Why a conversation that holds a branch isn't saved while this computer isn't signed in. It
/// names nothing of the branch, its repository or an archive role.
pub(crate) const SIGNED_OUT: &str =
    "this turn isn't saved: this computer isn't signed in to agit. `agit login` signs in.";

/// [`SIGNED_OUT`] for the conversation `lk` links, when it holds a branch outside an archive role
/// and this computer has no account to record it under.
pub(crate) fn signed_out(lk: &Link) -> Option<&'static str> {
    (lk.agent.is_some()
        && lk.branch.is_some()
        && lk.merge_archive.is_none()
        && matches!(owner_for_recording(true), Ok(None)))
    .then_some(SIGNED_OUT)
}

pub(crate) fn settle_from_link(store: &Store, lk: Link) -> CmdResult {
    settle_link_request(store, lk, None)
}

/// A queued Stop records its result while settlement still holds the branch and Link locks.
pub(crate) trait QueuedStop {
    fn project_capture(&self) -> bool {
        false
    }
    fn receipt(&self) -> Option<StopReceipt>;
    fn input_boundary(&self) -> (usize, &str);
    fn admits(&self, current: &Link) -> crate::Result<bool>;
    fn withheld(&mut self, reason: StopWithheld) -> crate::Result<()>;
    fn saving(&mut self, parent: Option<&str>, covered: bool) -> crate::Result<()>;
    fn settled(
        &mut self,
        repo: &Repo,
        current: &Link,
        tip: Option<&str>,
        covered: bool,
        memory: crate::domain::stop_requests::MemoryOutcome,
    ) -> crate::Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopWithheld {
    AutomaticSavingOff,
    Delegated,
    MissingLink,
    AuthorityChanged,
    MergePaused,
    Sealed,
    SaveFailed,
}

#[derive(Debug, thiserror::Error)]
#[error("the queued Stop input changed or is unavailable; its request is retained")]
pub(crate) struct QueuedInputUnavailable;

pub(crate) fn settle_queued_link(
    store: &Store,
    lk: Link,
    request: &mut dyn QueuedStop,
) -> CmdResult {
    anyhow::ensure!(
        lk.merge_archive.is_none(),
        "Archive settlement cannot enter a Stop worker"
    );
    settle_link_request(store, lk, Some(request))
}

fn settle_link_request(
    store: &Store,
    lk: Link,
    mut request: Option<&mut dyn QueuedStop>,
) -> CmdResult {
    if let Some(code) = delegated_settlement(true)? {
        if let Some(request) = request.as_mut() {
            request.withheld(StopWithheld::Delegated)?;
        }
        return Ok(code);
    }
    if super::config::get("commit.auto").as_deref() == Some("false") {
        if let Some(request) = request.as_mut() {
            request.withheld(StopWithheld::AutomaticSavingOff)?;
        }
        return Ok(ExitCode::Ok);
    }
    archive::require_selected_role(Some(&lk))?;
    let owner = owner_for_recording(true);
    let owner = if lk.merge_archive.is_some() {
        archive::checked(owner)?
    } else {
        owner?
    };
    let Some(owner) = owner else {
        if lk.merge_archive.is_some() {
            return archive::checked(Err(anyhow::anyhow!("archive settlement requires sign-in")));
        }
        // A conversation holding a branch isn't saved without an account to record it under, and
        // a Codex turn's end says so; it names nothing of the branch.
        anyhow::ensure!(lk.agent.is_none() || lk.branch.is_none(), SIGNED_OUT);
        return Ok(ExitCode::Ok);
    };
    if let Some(code) = archive::settle(store, &lk)? {
        return Ok(code);
    }
    // An unadopted session does not settle — hook convenience does not get to break the premise
    // that adoption is explicit.
    let (Some(agent), Some(branch)) = (lk.agent.clone(), lk.branch.clone()) else {
        return Ok(ExitCode::Ok);
    };
    let Some(slug) = link_slug(&lk, &agent) else {
        return Ok(ExitCode::Ok);
    };
    let (o, n) = super::parse_slug(&slug)?;
    let dir = crate::infra::config::repo_dir(&o, &n)?;
    // Settle only into a local repo that already exists: exit quietly when it is missing, and
    // never create one out of nowhere under any name — least of all for a link that records a
    // namespace, where a missing checkout is simply missing.
    if Repo::open(&dir).is_none() {
        return Err(
            super::settle_failures::NotSaved(format!("{slug} isn't on this computer")).into(),
        );
    }
    // A Codex session settles only into a session line of its own folder, unless agit itself
    // wrote its link for the branch: a session elsewhere that a shared Codex process put on this
    // branch never lands here, and one agit continued on another computer, in a folder of its
    // own, does.

    let stop_receipt = match &request {
        Some(request) => request.receipt(),
        None => observe_stop(&lk),
    };
    let opts = SettleOpts {
        milestone: None,
        milestone_turn: None,
        tag: None,
        code: false,
        completed_only: request.is_some() && lk.source == "codex",
        native_completions: Vec::new(),
        stop_receipt,
        historical: false,
        codex_import: Default::default(),
        message: None,
        paths: Vec::new(),
        quiet: true,
        capture: request
            .as_ref()
            .is_some_and(|request| request.project_capture()),
    };
    if let Some(request) = request {
        if let Some(repo) = Repo::open(&dir)
            && let Some(refusal) = outside_folder(&repo, &slug, &branch, &lk)
        {
            anyhow::bail!("{refusal}");
        }
        return crate::telemetry::measure_command(crate::telemetry::Operation::Settlement, || {
            settle_local_telemetry_inner(
                store,
                &dir,
                &slug,
                &branch,
                lk,
                &owner,
                opts,
                Some(request),
            )
        });
    }
    settle(store, &dir, &slug, &branch, lk, &owner, opts)
}

/// How long a Claude Code Stop waits for the stopped execution's last record to reach the file.
const STOP_RECORD_GRACE: std::time::Duration = std::time::Duration::from_secs(3);
const STOP_RECORD_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// The transcript prefix a Stop proves complete when the transcript cannot prove it yet.
///
/// Codex runs its Stop hooks before it writes the record that closes the turn, so while the hook
/// runs the transcript holds the finished execution without its completion record. Without the
/// receipt, a continuation that runs without a new prompt (a goal turn, say) settles only at
/// some later Stop, and the last one never does. The receipt names the bytes the hook read, and
/// settlement uses it only while they are still, byte for byte, the transcript's prefix.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StopReceipt {
    pub(super) bytes: usize,
    pub(super) sha256: String,
}

impl StopReceipt {
    fn proves(&self, transcript: &[u8]) -> bool {
        use sha2::Digest as _;
        transcript
            .get(..self.bytes)
            .is_some_and(|prefix| hex::encode(sha2::Sha256::digest(prefix)) == self.sha256)
    }

    fn prefix<'a>(&self, transcript: &'a [u8]) -> crate::Result<&'a [u8]> {
        anyhow::ensure!(self.proves(transcript), QueuedInputUnavailable);
        Ok(&transcript[..self.bytes])
    }
}

/// Read what a Stop hook proves about the session's transcript.
///
/// Claude Code records each completion in the transcript itself (a terminal reply), but writes
/// it asynchronously: the Stop waits, within [`STOP_RECORD_GRACE`], until that record is on
/// disk, and then needs no receipt. Codex is blocked until the hook returns, so the bytes it
/// has written are exactly the finished execution; it gets a receipt unless the execution after
/// its last completion record still has a call without output, or holds nothing but bookkeeping.
pub(crate) fn observe_stop(lk: &Link) -> Option<StopReceipt> {
    match lk.source.as_str() {
        "claude-code" => {
            let deadline = std::time::Instant::now() + STOP_RECORD_GRACE;
            while let Ok(bytes) = lk.read_bytes() {
                if std::time::Instant::now() >= deadline
                    || !crate::adapter::claude_code::stop_record_pending(&String::from_utf8_lossy(
                        &bytes,
                    ))
                {
                    break;
                }
                std::thread::sleep(STOP_RECORD_POLL);
            }
            None
        }
        "codex" => codex_stop_receipt(&lk.read_bytes().ok()?),
        _ => None,
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "automatic saving could not verify this Stop's native source; run `agit save` to save it explicitly"
)]
pub(crate) struct StopInputUnavailable;

/// Identity material and the byte proof for a queued Stop. Project adoption can also verify
/// a previous observation against the same stream, which is spooled to disk as it is hashed.
pub(super) struct ObservedStop {
    pub path: std::path::PathBuf,
    pub boundary: StopReceipt,
    pub completion: Option<StopReceipt>,
    pub identity: Vec<u8>,
    spool: Option<std::fs::File>,
}

impl ObservedStop {
    pub(super) fn prefix_sha256(&mut self, bytes: usize) -> crate::Result<String> {
        use sha2::Digest as _;
        use std::io::{Read as _, Seek as _};
        anyhow::ensure!(bytes <= self.boundary.bytes, QueuedInputUnavailable);
        let Some(file) = &mut self.spool else {
            let prefix = self.identity.get(..bytes).context(QueuedInputUnavailable)?;
            return Ok(hex::encode(sha2::Sha256::digest(prefix)));
        };
        file.rewind()?;
        let mut hash = sha2::Sha256::new();
        let mut remaining = bytes;
        let mut buffer = [0; 32 * 1024];
        while remaining != 0 {
            let count = remaining.min(buffer.len());
            file.read_exact(&mut buffer[..count])?;
            hash.update(&buffer[..count]);
            remaining -= count;
        }
        Ok(hex::encode(hash.finalize()))
    }
}

#[derive(Default)]
struct CodexStopEvidence {
    header: Option<serde_json::Value>,
    substantive: bool,
    open_calls: std::collections::HashSet<String>,
}

impl CodexStopEvidence {
    fn observe(&mut self, line: &[u8]) {
        let Ok(record) = serde_json::from_slice::<serde_json::Value>(line) else {
            return;
        };
        if self.header.is_none() && record["type"] == "session_meta" {
            self.header = Some(record);
            return;
        }
        let payload = &record["payload"];
        if record["type"] == "event_msg"
            && matches!(
                payload["type"].as_str(),
                Some("task_complete" | "turn_aborted")
            )
        {
            self.substantive = false;
            self.open_calls.clear();
            return;
        }
        if record["type"] == "response_item"
            && let Some(id) = payload["call_id"].as_str()
        {
            match payload["type"].as_str() {
                Some("function_call" | "local_shell_call" | "custom_tool_call") => {
                    self.open_calls.insert(id.to_owned());
                }
                Some(
                    "function_call_output" | "local_shell_call_output" | "custom_tool_call_output",
                ) => {
                    self.open_calls.remove(id);
                }
                _ => {}
            }
        }
        if !self.substantive {
            let ir = crate::adapter::codex::parse_records_after(
                [(0, &record)],
                self.header.as_ref(),
                true,
            );
            self.substantive = ir.events.iter().any(|event| event.kind != EventKind::Other);
        }
    }

    fn closed(&self) -> bool {
        self.substantive
            && self.open_calls.is_empty()
            && self
                .header
                .as_ref()
                .is_some_and(|header| !crate::adapter::codex::delegated_header(header))
    }
}

pub(super) fn observe_queued_stop(lk: &Link, retain_source: bool) -> crate::Result<ObservedStop> {
    use sha2::Digest as _;
    use std::io::Write as _;
    if lk.source == "claude-code"
        && lk.native_binding.is_none()
        && lk
            .resolve()
            .and_then(|path| std::fs::metadata(path).ok())
            .is_some_and(|info| info.len() > storage::MAX_MATERIALIZED_BYTES as u64)
    {
        return large_native::observe_claude(lk, retain_source).context(StopInputUnavailable);
    }
    if lk.source != "codex" {
        let completion = observe_stop(lk);
        let path = lk
            .resolve()
            .context("the Stop's native source is unavailable")?
            .canonicalize()?;
        let identity = lk.read_bytes()?;
        let boundary = StopReceipt {
            bytes: identity.len(),
            sha256: hex::encode(sha2::Sha256::digest(&identity)),
        };
        return Ok(ObservedStop {
            path,
            boundary,
            completion,
            identity,
            spool: None,
        });
    }
    let mut spool = retain_source.then(tempfile::tempfile).transpose()?;
    let mut evidence = CodexStopEvidence::default();
    let mut hash = sha2::Sha256::new();
    let mut bytes = 0usize;
    let mut identity = Vec::new();
    let path = lk
        .visit_codex_stop_records(|line| {
            if bytes == 0 {
                identity.extend_from_slice(line);
            }
            bytes = bytes
                .checked_add(line.len())
                .context("native source position overflow")?;
            hash.update(line);
            evidence.observe(line);
            if let Some(spool) = &mut spool {
                spool.write_all(line)?;
            }
            Ok(())
        })
        .context(StopInputUnavailable)?;
    let boundary = StopReceipt {
        bytes,
        sha256: hex::encode(hash.finalize()),
    };
    let completion = evidence.closed().then(|| boundary.clone());
    Ok(ObservedStop {
        path,
        boundary,
        completion,
        identity,
        spool,
    })
}

/// A Codex Stop's receipt for the bytes its hook read, if they hold a finished execution.
fn codex_stop_receipt(bytes: &[u8]) -> Option<StopReceipt> {
    let end = bytes.iter().rposition(|byte| *byte == b'\n')? + 1;
    let text = std::str::from_utf8(&bytes[..end]).ok()?;
    // A delegated task's terminal record proves completion; a hook cannot stop its writer.
    if text
        .lines()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .is_some_and(|header| crate::adapter::codex::delegated_header(&header))
    {
        return None;
    }
    let adapter = crate::adapter::get("codex").ok()?;
    let ir = adapter.parse(text).ok()?;
    let completed = ir
        .events
        .iter()
        .filter(|event| event.kind == EventKind::TurnEnd)
        .filter_map(|event| event.line)
        .max();
    let after = |line: usize| completed.is_none_or(|completed| line > completed);
    let substantive = ir.events.iter().any(|event| {
        !matches!(event.kind, EventKind::Other | EventKind::TurnEnd)
            && event.line.is_some_and(after)
    });
    let open = adapter
        .open_tool_calls(text)
        .iter()
        .any(|call| after(call.line));
    (substantive && !open).then(|| {
        use sha2::Digest as _;
        StopReceipt {
            bytes: end,
            sha256: hex::encode(sha2::Sha256::digest(&bytes[..end])),
        }
    })
}

/// The part we use of the JSON the harness feeds the Stop hook.
///
/// Claude Code's form is `{"session_id", "transcript_path", "cwd", "hook_event_name", ...}`, the
/// same structure SessionStart hands to `agit hooks ingest`.
#[derive(Debug, Default, PartialEq, Eq)]
struct HookInput {
    session_id: Option<String>,
    runtime: Option<String>,
}

impl HookInput {
    /// Read only when stdin is a pipe — a person typing `agit commit --from-hook` in a terminal
    /// must not hang waiting for an EOF that never comes.
    fn from_stdin() -> Option<HookInput> {
        use std::io::{IsTerminal as _, Read as _};
        let stdin = std::io::stdin();
        if stdin.is_terminal() {
            return None;
        }
        let mut buf = String::new();
        stdin.lock().read_to_string(&mut buf).ok()?;
        if buf.trim().is_empty() {
            None
        } else {
            Some(Self::parse(&buf).unwrap_or_default())
        }
    }

    fn parse(text: &str) -> Option<HookInput> {
        let v: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
        let runtime = v
            .get("runtime")
            .and_then(|value| value.as_str())
            .and_then(|runtime| crate::adapter::normalize(runtime).ok())
            .or_else(|| {
                v.get("transcript_path")
                    .and_then(|value| value.as_str())
                    .and_then(|path| {
                        let path = path.replace('\\', "/");
                        if path.contains("/.codex/") {
                            Some("codex")
                        } else if path.contains("/.gemini/") {
                            Some("gemini-cli")
                        } else if path.contains("/.claude/") {
                            Some("claude-code")
                        } else {
                            None
                        }
                    })
            })
            .map(str::to_owned);
        Some(HookInput {
            runtime,
            session_id: v
                .get("session_id")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        })
    }
}

/// The target of a hook settlement: the branch belonging to the session named on stdin, and
/// nothing at all when there is none.
///
/// The context-resolution chain is the wrong tool here. `AGIT_SESSION` is injected when the
/// runtime starts and is constant across the whole process tree; after `/new` or `/resume`
/// switches sessions in the TUI it still points at the line the runtime started on, and the
/// pinned branch and the cwd's only session equally do not know whose conversation is in front of
/// them. Settling by any of those either drops the new session's turns silently (it reads the old
/// transcript and reports "nothing new") or records another session's content on this line. The
/// link is the only place that records a claim by session id: settle a claimed one, and treat a
/// `hooks ingest` pre-registration, or no registration at all, as a conversation nobody has
/// adopted yet — exit quietly and let `agit import` decide where it goes.
#[cfg(test)]
fn hook_target(store: &Store, session_id: &str, _hook_cwd: Option<&Path>) -> Option<Target> {
    let lk = archive::exact_session(store, session_id, None).ok()??;
    hook_link_target(lk)
}

fn hook_link_target(lk: Link) -> Option<Target> {
    let (agent, branch) = hook_claim(&lk)?;
    let slug = link_slug(&lk, &agent)?;
    let (owner, name) = super::parse_slug(&slug).ok()?;
    let repo_dir = crate::infra::config::repo_dir(&owner, &name).ok()?;
    Repo::open(&repo_dir)?;
    Some(Target::Branch {
        repo_dir,
        slug,
        branch,
        link: lk,
        via: "hook session id",
    })
}

/// Whether a link carries a claim a hook can settle: both the agent and the branch are
/// registered.
fn hook_claim(lk: &Link) -> Option<(String, String)> {
    Some((lk.agent.clone()?, lk.branch.clone()?))
}

/// A hook's namespace belongs to its registered claim; inherited environment and cwd are not
/// evidence of ownership. An incomplete legacy claim must be explicitly adopted again.
fn link_slug(lk: &Link, agent: &str) -> Option<String> {
    let Some(owner) = lk.owner.as_deref().filter(|owner| !owner.is_empty()) else {
        ui::warning("this session link has no owner; its hook cannot select a repository");
        ui::hint(&format!(
            "adopt it explicitly: `agit import {} --from {} --into <owner>/<repo>@<branch>`",
            ui::session::shell_arg(&lk.session_id),
            ui::session::shell_arg(&lk.source)
        ));
        return None;
    };
    Some(format!("{owner}/{agent}"))
}

/// Resolve `commit`'s target: branch semantics first, the legacy form (agent name / session id)
/// as the fallback.
fn resolve_target(store: &Store, args: &Args, quiet: bool) -> crate::Result<Option<Target>> {
    let cwd = std::env::current_dir()?;

    // A superseded runtime is a veto even when its repository identity is incomplete or gone.
    // Reconstructing a target before refusing can lose that veto and select a replacement writer.
    // An explicit branch target remains a deliberate instruction to settle its active writer.
    if matches!(args.target.as_deref(), None | Some("@"))
        && let Some(lk) = superseded_harness_link(store)?
    {
        return Err(ImplicitClaimRefusal(format!(
            "session {} was superseded by {} and cannot settle implicitly. Preserve later work with `agit import {} --from {} --into <owner>/<repo>@<new-branch>`, or name an explicit owner/repo@branch target to select its active writer.",
            link::short(&lk.session_id),
            lk.superseded_by.as_deref().unwrap_or("another runtime"),
            ui::session::shell_arg(&lk.session_id),
            ui::session::shell_arg(&lk.source),
        ))
        .into());
    }

    // Unified form: `owner/repo@branch`.  It is resolved independently of the
    // current directory; the legacy bare branch / session-id forms below keep
    // their old context behavior for compatibility.
    if let Some(raw) = args.target.as_deref()
        && raw.contains('@')
        && raw != "@"
    {
        let parsed = crate::commands::target::branch_only(raw)?;
        let slug = parsed
            .repo
            .clone()
            .ok_or_else(|| anyhow::anyhow!("commit target has no repository"))?;
        let branch = parsed
            .base
            .clone()
            .ok_or_else(|| anyhow::anyhow!("commit target has no branch"))?;
        let (owner, name) = crate::input_argument(super::parse_slug(&slug))?;
        let dir = crate::infra::config::repo_dir(&owner, &name)?;
        let Some(_repo) = Repo::open(&dir) else {
            if !quiet {
                ui::error(&format!("{slug} doesn’t exist locally."));
                ui::hint(&format!("fetch it first: `agit clone {slug}`"));
            }
            return Ok(None);
        };
        let mut hits: Vec<Link> = link::list(store)
            .into_iter()
            .filter(|l| {
                l.is_active()
                    && l.agent.as_deref() == Some(name.as_str())
                    && l.branch.as_deref() == Some(branch.as_str())
                    // A link that records a namespace belongs to that namespace alone: when a
                    // personal and an org repo share a name, each finds its own.
                    && l.owner.as_deref().is_none_or(|o| o == owner)
            })
            .collect();
        return match hits.len() {
            1 => Ok(Some(Target::Branch {
                repo_dir: dir,
                slug,
                branch,
                link: hits.remove(0),
                via: "explicit owner/repo@branch",
            })),
            0 => {
                if let Some(t) = file_line_target(
                    &dir,
                    &slug,
                    &branch,
                    args.message.is_some(),
                    "explicit owner/repo@branch",
                ) {
                    return Ok(Some(t));
                }
                if !quiet {
                    ui::error(&format!(
                        "{slug}@{branch} has no registered live transcript."
                    ));
                    ui::hint("import the runtime session onto this branch first");
                }
                Ok(None)
            }
            _ => {
                if !quiet {
                    report_multiple_links(&slug, &branch, &hits);
                }
                Ok(None)
            }
        };
    }

    // `@` / omitted / a branch name: the context-resolution chain.
    let wants_ctx = args.target.is_none() || args.target.as_deref() == Some("@");
    let ctx = super::context::resolve(&cwd).ok();

    if let Some(ctx) = &ctx {
        let branch = match args.target.as_deref() {
            None | Some("@") => ctx.branch.clone(),
            Some(b) => b.to_string(),
        };
        let (owner, name) = ctx.owner_name()?;
        let dir = crate::infra::config::repo_dir(&owner, &name)?;
        if let Some(repo) = Repo::open(&dir) {
            if !wants_ctx && !repo.has_ref(&format!("refs/heads/{branch}")) {
                // An explicit name this repo does not have — do not fall into a silent
                // misresolution; take the legacy fallback.
            } else {
                let links = link::list(store);
                let mut hits: Vec<Link> = links
                    .into_iter()
                    .filter(|l| {
                        l.is_active()
                            && l.agent.as_deref() == Some(name.as_str())
                            && l.owner.as_deref().is_none_or(|o| o == owner)
                            && l.branch.as_deref() == Some(branch.as_str())
                    })
                    .collect();
                return match hits.len() {
                    1 => Ok(Some(Target::Branch {
                        repo_dir: dir,
                        slug: format!("{owner}/{name}"),
                        branch,
                        link: hits.remove(0),
                        via: ctx.via,
                    })),
                    0 => {
                        if let Some(t) = file_line_target(
                            &dir,
                            &format!("{owner}/{name}"),
                            &branch,
                            args.message.is_some(),
                            ctx.via,
                        ) {
                            return Ok(Some(t));
                        }
                        if !quiet {
                            ui::error(&format!(
                                "{} @ {branch} has no registered live transcript (no session link points at it).",
                                ctx.repo
                            ));
                            ui::hint(
                                "this branch is someone else’s history: continue it with `agit resume <branch>`; to settle the current session, `agit import` first",
                            );
                        }
                        Ok(None)
                    }
                    many => {
                        if !quiet {
                            debug_assert_eq!(many, hits.len());
                            report_multiple_links(&format!("{owner}/{name}"), &branch, &hits);
                        }
                        Ok(None)
                    }
                };
            }
        } else if !quiet {
            ui::error(&format!("{} doesn’t exist locally.", ctx.repo));
            ui::hint(&format!("fetch it first: `agit clone {}`", ctx.repo));
            return Ok(None);
        }
    }

    // A native session id explicitly selects its registered claim.
    if let Some(t) = args.target.as_deref().filter(|target| *target != "@") {
        match locate(store, t)? {
            Located::Found(l) => {
                let l = *l;
                let agent = match (&args.name, &l.agent) {
                    (Some(n), _) => {
                        crate::input_argument(repo::valid_name(n))?;
                        n.clone()
                    }
                    (None, Some(a)) => a.clone(),
                    (None, None) => {
                        if !quiet {
                            ui::error("this session has no claimed repository or branch.");
                            ui::hint(&format!(
                                "agit import {} --from {} --into <owner/repo>@<branch>",
                                ui::session::shell_arg(&l.session_id),
                                ui::session::shell_arg(&l.source)
                            ));
                        }
                        return Ok(None);
                    }
                };
                return Ok(Some(Target::Legacy {
                    link: l,
                    agent,
                    branch: args.branch.clone(),
                }));
            }
            Located::Explained(code) => {
                let _ = code;
                return Ok(None);
            }
        }
    }

    if !quiet {
        ui::error("no explicit settlement target; provide owner/repo@branch or set AGIT_SESSION.");
        if let Some((slug, branch)) = super::status::folder_saved_session(&cwd) {
            ui::hint(&format!(
                "the conversation saved from this folder: `agit commit {slug}@{branch}`"
            ));
        } else if let Some(choice) = super::status::folder_saved_choice(&cwd) {
            ui::hint(&choice);
        }
        ui::hint("use `agit commit <owner>/<repo>@<branch>`, or an adopted native session id");
    }
    Ok(None)
}

/// The exact superseded link named by the runtime environment, if any.
///
/// Session ids are scoped by runtime in the store, so an exact `(runtime, id)` lookup neither
/// guesses by prefix nor collides when two runtimes happen to use the same id.
fn superseded_harness_link(store: &Store) -> crate::Result<Option<Link>> {
    let line = std::env::var("AGIT_SESSION")
        .ok()
        .and_then(|value| super::context::decode_session_env(&value));
    let mut candidates = Vec::new();
    for (variable, runtime) in crate::infra::runtime_session::ENV_SESSIONS {
        let Ok(session_id) = std::env::var(variable) else {
            continue;
        };
        if session_id.is_empty() {
            continue;
        }
        if let Some(link) = link::get(store, runtime, &session_id) {
            // When AGIT_SESSION is present it is the process's line identity. Ignore inherited
            // outer-runtime links on another line; otherwise an active outer link can mask the
            // superseded inner session that actually owns this process's transcript.
            if let Some((repo, branch)) = &line {
                let name = repo.rsplit('/').next().unwrap_or(repo);
                let same_line = link.branch.as_deref() == Some(branch.as_str())
                    && match link.owner.as_deref() {
                        Some(_) => super::context::slug_of_link(&link).as_deref() == Some(repo),
                        None => link.agent.as_deref() == Some(name),
                    };
                if !same_line {
                    continue;
                }
            }
            if !candidates.iter().any(|candidate: &Link| {
                candidate.source == link.source && candidate.session_id == link.session_id
            }) {
                candidates.push(link);
            }
        }
    }
    // An active exact identity wins over a stale one on the same line, matching ordinary
    // harness-context resolution. If several stale identities remain, refuse to guess.
    if candidates.iter().any(Link::is_active) {
        return Ok(None);
    }
    match candidates.as_slice() {
        [] => Ok(None),
        [link] => Ok(Some(link.clone())),
        _ => Err(ImplicitClaimRefusal(
            "this process carries multiple superseded runtime identities; implicit settlement cannot select the active replacement. Resume the session before committing, or provide an explicit owner/repo@branch target.".into(),
        ).into()),
    }
}

fn report_multiple_links(slug: &str, branch: &str, links: &[Link]) {
    ui::error(&format!(
        "{slug}@{branch} has {} active session links — can’t pick for you:",
        links.len()
    ));
    for link in links.iter().take(8) {
        println!(
            "  {:12} {}  agit commit {}",
            link.source,
            link::short(&link.session_id),
            link.session_id
        );
    }
    ui::hint("choose one session id above; `agit status` lists every stored link");
}

// ───────────────────── Settlement engine ──────────────────────

struct SettleOpts {
    codex_import: CodexImport,
    milestone: Option<String>,
    /// The turn that carries `milestone`; `None` is the last turn this settlement lands.
    milestone_turn: Option<u32>,
    tag: Option<String>,
    code: bool,
    completed_only: bool,
    native_completions: Vec<usize>,
    stop_receipt: Option<StopReceipt>,
    historical: bool,
    message: Option<String>,
    paths: Vec<String>,
    quiet: bool,
    /// The settlement opens a line for a project's capture of the session.
    capture: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct CodexImport {
    pub explicit_base: bool,
    pub max_executions: Option<usize>,
}

/// The commit one turn lands.
struct Chunk {
    /// The byte offset inside the settlement region that this turn's end covers.
    end_byte: usize,
    /// Native completions can share a user turn without changing its public ordinal.
    user_turn: Option<u32>,
    /// The text of the turn's first user prompt. The commit subject is cut from it only after the
    /// whole prompt is protected.
    prompt: String,
    events: usize,
    dropped: usize,
    /// When the turn's last timestamped native event happened, in Unix seconds.
    ended_at: Option<i64>,
}

/// Why the trailing turn cannot settle yet.
#[derive(Debug, Clone, PartialEq, Eq)]
enum InFlight {
    /// Only a user prompt; the agent has made no reply of any kind.
    Unanswered,
    /// The agent started a tool call whose result is not written back to the transcript yet;
    /// `name` is that tool.
    OpenCall { name: String },
    /// The runtime records native completions and the work after the last one has none yet.
    Unfinished,
}

/// Whether the last turn is still running.
///
/// Both tests are required. Looking only at "is there a reply" treats the moment the agent runs
/// `agit commit` from inside a turn as the end of that turn — it has already spoken and already
/// started a call (this very `agit commit`), so half a turn is cut and settled as a whole one,
/// and the bytes appended after the turn really ends can never join it: skipping by turn ordinal
/// finds the count unchanged and reports "nothing new". Once half a turn lands as a commit, that
/// turn's second half can only ever hang off the next turn.
///
/// Without a terminal native record, any open tool call ([`OpenCall`]) inside the trailing turn
/// means the turn has not ended. A call left open in an earlier turn does not count
/// — a later user prompt already closed that turn, and [`crate::domain::install`] fills in a
/// placeholder output for it when the transcript goes back into a runtime.
fn in_flight_tail(ir: &Session, open: &[OpenCall]) -> Option<InFlight> {
    let groups = crate::domain::turn::groups_of(ir);
    let last_g = groups.last()?;
    // A terminal native record closes canceled tools as well as successful replies.
    if last_g
        .iter()
        .any(|&index| ir.events[index].kind == EventKind::TurnEnd)
    {
        return None;
    }
    let answered = last_g.iter().any(|&j| {
        matches!(
            ir.events[j].kind,
            EventKind::AssistantReply
                | EventKind::ToolUse
                | EventKind::FileEdit
                | EventKind::CompactSummary
        )
    });
    if !answered {
        return Some(InFlight::Unanswered);
    }
    let events: Vec<_> = last_g.iter().map(|&index| &ir.events[index]).collect();
    if crate::adapter::get(&ir.runtime).is_ok_and(|adapter| !adapter.tail_is_complete(&events)) {
        return Some(InFlight::Unanswered);
    }
    let first_line = last_g.iter().filter_map(|&j| ir.events[j].line).min()?;
    open.iter()
        .find(|c| c.line >= first_line)
        .map(|c| InFlight::OpenCall {
            name: c.name.clone(),
        })
}

pub(super) fn has_in_flight_turn(runtime: &str, text: &str) -> crate::Result<bool> {
    let adapter = crate::adapter::get(runtime)?;
    let session = adapter.parse(text)?;
    if in_flight_tail(&session, &adapter.open_tool_calls(text)).is_some() {
        return Ok(true);
    }
    // Settlement leaves work after the last recorded completion in the runtime.
    if records_completions(runtime, text, &session) {
        let (end, _) = completion_boundaries(runtime, text, Vec::new(), false)?;
        return Ok(substantive_from(text, &session, end));
    }
    Ok(false)
}

/// The end of the last turn that settlement by ordinal counts as landed in a native transcript
/// whose branch head records `settled` turns; `None` when settlement selects new turns by the
/// retained LOG prefix instead, as it does for a runtime that closes turns natively and wherever
/// the transcript records completions ([`records_completions`]): a reply written after a turn
/// was settled is then a continuation that settles on its own.
///
/// Without completion records, every record up to the end of the head's last turn belongs
/// to that turn, including records written after the committed LOG ends: a reply finished after
/// its turn was settled waits for the next turn and is not offered on its own. A check that
/// asks whether a claim still holds settleable work must start here, or it demands a commit
/// that reports "nothing new".
pub(crate) fn ordinal_settled_end(
    runtime: &str,
    text: &str,
    settled: u32,
) -> crate::Result<Option<usize>> {
    let Some(last) = (settled as usize).checked_sub(1) else {
        return Ok(None);
    };
    let adapter = crate::adapter::get(runtime)?;
    let ir = adapter.parse(text)?;
    if closes_natively(adapter.as_ref(), &ir) || records_completions(runtime, text, &ir) {
        return Ok(None);
    }
    Ok(turn_chunks(text, &ir, &adapter.open_tool_calls(text))
        .get(last)
        .map(|chunk| chunk.end_byte))
}

/// How much of `region`, a transcript past a materialization baseline, precedes its first user
/// prompt when settlement selects turns without completion records; `None` when the runtime
/// closes turns natively or the region's records mark where executions complete
/// ([`records_completions`]).
///
/// Those records open no turn: settlement lands them with the next prompt and offers nothing
/// for them alone, so a check for settleable work starts after them. A runtime that closes turns
/// natively may be continuing a turn whose terminal record is not written yet; where completions
/// are recorded, a reply before the next prompt may be a continuation that settles on its own;
/// and a partial line may be the next prompt. None of them is skipped.
pub(crate) fn leading_turnless_len(runtime: &str, region: &str) -> crate::Result<Option<usize>> {
    let adapter = crate::adapter::get(runtime)?;
    let ir = adapter.parse(region)?;
    if closes_natively(adapter.as_ref(), &ir) || records_completions(runtime, region, &ir) {
        return Ok(None);
    }
    let prompt = ir
        .events
        .iter()
        .find(|event| event.kind == EventKind::UserPrompt)
        .and_then(|event| event.line)
        .unwrap_or(usize::MAX);
    Ok(Some(
        region
            .split_inclusive('\n')
            .enumerate()
            .take_while(|(index, line)| {
                *index < prompt
                    && (line.trim().is_empty()
                        || serde_json::from_str::<serde_json::Value>(line).is_ok())
            })
            .map(|(_, line)| line.len())
            .sum(),
    ))
}

pub(crate) fn completed_native_boundary(runtime: &str, text: &str) -> crate::Result<Option<u64>> {
    if runtime == "claude-code" {
        return Ok(crate::adapter::claude_code::completed_turn_boundary(text)
            .map(|boundary| boundary as u64));
    }
    let adapter = crate::adapter::get(runtime)?;
    let session = adapter.parse(text)?;
    if adapter.requires_turn_end()
        || (runtime == "opencode"
            && crate::adapter::opencode::records_execution_ends(text, &session))
    {
        // A returned tool or commentary message does not close the native user turn.
        let Some(line) = session
            .events
            .iter()
            .rev()
            .find(|event| event.kind == EventKind::TurnEnd)
            .and_then(|event| event.line)
        else {
            return Ok(None);
        };
        return Ok(Some(
            text.split_inclusive('\n')
                .take(line + 1)
                .map(str::len)
                .sum::<usize>() as u64,
        ));
    }
    Ok(turn_chunks(text, &session, &adapter.open_tool_calls(text))
        .last()
        .map(|chunk| chunk.end_byte as u64))
}

/// Settlement waits while the privacy worker has not protected what it would commit: nothing is
/// committed, and the next settlement tries again. A record the check cannot divide
/// (`refused`: its size, and the `owner/repo@branch` it would settle into) is named instead,
/// since settling again meets the same record.
///
/// For the RC supervisor (`supervised`), a check that could not run at all is a failure: the
/// supervisor reads a clean exit with nothing committed as "nothing to settle" and stops retrying,
/// so the turns would stay unsettled with nobody told.
fn privacy_pending(
    lk: &Link,
    quiet: bool,
    turns: usize,
    reason: Option<crate::domain::privacy::projector::Reason>,
    refused: Option<(usize, String)>,
    supervised: bool,
) -> CmdResult {
    let reason = crate::domain::privacy::service::reason_name(reason);
    let bytes = refused.as_ref().map(|(bytes, _)| *bytes as u64);
    crate::domain::privacy::pending::record(&lk.session_id, reason, turns, bytes);
    let unavailable = crate::domain::privacy::pending::worker_unavailable(reason);
    let outcome = if supervised && unavailable && refused.is_none() {
        ExitCode::Precondition
    } else {
        ExitCode::Ok
    };
    if !quiet {
        let plural = if turns == 1 { "" } else { "s" };
        if let Some((bytes, target)) = &refused {
            warn_refused_record(Some(target), *bytes as u64, turns);
            return Ok(ExitCode::Ok);
        }
        if unavailable {
            ui::warning(&format!(
                "the privacy check couldn't run: {turns} turn{plural} stay unsettled and are kept on this computer; the next attempt tries again"
            ));
            ui::hint(crate::domain::privacy::pending::WORKER_UNAVAILABLE_STEP);
            return Ok(outcome);
        }
        match crate::domain::privacy::pending::steps(reason) {
            None => ui::warning(&format!(
                "privacy check pending ({reason}): {turns} turn{plural} stay unsettled; the next settlement tries again"
            )),
            Some(steps) => {
                ui::warning(&format!(
                    "privacy check pending ({reason}): {turns} turn{plural} stay unsettled"
                ));
                for step in steps {
                    ui::hint(&step);
                }
            }
        }
    }
    Ok(outcome)
}

/// What settlement says of records the privacy check could not divide, whose largest parts it
/// left out of what agit keeps.
fn omitted_records_warning(records: usize) -> String {
    let (count, its) = if records == 1 {
        ("a record".to_owned(), "its")
    } else {
        (format!("{records} records"), "their")
    };
    format!(
        "{count} larger than the privacy check can divide had {its} largest parts left out of what agit saves and uploads; the conversation file on this computer still has them"
    )
}

fn warn_refused_record(target: Option<&str>, bytes: u64, turns: usize) {
    ui::warning(&format!(
        "privacy check refused a record of {}: it is larger than the check can divide, so {turns} turn{} stay unsettled, and settling again does not change that",
        super::mib(bytes),
        if turns == 1 { "" } else { "s" }
    ));
    ui::hint(&refused_record_hint(target));
}

/// The `owner/repo@branch` a link's conversation records into, once the link names all three.
pub(crate) fn drop_target(lk: &Link) -> Option<String> {
    Some(format!(
        "{}/{}@{}",
        lk.owner.as_deref()?,
        lk.agent.as_deref()?,
        lk.branch.as_deref()?
    ))
}

/// The next step for a conversation holding a record the privacy check cannot divide.
pub(crate) fn refused_record_hint(target: Option<&str>) -> String {
    match target {
        Some(target) => format!(
            "this conversation stays on this computer; to stop recording it: `agit project drop {target}` (`agit project undrop {target}` brings it back, and a later `agit save` of the conversation saves it into a new branch instead)",
            target = ui::session::shell_arg(target)
        ),
        None => "this conversation stays on this computer; to stop recording it: `agit project drop` inside it (`agit project undrop OWNER/REPO@BRANCH` brings it back, and a later `agit save` of the conversation saves it into a new branch instead)".into(),
    }
}

/// Tell the user why the trailing turn is not in this settlement and when it will be.
///
/// Saying so is required: `agit status` reports `in sync` and `agit push` publishes without
/// complaint — neither distinguishes "the last turn is still running". Without this line, what
/// the user sees is a turn stopped halfway on the web while every command says all is well.
fn explain_in_flight(why: &InFlight) {
    match why {
        InFlight::Unanswered => println!(
            "{}",
            ui::dim("  a turn is in flight — settle after the agent replies")
        ),
        InFlight::OpenCall { name } => {
            println!(
                "{}",
                ui::dim(&format!(
                    "  the current turn is still in flight: `{name}` was called and has not returned yet"
                ))
            );
            println!(
                "{}",
                ui::dim(
                    "  HEAD stays at the previous turn; run `agit commit` (then `agit push`) again once the agent finishes this one"
                )
            );
        }
        InFlight::Unfinished => println!(
            "{}",
            ui::dim(
                "  the agent is still working and has not completed since the last settled point — it settles when the agent finishes"
            )
        ),
    }
}

/// Cut the settlement region into one chunk per turn.
///
/// Line numbers come from the IR (`Event.line` is the 0-based line number of
/// `text.lines().enumerate()`). A turn with no line number merges into the next one: when the
/// turn splitter cannot give an exact boundary, better merged than cut in the wrong place.
/// **An in-flight trailing turn** (see [`in_flight_tail`]) does not enter the list.
fn turn_chunks(region: &str, ir: &Session, open: &[OpenCall]) -> Vec<Chunk> {
    // The byte extent of each line (newline included).
    let mut ends: Vec<usize> = vec![];
    let mut off = 0usize;
    for l in region.split_inclusive('\n') {
        off += l.len();
        ends.push(off);
    }
    if ends.is_empty() || *ends.last().unwrap() != region.len() {
        ends.push(region.len()); // the last line carries no newline
    }
    let groups = crate::domain::turn::groups_of(ir);
    let mut chunks: Vec<Option<Chunk>> = vec![];
    for g in &groups {
        let end_line = g.iter().filter_map(|&j| ir.events[j].line).max();
        // ends[i] is the byte offset after line i; the end of line l is ends[l].
        let end_byte = end_line.map(|l| ends.get(l).copied().unwrap_or(region.len()));
        let events = g.len();
        let dropped = g
            .iter()
            .filter(|&&index| ir.events[index].kind == EventKind::Other)
            .count();
        let ended_at = g
            .iter()
            .filter_map(|&j| ir.events[j].timestamp.as_deref())
            .filter_map(native_time)
            .max();
        chunks.push(end_byte.map(|e| {
            let members: Vec<_> = g.iter().map(|&j| &ir.events[j]).collect();
            let prompt = crate::domain::turn::prompt_of(&members)
                .unwrap_or_default()
                .to_owned();
            Chunk {
                end_byte: e,
                user_turn: None,
                prompt,
                events,
                dropped,
                ended_at,
            }
        }));
    }
    // `None` (a turn with no line number) merges into the next one: take the next known end.
    // When the whole chain has no line numbers, per-turn settlement is impossible (the caller
    // gets an empty list and degrades to a no-op report).
    let mut out: Vec<Chunk> = vec![];
    for (i, c) in chunks.iter().enumerate() {
        let c = match c {
            Some(c) => c,
            None => match chunks[i + 1..].iter().flatten().next() {
                Some(n) => n,
                None => continue, // no line numbers at all: the caller degrades to one chunk
            },
        };
        if out.last().is_some_and(|p: &Chunk| p.end_byte == c.end_byte) {
            continue; // a card merges into the next turn's boundary
        }
        out.push(Chunk {
            end_byte: c.end_byte,
            user_turn: None,
            prompt: c.prompt.clone(),
            events: c.events,
            dropped: c.dropped,
            ended_at: c.ended_at,
        });
    }
    // An in-flight trailing turn stays in the runtime. There is something to pop only when that
    // turn cut a chunk of its own: with no line number it never entered `out`, and popping would
    // take the turn before it instead.
    if in_flight_tail(ir, open).is_some() && chunks.last().is_some_and(|c| c.is_some()) {
        out.pop();
    }
    out
}

/// A native event timestamp in Unix seconds: RFC 3339 text, or epoch seconds or milliseconds.
fn native_time(text: &str) -> Option<i64> {
    if let Ok(at) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(at.timestamp());
    }
    let number = text.parse::<i64>().ok()?;
    // Epoch milliseconds pass ten to the twelfth long before epoch seconds could.
    Some(if number >= 1_000_000_000_000 {
        number / 1000
    } else {
        number
    })
}

/// Completion receipts affect settlement only; stored native evidence is never synthesized.
fn annotate_completed_boundaries(
    region: &str,
    ir: &mut Session,
    boundaries: &[usize],
) -> crate::Result<()> {
    let mut offset = 0;
    let line_ends: Vec<_> = region
        .split_inclusive('\n')
        .map(|line| {
            offset += line.len();
            offset
        })
        .collect();
    for boundary in boundaries {
        let line = line_ends
            .binary_search(boundary)
            .map_err(|_| anyhow::anyhow!("native completion does not end at a frozen record"))?;
        ir.events.push(
            crate::adapter::Event::text(EventKind::TurnEnd, String::new(), None).at_line(line),
        );
    }
    ir.events.sort_by_key(|event| event.line);
    Ok(())
}

/// One chunk per native completion, under the ordinal of the user turn it completes.
///
/// Which of them become commits is the caller's choice (see [`one_commit_per_turn`]).
fn completed_turn_chunks(
    region: &str,
    ir: &Session,
    open: &[OpenCall],
    retained_user_turn: bool,
    prior_timestamp: Option<i64>,
) -> Vec<Chunk> {
    let user_chunks = turn_chunks(region, ir, open);
    let mut offset = 0;
    let line_ends: Vec<_> = region
        .split_inclusive('\n')
        .map(|line| {
            offset += line.len();
            offset
        })
        .collect();
    let mut boundaries: Vec<_> = ir
        .events
        .iter()
        .filter(|event| event.kind == EventKind::TurnEnd)
        .filter_map(|event| event.line.and_then(|line| line_ends.get(line).copied()))
        .collect();
    boundaries.sort_unstable();
    boundaries.dedup();
    // A snapshot is dated by the events it covers, so a later completion of the same user turn
    // never lends its time to an earlier one. With no timestamp inside its range, the latest
    // timestamp before its end stands in.
    let ended_within = |start: usize, end: usize| {
        let latest = |from: usize| {
            ir.events
                .iter()
                .filter(|event| {
                    event
                        .line
                        .and_then(|line| line_ends.get(line))
                        .is_some_and(|&byte| byte > from && byte <= end)
                })
                .filter_map(|event| event.timestamp.as_deref())
                .filter_map(native_time)
                .max()
        };
        latest(start).or_else(|| latest(0).into_iter().chain(prior_timestamp).max())
    };
    let mut covered = 0;
    let mut completed = Vec::new();
    let mut previous = 0;
    let mut terminal = boundaries.into_iter().peekable();
    if retained_user_turn {
        let preamble_end = ir
            .events
            .iter()
            .find(|event| event.kind == EventKind::UserPrompt)
            .and_then(|event| event.line)
            .map_or(region.len(), |line| {
                line.checked_sub(1)
                    .and_then(|previous| line_ends.get(previous).copied())
                    .unwrap_or(0)
            });
        while terminal.peek().is_some_and(|&end| end <= preamble_end) {
            let end_byte = terminal.next().unwrap();
            completed.push(Chunk {
                end_byte,
                user_turn: Some(0),
                prompt: String::new(),
                events: 0,
                dropped: 0,
                ended_at: ended_within(covered, end_byte),
            });
            covered = end_byte;
        }
    }
    let closed = user_chunks.len().saturating_sub(1);
    let substantive = substantive_starts(region, ir);
    for (index, chunk) in user_chunks.into_iter().enumerate() {
        let mut ends = Vec::new();
        while let Some(&end) = terminal.peek() {
            if end > chunk.end_byte {
                break;
            }
            terminal.next();
            if end > previous {
                ends.push(end);
            }
        }
        // Only legacy groups need an implicit end. Bookkeeping after a native completion
        // belongs to a later snapshot, not another completion of the same user turn. Work after
        // it is different once a later prompt has closed the user turn: that work ended there,
        // however it ended, and without an end of its own it would open the next turn's commit.
        let last = ends.last().copied().unwrap_or(previous);
        if ends.is_empty()
            || (index < closed
                && substantive
                    .iter()
                    .any(|&start| start >= last && start < chunk.end_byte))
        {
            ends.push(chunk.end_byte);
        }
        for end_byte in ends {
            completed.push(Chunk {
                end_byte,
                user_turn: Some(index as u32 + 1),
                prompt: chunk.prompt.clone(),
                events: chunk.events,
                dropped: chunk.dropped,
                ended_at: ended_within(covered, end_byte),
            });
            covered = end_byte;
        }
        previous = chunk.end_byte;
    }
    completed
}

/// Whether this region's own records mark where native executions complete.
///
/// When they do, settlement cuts the region at its last completion: work after it stays in the
/// runtime even when it has answered and closed every call, because that state cannot be told
/// apart from a reply the runtime has not written yet. Settling it anyway lands half a turn, and
/// a continuation that runs without a new prompt (a background task's notification waking the
/// agent, a goal turn) would otherwise only ever land inside the next prompt's commit. A writer
/// that records no completions keeps the rule of [`in_flight_tail`].
///
/// Every settlement path reads the same evidence, so a hook, `agit commit`, an import and a
/// project capture cut a transcript at the same place. Claude Code's `stop_hook_summary` record
/// is not part of it: it exists only when Stop hooks are configured, lands only after they
/// return (so a Stop never sees its own), and can follow a call that has no output; the
/// terminal reply it follows is already the completion. A Codex region counts once it holds
/// the start of an execution: the region after a materialized baseline begins with no
/// completion record, and so does the region after a settlement that ended at one.
fn records_completions(runtime: &str, region: &str, ir: &Session) -> bool {
    if runtime == "opencode" {
        return crate::adapter::opencode::records_execution_ends(region, ir);
    }
    if runtime == "claude-code" {
        return crate::adapter::claude_code::records_stop_reasons(region);
    }
    if runtime == "codex" && crate::adapter::codex::records_execution_starts(region) {
        return true;
    }
    crate::adapter::get(runtime).is_ok_and(|adapter| adapter.requires_turn_end())
        && ir
            .events
            .iter()
            .any(|event| event.kind == EventKind::TurnEnd)
}

/// Whether the runtime closes its turns itself, by its own rule or with completion events.
fn closes_natively(adapter: &dyn crate::adapter::Adapter, ir: &Session) -> bool {
    adapter.requires_turn_end()
        || ir
            .events
            .iter()
            .any(|event| event.kind == EventKind::TurnEnd)
}

/// Every completion that can cut `region`, sorted, and the end of the last one.
///
/// `receipts` are completions proven from outside the transcript. Supervised settlement learns
/// of interrupted executions from its own receipts and so reads only terminal replies here.
fn completion_boundaries(
    runtime: &str,
    region: &str,
    mut boundaries: Vec<usize>,
    supervised: bool,
) -> crate::Result<(usize, Vec<usize>)> {
    let native = if runtime == "claude-code" {
        boundaries.extend(if supervised {
            crate::adapter::claude_code::completed_turn_boundaries(region)
        } else {
            crate::adapter::claude_code::ended_turn_boundaries(region)
        });
        0
    } else {
        completed_native_boundary(runtime, region)?.unwrap_or(0) as usize
    };
    boundaries.sort_unstable();
    boundaries.dedup();
    let end = native.max(boundaries.last().copied().unwrap_or(0));
    anyhow::ensure!(
        end <= region.len(),
        "native completion exceeds the frozen transcript"
    );
    Ok((end, boundaries))
}

/// A queued Stop covers conversation through its completed execution, excluding bookkeeping.
fn queued_completion_boundary(
    runtime: &str,
    bytes: &[u8],
    opts: &SettleOpts,
    origin: usize,
) -> crate::Result<Option<usize>> {
    let text = std::str::from_utf8(bytes)?;
    let adapter = crate::adapter::get(runtime)?;
    let ir = adapter.parse(text)?;
    let receipts = opts
        .native_completions
        .iter()
        .filter_map(|end| end.checked_sub(origin))
        .collect::<Vec<_>>();
    let end =
        if opts.completed_only || !receipts.is_empty() || records_completions(runtime, text, &ir) {
            completion_boundaries(runtime, text, receipts, opts.completed_only)?.0
        } else {
            turn_chunks(text, &ir, &adapter.open_tool_calls(text))
                .last()
                .map_or(0, |chunk| chunk.end_byte)
        };
    if substantive_from(text, &ir, end) {
        return Ok(None);
    }
    let starts = line_starts(text);
    Ok(ir
        .events
        .iter()
        .filter(|event| crate::adapter::is_conversation(event.kind))
        .filter_map(|event| event.line)
        .filter_map(|line| {
            starts
                .get(line)
                .map(|start| (*start, starts.get(line + 1).copied().unwrap_or(text.len())))
        })
        .filter(|(start, _)| *start < end)
        .map(|(_, next)| origin + next.min(end))
        .max())
}

/// Coverage must prove the same input prefix; offsets alone cannot certify a rewritten source.
fn queued_covered_tip<'a>(
    link: &'a Link,
    required: Option<usize>,
    bytes: &[u8],
    prepared: Option<&continuation::Prepared>,
    limit: usize,
) -> Option<&'a str> {
    let required = required? as u64;
    let proves = |end: u64, hash: &str| {
        if end < required || end > limit as u64 {
            return false;
        }
        let receipt = StopReceipt {
            bytes: end as usize,
            sha256: hash.to_owned(),
        };
        prepared.map_or_else(
            || receipt.proves(bytes),
            |prepared| prepared.proves(&receipt),
        )
    };
    if let (Some(end), Some(hash), Some(tip)) = (
        link.baseline_bytes,
        link.baseline_hash.as_deref(),
        link.materialized_from.as_deref(),
    ) && proves(end, hash)
    {
        return Some(tip);
    }
    link.native_checkpoint
        .iter()
        .chain(link.settled_prefixes.iter())
        .filter(|checkpoint| proves(checkpoint.bytes, &checkpoint.sha256))
        .min_by_key(|checkpoint| checkpoint.bytes)
        .map(|checkpoint| checkpoint.tip.as_str())
}

fn verify_queued_coverage(
    repo: &Repo,
    checkpoint: Option<&str>,
    branch_tip: Option<&str>,
) -> crate::Result<()> {
    if let Some(checkpoint) = checkpoint {
        let branch_tip = branch_tip.context("the queued Stop's covered branch is missing")?;
        repo.git(&["merge-base", "--is-ancestor", checkpoint, branch_tip])
            .context("the queued Stop's covered execution is absent from its branch")?;
    }
    Ok(())
}

/// The byte offset at which each line of `region` starts.
fn line_starts(region: &str) -> Vec<usize> {
    let mut offset = 0;
    region
        .split_inclusive('\n')
        .map(|line| {
            let start = offset;
            offset += line.len();
            start
        })
        .collect()
}

/// Byte offsets of the lines holding conversation, as opposed to runtime bookkeeping.
fn substantive_starts(region: &str, ir: &Session) -> Vec<usize> {
    let starts = line_starts(region);
    ir.events
        .iter()
        .filter(|event| crate::adapter::is_conversation(event.kind))
        .filter_map(|event| event.line.and_then(|line| starts.get(line).copied()))
        .collect()
}

fn substantive_from(region: &str, ir: &Session, from: usize) -> bool {
    substantive_starts(region, ir)
        .into_iter()
        .any(|start| start >= from)
}

/// Drop native completions that would add only bookkeeping to what is already settled.
///
/// A runtime's own end-of-turn record can land after the reply it closes was settled: Codex
/// writes it once its Stop hooks return. Committing it alone would add a commit to the turn that
/// carries no conversation. Its bytes join the next commit that does. A chunk cut at a user turn
/// always holds that turn's prompt and takes its ordinal from its position, so it stays.
fn without_bookkeeping_only<'a>(
    chunks: Vec<&'a Chunk>,
    region: &str,
    ir: &Session,
    settled: usize,
) -> Vec<&'a Chunk> {
    let substantive = substantive_starts(region, ir);
    let mut from = settled;
    chunks
        .into_iter()
        .filter(|chunk| {
            let adds = chunk.user_turn.is_none()
                || substantive
                    .iter()
                    .any(|&start| start >= from && start < chunk.end_byte);
            if adds {
                from = chunk.end_byte;
            }
            adds
        })
        .collect()
}

/// Keep one commit per user turn a settlement reaches: the last of that turn's completed chunks.
///
/// A settlement lands what completed since the previous one. Live, a Stop normally reaches one
/// execution, so each Stop adds one commit to its turn. A settlement that catches up on several
/// executions of one turn (an import, a project capture, `agit commit` after several Stops)
/// lands them together: a commit per execution would bury each prompt under the agent's own
/// wake-ups in a session that a background task keeps waking. The kept chunk ends at the turn's
/// last completion inside the settlement, so nothing after that completion settles, and the next
/// user turn still starts a commit of its own. Legacy chunks (no `user_turn`) are each a turn
/// and are never merged.
fn one_commit_per_turn(chunks: Vec<&Chunk>) -> Vec<&Chunk> {
    let mut kept: Vec<&Chunk> = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        match kept.last_mut() {
            Some(previous)
                if chunk.user_turn.is_some() && previous.user_turn == chunk.user_turn =>
            {
                *previous = chunk;
            }
            _ => kept.push(chunk),
        }
    }
    kept
}

/// Extend a committed snapshot with bytes written after a materialized runtime baseline.
///
/// The baseline is a rendering of HEAD's VIEW, not HEAD's evidence carrier. Re-wrapping the full
/// live prefix would therefore replace LOG with that projection and would also mint new envelope
/// provenance for every inherited VIEW event. Keep both committed sequences byte-for-byte and
/// envelope only the genuinely new runtime region. A compact event in the new region is the one
/// exception for VIEW: it intentionally starts a new projection at that boundary.
fn extend_materialized_snapshot(
    base_log: &str,
    base_view: &str,
    appended: &str,
    source: &str,
    session: &str,
) -> crate::Result<(String, String)> {
    let addition = transcript::wrap_lines(appended, source, session);
    let log = append_envelopes(base_log, &addition);

    let appended_ir = crate::adapter::get(source)?.parse(appended)?;
    let view = if transcript::last_compact_boundary(&appended_ir).is_some() {
        let projected = transcript::view_of_live(appended, source)?;
        transcript::wrap_lines(&projected, source, session)
    } else {
        append_envelopes(base_view, &addition)
    };
    Ok((log, view))
}

fn append_envelopes(base: &str, suffix: &str) -> String {
    let mut out = base.to_owned();
    if !out.is_empty() && !out.ends_with('\n') && !suffix.is_empty() {
        out.push('\n');
    }
    out.push_str(suffix);
    out
}

/// Whether a branch that no session link points at can still take a `-m` commit as a **file
/// line**.
///
/// Three things must hold at once: the caller passed `-m`, the branch already exists, and the
/// meta at its tip declares it a file line, or it is `main` and its tip carries no AgentGit
/// metadata, as a `main` the Hub or plain Git wrote does (an organization wiki started on the
/// Hub). Missing any one returns `None` and leaves the caller to treat it as a session line
/// (reporting the missing link) — a session line with no link is someone else's history, not
/// something to take over here.
fn file_line_target(
    repo_dir: &Path,
    slug: &str,
    branch: &str,
    has_message: bool,
    via: &'static str,
) -> Option<Target> {
    if !has_message {
        return None;
    }
    let repo = Repo::open(repo_dir)?;
    let tip = format!("refs/heads/{branch}");
    if !repo.has_ref(&tip) || !file_line_at(meta::read_at_ref(&repo, &tip).as_ref(), branch) {
        return None;
    }
    Some(Target::FileLine {
        repo_dir: repo_dir.to_path_buf(),
        slug: slug.to_string(),
        branch: branch.to_string(),
        via,
    })
}

/// Whether a branch whose tip carries `meta` is the file line: its meta says so, or it is
/// `main` with no AgentGit metadata at all.
fn file_line_at(meta: Option<&Meta>, branch: &str) -> bool {
    meta.map_or(branch == "main", Meta::is_file_line)
}

/// A `-m` commit on the file line: the same branch / lock / seal checks as [`settle`], then
/// straight into [`file_commit`] — there is no transcript to read and no session to claim.
fn settle_file_line(
    repo_dir: &Path,
    slug: &str,
    branch: &str,
    owner: &str,
    opts: SettleOpts,
) -> CmdResult {
    let quiet = opts.quiet;
    let Some(primary) = Repo::open(repo_dir) else {
        anyhow::bail!("{slug} doesn’t exist locally ({})", repo_dir.display());
    };
    // The file line's checkout: the main checkout itself while it sits on main, otherwise main's
    // linked worktree. `-m` takes the shared files staged in that checkout.
    let repo = match checkout_for_settlement(&primary, slug, branch)? {
        Ok(repo) => repo,
        Err(code) => return Ok(code),
    };
    if let Some(tx) = mergetx::locking(repo.root(), branch) {
        ui::error(&format!(
            "{} is locked by an open merge transaction ({} → {}).",
            tx.target, tx.source, tx.target
        ));
        ui::hint("`agit merge --status` shows progress; `--continue` to land / `--abort` to drop");
        return Ok(ExitCode::Precondition);
    }
    if super::branch::is_sealed(&repo, branch) {
        ui::error(&format!("`{branch}` is sealed — read-only."));
        return Ok(ExitCode::Policy);
    }
    let msg = opts
        .message
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("a file-line settlement needs `-m`"))?;

    let branch_ref = format!("refs/heads/{branch}");
    let tip = optional_branch_commit(&repo, &branch_ref)?;
    let head_meta = match tip.as_deref() {
        Some(tip) => meta::read_at_ref_result(&repo, tip)?,
        None => None,
    };
    anyhow::ensure!(
        file_line_at(head_meta.as_ref(), branch),
        "`{branch}` is not a file line — only the file line takes a session-less `-m` commit"
    );

    // The author fields come from `commit_author`, the same as on every other commit path: the
    // repository's own identity where it has one, otherwise the account's.
    let (name, email) = commit_author(&repo, owner)?;
    repo.git(&["config", "user.name", &name])?;
    repo.git(&["config", "user.email", &email])?;

    file_commit(
        &repo,
        slug,
        branch,
        tip.as_deref(),
        &head_meta,
        msg,
        &opts.paths,
        quiet,
    )
}

/// The checkout for the settlement's target branch. `Err(exit code)` means the reason is already
/// explained and the caller exits with that code.
///
/// Three cases: the branch exists → its own worktree (the main checkout stays on main, and two
/// concurrent session settlements each write their own); it does not exist and the repo already
/// has commits → refuse (a branch is born only from import / fork / new / run); a brand-new repo
/// → `symbolic-ref` moves the main checkout's HEAD from init's default main onto this session
/// branch, so the first turn commit lands on the session branch.
/// **main is the file line and never claims a session**: standing in with main would record the
/// opening turn of a conversation on the team's memory trunk.
fn checkout_for_settlement(
    primary: &Repo,
    slug: &str,
    branch: &str,
) -> crate::Result<Result<Repo, ExitCode>> {
    let target_ref = format!("refs/heads/{branch}");
    if primary.has_ref(&target_ref) {
        return Ok(Ok(super::worktree::checkout(primary, branch)?));
    }
    if primary.commit_count() > 0 {
        ui::error(&format!("{slug} has no branch `{branch}`."));
        ui::hint("branches are born only via import / fork / new / run");
        return Ok(Err(ExitCode::Precondition));
    }
    primary.git(&["symbolic-ref", "HEAD", &target_ref])?;
    Ok(Ok(primary.clone()))
}

/// The main settlement flow. Returns the process exit code.
fn settle(
    store: &Store,
    repo_dir: &Path,
    slug: &str,
    branch: &str,
    lk: Link,
    owner: &str,
    opts: SettleOpts,
) -> CmdResult {
    // Every way a turn is asked to settle onto a branch passes here, by a hook, by `agit commit`
    // with a session id, a ref, a bare branch or none, and from the MCP tool or the supervisor,
    // which run `agit commit`. An import records the branch the person names and is its own
    // answer.
    if !opts.historical
        && let Some(repo) = Repo::open(repo_dir)
        && let Some(refusal) = outside_folder(&repo, slug, branch, &lk)
    {
        anyhow::bail!("{refusal}");
    }
    let before = super::auto_push::branch_tip(repo_dir, branch);
    let quiet = opts.quiet;
    let result = settle_local(store, repo_dir, slug, branch, lk, owner, opts);
    super::upload_outcome::landed();
    if matches!(result, Ok(ExitCode::Ok)) && std::env::var_os("AGIT_LOCAL_AGENT_ID").is_none() {
        super::auto_push::after_settlement(repo_dir, slug, branch, before.as_deref(), quiet);
    }
    result
}

fn settle_local(
    store: &Store,
    repo_dir: &Path,
    slug: &str,
    branch: &str,
    lk: Link,
    owner: &str,
    opts: SettleOpts,
) -> CmdResult {
    crate::telemetry::measure_command(crate::telemetry::Operation::Settlement, || {
        settle_local_telemetry_inner(store, repo_dir, slug, branch, lk, owner, opts, None)
    })
}

#[allow(clippy::too_many_arguments)]
fn settle_local_telemetry_inner(
    store: &Store,
    repo_dir: &Path,
    slug: &str,
    branch: &str,
    mut lk: Link,
    owner: &str,
    opts: SettleOpts,
    mut requested: Option<&mut dyn QueuedStop>,
) -> CmdResult {
    let quiet = opts.quiet;
    if branch == "main" {
        if !quiet {
            // `commit` has no destination flag; a claim moves to a session branch by importing
            // the session there again.
            super::import::refuse_main_branch(
                "settle session turns onto",
                &format!(
                    "agit import {} --from {} --into {slug}@<session-branch> -y",
                    ui::session::shell_arg(&lk.session_id),
                    ui::session::shell_arg(&lk.source)
                ),
            );
        }
        return Ok(ExitCode::Precondition);
    }
    let preference = if !quiet && !repo_dir.join(".git").exists() {
        Some(super::config::choose_repo_auto_push()?)
    } else {
        None
    };
    let _branch_guard = link::lock_branch(store, slug, branch)?;
    // Target resolution happens before the branch lock. Re-read this exact link after taking it:
    // a concurrent prepare may have superseded or re-routed the claim while commit was waiting.
    // Keep this per-link guard alive through settlement: a reroute may use another branch lock,
    // so releasing it after the check leaves a window in which the old transcript can still land
    // on the old branch.
    let _link_guard = link::lock(store, &lk.source, &lk.session_id)?;
    // Missing or unreadable metadata cannot prove that the resolved claim remains active.
    let Some(current) = link::get(store, &lk.source, &lk.session_id) else {
        if let Some(request) = requested.as_mut() {
            request.withheld(StopWithheld::MissingLink)?;
        }
        if quiet {
            return Ok(ExitCode::Ok);
        }
        ui::error(
            "the attached session link is missing or unreadable; inspect its metadata before retrying settlement",
        );
        return Ok(ExitCode::Policy);
    };
    if current.merge_archive.is_some() {
        return archive::checked(Err(anyhow::anyhow!(
            "ordinary settlement Link changed to an archive role; retry with its exact native identity"
        )));
    }
    if let Some(request) = requested.as_mut()
        && !request.admits(&current)?
    {
        request.withheld(StopWithheld::AuthorityChanged)?;
        return Ok(ExitCode::Policy);
    }
    // A hook's selection cannot authorize a routing identity changed while it waits for locks.
    if quiet
        && (current.owner != lk.owner || current.agent != lk.agent || current.branch != lk.branch)
    {
        return Ok(ExitCode::Ok);
    }
    lk = current;
    let (target_owner, target_agent) = slug.split_once('/').unwrap_or(("", slug));
    if !link::claims_branch(&lk, target_owner, target_agent, branch) {
        if quiet {
            return Ok(ExitCode::Ok);
        }
        if !lk.is_active() {
            ui::error(&format!(
                "session {} was superseded by {} and can no longer advance {slug}@{branch}.",
                link::short(&lk.session_id),
                lk.superseded_by
                    .as_deref()
                    .unwrap_or("a newer runtime session")
            ));
            ui::hint(&format!(
                "preserve later work on a new line with `agit import {} --from {} --into {slug}@<new-branch>`",
                ui::session::shell_arg(&lk.session_id),
                ui::session::shell_arg(&lk.source)
            ));
        } else {
            let actual = match (
                lk.owner.as_deref(),
                lk.agent.as_deref(),
                lk.branch.as_deref(),
            ) {
                (owner, Some(agent), Some(branch)) => format!(
                    "{} / {} @ {}",
                    owner.unwrap_or("the legacy namespace"),
                    agent,
                    branch
                ),
                _ => "another destination".to_string(),
            };
            ui::error(&format!(
                "session {} no longer claims {slug}@{branch}; it now points at {actual}.",
                link::short(&lk.session_id)
            ));
        }
        ui::hint("resolve the current claim again with `agit status`");
        return Ok(ExitCode::Policy);
    }
    let fresh = !repo_dir.join(".git").exists();
    let primary = Repo::open_or_init(repo_dir)?;
    if fresh && let Some(preference) = &preference {
        preference.apply(&primary, slug)?;
    }
    let repo = match checkout_for_settlement(&primary, slug, branch)? {
        Ok(repo) => repo,
        Err(code) => return Ok(code),
    };

    // The merge transaction lock blocks **the locked branch**, not the whole repository.
    //
    // Locking a repository freezes a second session running in parallel, while a merge
    // transaction only CASes the target branch's head — settling another branch never touches it.
    //
    // The hook's suspension test reads `AGIT_MERGE_TX` from the session environment first (scoped
    // exactly to that merge agent session) and falls back to the lock file when it is absent. The
    // design says "suspend automatically for a session marked with AGIT_MERGE_TX", not "the whole
    // repository stops for the duration of the transaction".
    if quiet {
        if mergetx::hook_suspended(repo.root(), branch) {
            if let Some(request) = requested.as_mut() {
                request.withheld(StopWithheld::MergePaused)?;
            }
            return Ok(ExitCode::Ok);
        }
    } else if let Some(tx) = mergetx::locking(repo.root(), branch) {
        ui::error(&format!(
            "{} is locked by an open merge transaction ({} → {}).",
            tx.target, tx.source, tx.target
        ));
        ui::hint("`agit merge --status` shows progress; `--continue` to land / `--abort` to drop");
        return Ok(ExitCode::Precondition);
    }
    // A sealed branch is not writable.
    if super::branch::is_sealed(&repo, branch) {
        if let Some(request) = requested.as_mut() {
            request.withheld(StopWithheld::Sealed)?;
        }
        ui::error(&format!("`{branch}` is sealed — read-only."));
        ui::hint(&format!(
            "fork it to keep working: `agit fork {branch} -b <new> --resume`"
        ));
        return Ok(ExitCode::Policy);
    }

    // Source selection and settlement share one immutable branch parent.
    let settlement_tip = optional_branch_commit(&repo, &format!("refs/heads/{branch}"))?;
    let queued_prefix = requested.as_ref().map(|request| {
        let (bytes, sha256) = request.input_boundary();
        StopReceipt {
            bytes,
            sha256: sha256.to_owned(),
        }
    });
    let streamable_runtime =
        lk.source == "codex" || (lk.source == "claude-code" && lk.native_binding.is_none());
    let streamable = streamable_runtime
        && lk.baseline_bytes.is_none()
        && settlement_tip.is_some()
        && opts.message.is_none()
        && (opts.historical || std::env::var_os(SUPERVISOR_RESULT_ENV).is_none());
    if opts.codex_import.max_executions.is_some() {
        anyhow::ensure!(
            streamable && requested.is_none(),
            "this claim cannot be imported in separate native executions"
        );
        return large_native::import(store, &repo, branch, lk, owner, &opts);
    }
    let cap = crate::domain::storage::MAX_MATERIALIZED_BYTES as u64;
    let large_source = queued_prefix
        .as_ref()
        .is_some_and(|receipt| receipt.bytes as u64 > cap)
        || lk
            .native_checkpoint
            .as_ref()
            .is_some_and(|checkpoint| checkpoint.bytes > cap)
        || lk
            .resolve()
            .and_then(|path| std::fs::metadata(path).ok())
            .is_some_and(|metadata| metadata.len() > cap);
    let prepared = if (requested.is_some() && !large_source)
        || (lk.source == "claude-code" && opts.completed_only)
    {
        None
    } else {
        continuation::Prepared::read(&lk, &repo, settlement_tip.as_deref()).filter(|prepared| {
            queued_prefix
                .as_ref()
                .is_none_or(|receipt| prepared.proves(receipt))
        })
    };
    let read = (prepared.is_none() && !large_source).then(|| lk.read_bytes());
    let needs_stream = read
        .as_ref()
        .and_then(|read| read.as_ref().err())
        .is_some_and(|error| {
            use crate::adapter::native_snapshot::{BudgetHit, Limit, Unavailable};
            matches!(
                error.downcast_ref(),
                Some(
                    Unavailable::Limit(BudgetHit {
                        limit: Limit::Bytes | Limit::WorkingBytes | Limit::Records,
                        ..
                    }) | Unavailable::Changed
                )
            )
        });
    if prepared.is_none() && streamable && (large_source || needs_stream) {
        if let Some(request) = requested {
            let boundary = queued_prefix
                .as_ref()
                .expect("a queued save has an input boundary");
            let memory_link = lk.clone();
            let superseded = lk
                .native_checkpoint
                .as_ref()
                .is_some_and(|checkpoint| checkpoint.bytes > boundary.bytes as u64);
            let code =
                large_native::save_stop(store, &repo, branch, lk, owner, &opts, boundary, request)?;
            if code == ExitCode::Ok {
                let memory = if superseded {
                    crate::domain::stop_requests::MemoryOutcome::Superseded
                } else {
                    collect_settlement_memory(&primary, branch, slug, &memory_link, true, quiet)?
                };
                let current =
                    link::get_checked(store, &memory_link.source, &memory_link.session_id)?
                        .context("the queued Stop's Link is unavailable after settlement")?;
                let tip = optional_branch_commit(&primary, &format!("refs/heads/{branch}"))?;
                request.settled(&primary, &current, tip.as_deref(), true, memory)?;
            }
            return Ok(code);
        }
        let memory_link = lk.clone();
        let code = large_native::import(store, &repo, branch, lk, owner, &opts)?;
        if code == ExitCode::Ok && !opts.historical {
            collect_settlement_memory(&primary, branch, slug, &memory_link, false, quiet)?;
        }
        return Ok(code);
    }
    if prepared.is_none() && large_source {
        ui::error(
            "this save requires loading the entire transcript, which exceeds its memory budget",
        );
        return Ok(ExitCode::Policy);
    }
    let whole;
    let bytes = if let Some(prepared) = &prepared {
        prepared.bytes.as_slice()
    } else {
        let read = read.expect("whole-source saving has an admitted read");
        whole = read.map_err(|e| {
            if requested.is_some() {
                e.context(QueuedInputUnavailable)
            } else if quiet {
                anyhow::anyhow!("quiet: {e:#}")
            } else {
                e
            }
        })?;
        whole.as_slice()
    };
    let bytes = if let Some(receipt) = &queued_prefix {
        if let Some(prepared) = &prepared {
            anyhow::ensure!(prepared.proves(receipt), QueuedInputUnavailable);
            let end = receipt
                .bytes
                .checked_sub(prepared.state.origin as usize)
                .context(QueuedInputUnavailable)?;
            bytes.get(..end).context(QueuedInputUnavailable)?
        } else {
            receipt.prefix(bytes)?
        }
    } else {
        bytes
    };
    #[cfg(unix)]
    let opts = {
        let mut opts = opts;
        if lk.source == "claude-code" && opts.completed_only {
            let path = lk
                .resolve()
                .context("native completion transcript is unavailable")?;
            opts.native_completions = crate::rc::native_claude::completion::boundaries(
                lk.native_thread_id(),
                &path,
                bytes,
            )?;
        }
        opts
    };
    let mut opts = opts;
    if let Some(receipt) = opts.stop_receipt.take() {
        let proved = prepared.as_ref().map_or_else(
            || receipt.proves(bytes),
            |prepared| prepared.proves(&receipt),
        );
        anyhow::ensure!(proved || requested.is_none(), QueuedInputUnavailable);
        if proved {
            opts.native_completions.push(receipt.bytes);
        }
    }
    let origin = prepared
        .as_ref()
        .map_or(0, |prepared| prepared.state.origin as usize);
    let required = if requested.is_some() {
        queued_completion_boundary(&lk.source, bytes, &opts, origin)?
    } else {
        None
    };
    let covered_tip = requested
        .as_ref()
        .and_then(|_| {
            queued_covered_tip(
                &lk,
                required,
                bytes,
                prepared.as_ref(),
                origin + bytes.len(),
            )
        })
        .map(str::to_owned);
    verify_queued_coverage(&primary, covered_tip.as_deref(), settlement_tip.as_deref())?;
    if let Some(tip) = &covered_tip
        && (lk
            .native_checkpoint
            .as_ref()
            .is_some_and(|checkpoint| checkpoint.bytes > (origin + bytes.len()) as u64)
            || lk
                .baseline_bytes
                .is_some_and(|end| end > (origin + bytes.len()) as u64))
        && let Some(request) = requested.as_mut()
    {
        // Current memory cannot be attributed to an older execution once a later prefix lands.
        request.settled(
            &primary,
            &lk,
            Some(tip),
            true,
            crate::domain::stop_requests::MemoryOutcome::Superseded,
        )?;
        return Ok(ExitCode::Ok);
    }
    if let Some(request) = requested.as_mut() {
        request.saving(settlement_tip.as_deref(), covered_tip.is_some())?;
    }
    let memory_link = lk.clone();
    let milestone = opts.milestone.is_some();
    let code = if covered_tip.is_some() {
        ExitCode::Ok
    } else {
        settle_bytes_at(
            store,
            &repo,
            slug,
            branch,
            lk,
            bytes,
            owner,
            opts,
            fresh,
            quiet,
            settlement_tip,
            prepared.as_ref(),
        )?
    };

    // Memory: what changed in the runtime directory since the last sync is collected onto this
    // branch as one file commit. Collect it even when the transcript has no new turn — memory can
    // be edited between turns. A failure here does not drag down a settlement that already
    // landed.
    //
    // The strict RC path's result file must name the branch's **final** tip: the supervisor
    // compares it against the post-settlement watermark, and since the memory commit lands after
    // the transcript commits, the receipt moves forward with it; when there is only memory and no
    // new turn, the receipt is written here too.
    let memory = if code == ExitCode::Ok {
        collect_settlement_memory(
            &primary,
            branch,
            slug,
            &memory_link,
            requested.is_some(),
            quiet,
        )?
    } else {
        crate::domain::stop_requests::MemoryOutcome::NotApplicable
    };
    if milestone && !quiet {
        super::memory::remind_pending(&primary, branch);
    }
    if code == ExitCode::Ok && memory_link.baseline_bytes.is_some() {
        let Some(mut current) = link::get(store, &memory_link.source, &memory_link.session_id)
        else {
            return Ok(code);
        };
        let (target_owner, target_agent) = slug.split_once('/').unwrap_or(("", slug));
        if !link::claims_branch(&current, target_owner, target_agent, branch) {
            if !quiet {
                ui::warning(
                    "the session link changed destination while memory was collected — leaving the new claim in place",
                );
            }
            return Ok(code);
        }
        let candidate = primary.git(&["rev-parse", &format!("refs/heads/{branch}")])?;
        if advance_materialized_tip(&primary, &mut current, candidate.trim())? {
            link::write(store, &current)?;
        }
    }
    if let Some(request) = requested {
        if code == ExitCode::Ok {
            let current = link::get_checked(store, &memory_link.source, &memory_link.session_id)?
                .context("the queued Stop's Link is unavailable after settlement")?;
            let tip = optional_branch_commit(&primary, &format!("refs/heads/{branch}"))?;
            let checkpoint = queued_covered_tip(
                &current,
                required,
                bytes,
                prepared.as_ref(),
                origin + bytes.len(),
            );
            verify_queued_coverage(&primary, checkpoint, tip.as_deref())?;
            request.settled(
                &primary,
                &current,
                tip.as_deref(),
                checkpoint.is_some(),
                memory,
            )?;
        } else {
            request.withheld(StopWithheld::SaveFailed)?;
        }
    }
    Ok(code)
}

fn collect_settlement_memory(
    primary: &Repo,
    branch: &str,
    slug: &str,
    memory_link: &Link,
    queued: bool,
    quiet: bool,
) -> crate::Result<crate::domain::stop_requests::MemoryOutcome> {
    use crate::domain::stop_requests::MemoryOutcome;
    let mut memory = MemoryOutcome::NotApplicable;
    if let Some(cwd) = memory_link.cwd.as_deref() {
        if queued {
            super::hooks::clean_runtime_memory(&memory_link.source, Some(Path::new(cwd)));
        }
        match super::memory::collect(primary, branch, slug, &memory_link.source, Path::new(cwd)) {
            Ok(Some(report)) => {
                memory = if report.tracking_off {
                    MemoryOutcome::TrackingOff
                } else {
                    MemoryOutcome::Collected {
                        changed: report.commit.is_some(),
                        withheld: !report.refused.is_empty()
                            || !report.pending.is_empty()
                            || !report.not_text.is_empty()
                            || !report.privacy_excluded.is_empty(),
                        warnings: !report.warnings.is_empty(),
                    }
                };
                // Record the receipt before reporting: the commit is a fact, and a warning in
                // the report (the baseline was not written) does not change it.
                if let Some(commit) = &report.commit {
                    record_supervisor_result(commit)?;
                }
                if !quiet {
                    super::memory::report_collect(&report, branch);
                }
            }
            Ok(None) => {}
            Err(error) => {
                memory = MemoryOutcome::Failed;
                if !quiet {
                    ui::warning(&format!("memory was not collected: {error:#}"));
                }
            }
        }
    }
    Ok(memory)
}

/// Each archive or file edge must preserve the runtime's materialized context before its
/// watermark advances. Endpoint equality cannot hide an intervening context change.
fn advance_materialized_tip(repo: &Repo, link: &mut Link, candidate: &str) -> crate::Result<bool> {
    let Some(source) = link.materialized_from.as_deref() else {
        return Ok(false);
    };
    if source == candidate
        || crate::domain::archive_history::verify_materialized_chain(repo, source, candidate)
            .is_err()
    {
        return Ok(false);
    }
    link.materialized_from = Some(candidate.to_string());
    Ok(true)
}

fn record_supervisor_prepared() -> crate::Result<()> {
    if let Some(path) = std::env::var_os(SUPERVISOR_PREPARED_ENV) {
        std::fs::write(path, b"prepared\n")?;
    }
    #[cfg(test)]
    if let Some(hook) = SETTLEMENT_PREPARED_HOOK.with(|slot| slot.borrow_mut().take()) {
        hook();
    }
    Ok(())
}

fn record_supervisor_result(commit_sha: &str) -> crate::Result<()> {
    let Some(path) = std::env::var_os(SUPERVISOR_RESULT_ENV) else {
        return Ok(());
    };
    anyhow::ensure!(
        !commit_sha.is_empty(),
        "strict supervisor settlement produced an empty commit id"
    );
    std::fs::write(Path::new(&path), format!("{commit_sha}\n"))?;
    Ok(())
}

/// Resolve one exact branch ref without collapsing Git failures into the unborn-branch case.
///
/// `git_opt(rev-parse)` cannot distinguish a genuinely absent ref from a corrupt ref/object store
/// or a Git execution error. `for-each-ref` gives us a successful, strict enumeration (including
/// warnings for broken refs); filtering its result ourselves also avoids confusing `main` with
/// `main/child`. Once found, the object must still peel to a commit.
fn optional_branch_commit(repo: &Repo, branch_ref: &str) -> crate::Result<Option<String>> {
    if let Some(commit) = repo.native_branch_commit(branch_ref) {
        return Ok(Some(commit));
    }
    let output = crate::infra::git_runtime::command()
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(repo.root())
        .args(["for-each-ref", "--format=%(refname)", "--", branch_ref])
        .output()
        .map_err(|error| {
            anyhow::anyhow!("git for-each-ref {branch_ref} failed to start: {error}")
        })?;
    if !output.status.success() {
        anyhow::bail!(
            "git for-each-ref {branch_ref} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    anyhow::ensure!(
        output.stderr.is_empty(),
        "git for-each-ref {branch_ref} reported corruption: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let refs = String::from_utf8(output.stdout)
        .map_err(|_| anyhow::anyhow!("git for-each-ref returned a non-UTF-8 ref name"))?;
    let mut exact = refs.lines().filter(|name| *name == branch_ref);
    if exact.next().is_none() {
        return Ok(None);
    }
    anyhow::ensure!(
        exact.next().is_none(),
        "git for-each-ref returned {branch_ref} more than once"
    );
    let commit = repo.git(&["rev-parse", "--verify", &format!("{branch_ref}^{{commit}}")])?;
    anyhow::ensure!(
        !commit.is_empty(),
        "git rev-parse returned an empty commit id for {branch_ref}"
    );
    Ok(Some(commit))
}

/// Snapshot every ordinary worktree path into an immutable tree for an unborn branch.
///
/// The historical root-commit path staged through the real index and invoked `git commit`, which
/// meant a second first writer could silently observe the branch created by the winner and parent
/// its already-consumed turn onto that mutable HEAD. Build the shared-file portion in a temporary
/// index instead. AgentGit-owned paths are removed from that index and installed explicitly by
/// [`unborn_session_snapshot_files`], so neither the real index nor the worktree changes before the
/// expected-absent ref CAS.
fn unborn_worktree_tree(repo: &Repo) -> crate::Result<String> {
    let empty_tree = super::plumbing::raw_git(
        repo,
        &["hash-object", "-w", "-t", "tree", "--stdin"],
        Some(""),
    )?;
    let git_dir = repo.git(&["rev-parse", "--absolute-git-dir"])?;
    // Seed from the real index so paths already staged with `git add -f` remain tracked even when
    // the worktree's ignore rules would hide them from a brand-new index. The temporary index sits
    // beside the real one so Git's split-index extension can still resolve sharedindex objects.
    let temporary_index = tempfile::Builder::new()
        .prefix("agit-unborn-index-")
        .tempfile_in(git_dir.trim())?
        .into_temp_path();
    let index: &std::path::Path = temporary_index.as_ref();
    let real_index = file_commit_git_path(repo, "index")?;
    match std::fs::copy(&real_index, index) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::remove_file(index)?;
        }
        Err(error) => {
            return Err(anyhow::anyhow!(
                "cannot snapshot the real index {} for an unborn settlement: {error}",
                real_index.display()
            ));
        }
    }
    let run = |args: &[&str]| -> crate::Result<String> {
        let output = crate::infra::git_runtime::command()
            .arg("--no-replace-objects")
            .arg("-C")
            .arg(repo.root())
            .args(args)
            .env("GIT_INDEX_FILE", index)
            .output()?;
        if !output.status.success() {
            anyhow::bail!(
                "git {} failed while building an unborn settlement tree: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    };

    if !index.exists() {
        run(&["read-tree", "--empty"])?;
    }
    // This deliberately matches the old root `git add -A`: the worktree layer wins over any
    // pre-existing staged layer, ignored untracked files stay ignored, and tracked deletions land.
    run(&["add", "-A", "--", "."])?;
    let managed = [
        meta::FILE,
        meta::LEGACY_LOG_FILE,
        meta::LEGACY_VIEW_FILE,
        meta::LOG_FILE,
        meta::VIEW_FILE,
        meta::EVENTS_DIR,
    ];
    let mut reset = vec!["reset", "-q", empty_tree.trim(), "--"];
    reset.extend(managed);
    run(&reset)?;
    let tree = run(&["write-tree"])?;
    let tree = tree.trim().to_owned();
    let leaked: Vec<String> = repo
        .ls_tree_result(&tree)?
        .into_iter()
        .filter(|path| meta::is_storage_path(path))
        .collect();
    anyhow::ensure!(
        leaked.is_empty(),
        "unborn settlement tree still contains managed storage paths: {}",
        leaked.join(", ")
    );
    let mut edits = Vec::new();
    for path in repo.ls_tree_result(&tree)? {
        let Some(entry) = file_commit_tree_entry(repo, &tree, &path)? else {
            continue;
        };
        if entry.kind != "blob" || !matches!(entry.mode.as_str(), "100644" | "100755") {
            continue;
        }
        let bytes = read_protected_file_blob(repo, &entry.oid, &path)?;
        if let Some(protected) = protect_shared_file_text(repo, &path, &bytes)? {
            edits.push((path, Some(protected.into_bytes())));
        }
    }
    Ok(super::plumbing::tree_apply_owned(repo, &tree, edits).unwrap_or(tree))
}

/// Install one canonical v1 session snapshot on top of an unborn branch's shared-file tree.
///
/// `plumbing::session_snapshot_tree` also performs a checked-out-HEAD upgrade preflight, which is
/// correct for an existing branch but cannot resolve `HEAD^{commit}` while this branch is unborn.
/// The caller has already proved the root namespace is free in the worktree; this helper only
/// performs immutable tree edits and keeps user-owned `.gitattributes` rules.
fn unborn_session_snapshot_files(
    repo: &Repo,
    base_tree: &str,
    files: std::collections::BTreeMap<String, Vec<u8>>,
    meta_text: &str,
) -> crate::Result<String> {
    let attributes = super::plumbing::regular_blob_text_at(repo, base_tree, meta::ATTRS_FILE)?;
    let mut edits: std::collections::BTreeMap<String, Option<Vec<u8>>> = repo
        .ls_tree_result(base_tree)?
        .into_iter()
        .filter(|path| meta::is_storage_path(path))
        .map(|path| (path, None))
        .collect();
    for (path, bytes) in files {
        edits.insert(path, Some(bytes));
    }
    edits.insert(meta::FILE.to_owned(), Some(meta_text.as_bytes().to_vec()));
    edits.insert(
        meta::ATTRS_FILE.to_owned(),
        Some(storage::attributes_text_strict(attributes.as_deref())?.into_bytes()),
    );
    super::plumbing::tree_apply_owned(repo, base_tree, edits.into_iter().collect())
}

/// Whether a native commit builds only what is new onto its base: it keeps the base's event files
/// it would write again unchanged, and with a verified checkpoint it reads no settled event. A
/// debug build's `AGIT_TEST_REWRITE_SNAPSHOT` turns both off, so a test can build the same
/// snapshot both ways and compare the trees; a release build ignores the variable.
fn settles_incrementally() -> bool {
    #[cfg(debug_assertions)]
    if std::env::var_os("AGIT_TEST_REWRITE_SNAPSHOT").is_some() {
        return false;
    }
    true
}

/// Where the link's native checkpoint ends, when it is for `tip` and the transcript's first that
/// many bytes still hash to what it recorded.
fn verified_checkpoint(lk: &Link, tip: Option<&str>, bytes: &[u8]) -> Option<usize> {
    use sha2::Digest as _;
    let checkpoint = lk.native_checkpoint.as_ref()?;
    let end = usize::try_from(checkpoint.bytes).ok()?;
    (Some(checkpoint.tip.as_str()) == tip
        && bytes
            .get(..end)
            .is_some_and(|prefix| hex::encode(sha2::Sha256::digest(prefix)) == checkpoint.sha256))
    .then_some(end)
}

/// The content half of a settlement (its own function so tests can build bytes directly and skip
/// the runtime-directory lookup).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn settle_bytes(
    store: &Store,
    repo: &Repo,
    slug: &str,
    branch: &str,
    lk: Link,
    bytes: &[u8],
    owner: &str,
    opts: SettleOpts,
    fresh: bool,
    quiet: bool,
) -> CmdResult {
    let tip = optional_branch_commit(repo, &format!("refs/heads/{branch}"))?;
    settle_bytes_at(
        store, repo, slug, branch, lk, bytes, owner, opts, fresh, quiet, tip, None,
    )
}

#[allow(clippy::too_many_arguments)]
fn settle_bytes_at(
    store: &Store,
    repo: &Repo,
    slug: &str,
    branch: &str,
    mut lk: Link,
    bytes: &[u8],
    owner: &str,
    opts: SettleOpts,
    fresh: bool,
    quiet: bool,
    settlement_tip: Option<String>,
    prepared: Option<&continuation::Prepared>,
) -> CmdResult {
    let materialized_mode = lk.baseline_bytes.is_some();
    // The transcript read as text borrows its bytes; only one that isn't valid UTF-8 gets a
    // repaired copy. Settlement holds several transcript-sized buffers at once, so each copy that
    // isn't needed raises the size at which a long conversation runs out of memory.
    let text: std::borrow::Cow<'_, str> = if materialized_mode {
        std::borrow::Cow::Borrowed(std::str::from_utf8(bytes).map_err(|error| {
            anyhow::anyhow!("materialized runtime transcript is not valid UTF-8: {error}")
        })?)
    } else {
        String::from_utf8_lossy(bytes)
    };
    // Snapshot the persisted claim before parsing can fill its cwd/watermark fields. The caller
    // holds the link lock for the entire settlement, so this remains the exact CAS value.
    let mut link_at_entry = lk.clone();
    let mut link_disk_at_entry = lk.to_json().ok().map(|j| format!("{j}\n").into_bytes());
    let source_origin = prepared.map_or(0, |p| p.state.origin as usize);
    let absolute_len = source_origin + bytes.len();
    let has_head = settlement_tip.is_some();
    // A milestone or tag named in this command replaces one waiting on the link. Without one, the
    // waiting request rides along and lands with the first turn that ends at or after the point
    // where it was asked for.
    let explicit_request = opts.milestone.is_some() || opts.tag.is_some();
    let mut opts = opts;
    if let Some(tag) = opts.tag.as_deref()
        && let Some(code) = super::tag::refuse_session_tag(repo, tag)?
    {
        return Ok(code);
    }
    let pending_from = match &lk.pending_milestone {
        Some(pending) if !explicit_request && opts.milestone_turn.is_none() => {
            opts.milestone = pending.summary.clone();
            opts.tag = pending.tag.clone();
            Some(usize::try_from(pending.from_bytes).unwrap_or(usize::MAX))
        }
        _ => None,
    };
    if materialized_mode
        && let Some(source_tip) = lk.materialized_from.as_deref()
        && settlement_tip.as_deref() != Some(source_tip)
        && !settlement_tip.as_deref().is_some_and(|candidate| {
            crate::domain::archive_history::verify_materialized_chain(repo, source_tip, candidate)
                .is_ok()
        })
    {
        if !quiet {
            let current_tip = settlement_tip.as_deref().unwrap_or("an unborn branch");
            ui::error(&format!(
                "session {} was materialized from {source_tip}, but {slug}@{branch} now points to {current_tip}.",
                link::short(&lk.session_id)
            ));
            ui::hint(
                "refusing to append this runtime's turns onto history that advanced independently",
            );
            ui::hint(&format!(
                "preserve the runtime on its own line: `agit import {} --into {slug}@<new-branch> --onto {source_tip}`",
                lk.session_id
            ));
        }
        return Ok(ExitCode::Policy);
    }
    let recovered = lk
        .privacy_recovery
        .as_ref()
        .map(|binding| {
            lk.native_privacy_recovery()?;
            anyhow::ensure!(
                materialized_mode,
                "private recovery requires a materialized runtime"
            );
            RecoveredSnapshot::load_bound(
                repo,
                binding,
                settlement_tip
                    .as_deref()
                    .context("private recovery has no branch tip")?,
            )
        })
        .transpose()?;
    let head_meta = if let Some(snapshot) = recovered.as_ref() {
        Some(snapshot.metadata.clone())
    } else if let Some(tip) = settlement_tip.as_deref() {
        // Once a branch has a commit, absence and corruption are different states:
        // malformed/non-UTF-8/invalid meta must stop every mutating path instead of being
        // mistaken for an old v0 branch.
        Some(meta::read_at_ref_result(repo, tip)?.ok_or_else(|| {
            anyhow::anyhow!(
                "existing branch tip {tip} has no {}; adopt or repair it explicitly before committing",
                meta::FILE
            )
        })?)
    } else {
        None
    };
    // The form always comes from `meta.line`. Inferring it from "does the tree hold a session
    // file" misreads a new session branch, which has no log.jsonl either until its first turn
    // lands, as a file line — that is the W1 deadlock.
    let file_line = head_meta.as_ref().is_some_and(|m| m.is_file_line());

    use crate::domain::privacy::{
        projector::{Mode as PrivacyMode, Status as PrivacyStatus},
        service as privacy,
    };
    let mut native_prefix = (0usize, String::new());
    let mut settled_prefix: Option<std::borrow::Cow<'_, native::Settled>> = None;

    // ── Materialized baseline or native continuation ──
    let (region_start, region, head_turn_base) = if let Some(base) = lk.baseline_bytes {
        let base = base as usize;
        if bytes.len() < base {
            ui::error(
                "the live transcript is shorter than its materialization baseline — it was truncated.",
            );
            ui::hint(
                "transcripts are append-only. Investigate with `agit doctor`; if unrecoverable, re-adopt with `agit import`",
            );
            return Ok(ExitCode::Policy);
        }
        if let Some(h) = &lk.baseline_hash {
            let actual = hex::encode(sha2::Sha256::digest(&bytes[..base]));
            use sha2::Digest as _;
            if &actual != h {
                ui::error(
                    "the live transcript was rewritten (non-append) inside its materialization baseline.",
                );
                ui::hint(
                    "those bytes belong to branch history; this session can never settle again — start a fresh line: `agit fork <branch> -b <new>`",
                );
                return Ok(ExitCode::Policy);
            }
        }
        let head_turn = head_meta.as_ref().and_then(|s| s.turn).unwrap_or(0);
        (base, &text[base..], head_turn)
    } else if let Some(prepared) = prepared {
        native_prefix = (prepared.context_len, String::new());
        settled_prefix = Some(std::borrow::Cow::Borrowed(&prepared.settled));
        (
            0,
            &text[..],
            head_meta
                .as_ref()
                .and_then(|snapshot| snapshot.turn)
                .expect("verified continuation has a turn ordinal"),
        )
    } else if let Some(prefix) = verified_checkpoint(&lk, settlement_tip.as_deref(), bytes)
        .filter(|_| settles_incrementally())
        .zip(settlement_tip.as_deref())
        .filter(|_| {
            head_meta.as_ref().is_some_and(|snapshot| {
                !snapshot.is_file_line()
                    && !snapshot.session.is_empty()
                    && snapshot.turn.is_some()
                    && snapshot.layout == meta::LayoutVersion::V1
            })
        })
        .and_then(|(checkpoint, tip)| native::Settled::at(repo, tip, &text[..], checkpoint))
    {
        // Native continuation through a verified checkpoint: the transcript's first bytes are the
        // ones the branch tip settled, which the continuity compare would prove by reading every
        // settled event. The settled ids come from the tip's LOG instead, and its event files stay.
        native_prefix = (prefix.end(), String::new());
        let settled = head_meta
            .as_ref()
            .and_then(|snapshot| snapshot.turn)
            .expect("a settled part is taken only with a turn ordinal");
        settled_prefix = Some(std::borrow::Cow::Owned(prefix));
        (0, &text[..], settled)
    } else {
        // Native continuation: the continuity check, against the committed envelope blob.
        let committed = match head_meta.as_ref() {
            // Unborn repositories and file lines legitimately have no session carrier. A newborn
            // session line may also be unclaimed until its first settled turn.
            None => String::new(),
            Some(snapshot) if snapshot.is_file_line() || snapshot.session.is_empty() => {
                String::new()
            }
            Some(_) => {
                let tip = settlement_tip
                    .as_deref()
                    .expect("committed metadata requires a frozen branch tip");
                storage::materialize_at(repo.root(), tip, meta::LOG_FILE).map_err(|error| {
                    anyhow::anyhow!("cannot read committed LOG at {tip}: {error:#}")
                })?
            }
        };
        let checkpoint_verified =
            verified_checkpoint(&lk, settlement_tip.as_deref(), bytes).is_some();
        // Compared as settled unless the live transcript diverges from it, so the settled history
        // is borrowed rather than copied for the common case.
        let comparable: std::borrow::Cow<'_, str> = if !checkpoint_verified
            && transcript::continuity(&committed, &text) == Continuity::Diverged
        {
            std::borrow::Cow::Owned(
                privacy::transform(Some(repo.root()), &committed, PrivacyMode::HydrateEnvelopes)
                    .content,
            )
        } else {
            std::borrow::Cow::Borrowed(&committed)
        };
        let Some(retained) =
            crate::domain::privacy::continuity::retain_prefix(&committed, &comparable, &text)?
        else {
            ui::error(NOT_CONTINUED);
            ui::hint(
                "import the changed session onto a separate branch to preserve both histories",
            );
            return Ok(ExitCode::Policy);
        };
        native_prefix = retained;
        // A prefix proven against the frozen tip without the checkpoint becomes that tip's
        // checkpoint. Otherwise a settlement that lands nothing (privacy pending, an unfinished
        // turn) leaves no checkpoint behind, and every retry hydrates the whole committed
        // history through the privacy worker again.
        if !checkpoint_verified
            && let Some(tip) = settlement_tip.as_deref()
            && !committed.is_empty()
            && std::str::from_utf8(bytes).is_ok()
        {
            use sha2::Digest as _;
            let checkpoint = link::NativeCheckpoint {
                tip: tip.to_owned(),
                bytes: native_prefix.0 as u64,
                sha256: hex::encode(sha2::Sha256::digest(&bytes[..native_prefix.0])),
            };
            lk.native_checkpoint = Some(checkpoint.clone());
            // Persist only the checkpoint, onto the claim as it was read, under the same CAS as
            // the final watermark write; the final write then compares against this one.
            let current = std::fs::read(link::link_path(store, &lk.source, &lk.session_id)).ok();
            if current.is_some() && current == link_disk_at_entry {
                link_at_entry.native_checkpoint = Some(checkpoint);
                link::write(store, &link_at_entry)?;
                link_disk_at_entry = link_at_entry
                    .to_json()
                    .ok()
                    .map(|j| format!("{j}\n").into_bytes());
            }
        }
        let settled = head_meta.as_ref().and_then(|s| s.turn).map(|t| t as usize);
        // No turn ordinal (a newborn session line, or history pushed in from outside): parse
        // the committed content and count its turns.
        let settled = match settled {
            Some(n) => n,
            None => {
                if committed.trim().is_empty() {
                    0
                } else {
                    let src = head_meta
                        .as_ref()
                        .map(|m| m.runtime.as_str())
                        .filter(|r| !r.is_empty())
                        .unwrap_or("codex");
                    match transcript::unwrap_strict(&committed)
                        .ok()
                        .and_then(|t| crate::adapter::get(src).ok().and_then(|a| a.parse(&t).ok()))
                    {
                        Some(ir) => crate::domain::turn::chain_of(&ir).len(),
                        None => 0,
                    }
                }
            }
        };
        (0, &text[..], settled as u32)
    };

    if file_line {
        // A file line takes file commits only; any transcript input is refused.
        if !region.trim().is_empty() && opts.message.is_none() {
            ui::error(&format!(
                "`{branch}` is the file line — it takes `agit commit -m` (pure files), not transcript turns."
            ));
            ui::hint("start a session: `agit new -b <name>` (inherits this line’s memory/skills)");
            return Ok(ExitCode::Precondition);
        }
    }

    // Parse the settlement region. A newborn session line's meta may not carry a runtime yet
    // (import knows only what the link says), so an empty value falls back to inference instead
    // of looking up an adapter by the empty string.
    let runtime = if materialized_mode {
        // A slow-path resume may cross harnesses. The link names the runtime that is producing the
        // appended bytes; HEAD names the runtime that produced the inherited envelopes.
        lk.source.clone()
    } else {
        head_meta
            .as_ref()
            .map(|m| m.runtime.clone())
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| {
                crate::adapter::infer_runtime(region)
                    .unwrap_or(&lk.source)
                    .to_string()
            })
    };
    let parse = |text: &str| match prepared {
        Some(prepared) => prepared.parse(text),
        None => crate::adapter::get(&runtime).and_then(|adapter| adapter.parse(text)),
    };
    let ir = match parse(region) {
        Ok(ir) => ir,
        Err(e) => {
            if !quiet {
                ui::error(&format!("failed to parse the increment: {e:#}"));
            }
            return Ok(if quiet {
                ExitCode::Ok
            } else {
                ExitCode::Precondition
            });
        }
    };
    // This is where the link's cwd is filled in.
    //
    // `import` cannot reach it (claude-code's index has no cwd field), and this is the one place
    // that makes good on the line `agit import` prints: "working dir: filled in when a version is
    // recorded". The cwd is the authority a zero-argument command resolves its context from —
    // without it, `agit commit` and `agit status` after an import cannot tell where they are.
    // Settlement is the first moment the transcript has actually been read, and the cwd the
    // transcript states is more trustworthy than the process's current directory; fall back to
    // the latter only when the transcript gives none.
    if lk.cwd.is_none() {
        lk.cwd = ir.cwd.clone().filter(|c| !c.is_empty()).or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        });
    }

    let open_calls = crate::adapter::get(&runtime)
        .map(|a| a.open_tool_calls(region))
        .unwrap_or_default();
    let mut in_flight = in_flight_tail(&ir, &open_calls);
    // Receipts name absolute transcript offsets; only those inside this region can cut it.
    let receipts: Vec<usize> = opts
        .native_completions
        .iter()
        .filter_map(|end| {
            end.checked_sub(source_origin + region_start)
                .filter(|end| *end > 0)
        })
        .collect();
    let completion_cut = prepared.is_some()
        || opts.completed_only
        || !receipts.is_empty()
        || records_completions(&runtime, region, &ir);
    let native_completions = completion_cut
        || ir
            .events
            .iter()
            .any(|event| event.kind == EventKind::TurnEnd);
    let chunks = if completion_cut {
        // Recovery can read a newer native snapshot than the completed turn that queued it.
        let (end, boundaries) =
            completion_boundaries(&runtime, region, receipts, opts.completed_only)?;
        if in_flight.is_none() && substantive_from(region, &ir, end) {
            in_flight = Some(InFlight::Unfinished);
        }
        let completed = &region[..end];
        let adapter = crate::adapter::get(&runtime)?;
        let mut completed_ir = parse(completed)?;
        annotate_completed_boundaries(completed, &mut completed_ir, &boundaries)?;
        completed_turn_chunks(
            completed,
            &completed_ir,
            &adapter.open_tool_calls(completed),
            materialized_mode && head_turn_base > 0,
            prepared.and_then(|p| p.state.max_timestamp),
        )
    } else if native_completions {
        completed_turn_chunks(
            region,
            &ir,
            &open_calls,
            materialized_mode && head_turn_base > 0,
            prepared.and_then(|p| p.state.max_timestamp),
        )
    } else {
        turn_chunks(region, &ir, &open_calls)
    };

    let new_chunks: Vec<&Chunk> = if native_completions && !materialized_mode {
        // The retained prefix proves exact content, including a partially captured user turn.
        // Ordinals cannot skip continuations because several native turns can share one prompt.
        chunks
            .iter()
            .filter(|chunk| chunk.end_byte > native_prefix.0)
            .collect()
    } else if !materialized_mode && region_start == 0 && head_turn_base > 0 {
        chunks.iter().skip(head_turn_base as usize).collect()
    } else {
        chunks.iter().collect()
    };
    let new_chunks = without_bookkeeping_only(
        new_chunks,
        region,
        &ir,
        if materialized_mode {
            0
        } else {
            native_prefix.0
        },
    );
    // Supervised settlement keeps each native completion it catches up on as its own commit.
    let mut new_chunks = if opts.completed_only {
        new_chunks
    } else {
        one_commit_per_turn(new_chunks)
    };
    let tail = region.rsplit('\n').find(|l| !l.is_empty()).unwrap_or("");
    let half_written = !tail.is_empty() && serde_json::from_str::<serde_json::Value>(tail).is_err();
    let turn_running = in_flight.is_some() || half_written;
    // A milestone or tag named now belongs to the turn running now, or with none running to the
    // last turn this settlement would land, even when the privacy budget lands only the turns
    // before it: the request is pinned to that point, and waits on the link until a turn
    // ending at or after it lands.
    let request_from = if explicit_request && opts.milestone_turn.is_none() {
        if turn_running {
            Some(absolute_len)
        } else {
            new_chunks
                .last()
                .map(|c| source_origin + region_start + c.end_byte)
        }
    } else {
        pending_from
    };

    if new_chunks.is_empty() {
        // A named milestone turn is a request this settlement must fulfil; landing nothing is
        // not success for it.
        if let Some(wanted) = opts.milestone_turn {
            ui::error(&format!(
                "turn #{wanted} is not among the turns this settlement lands: there is nothing new to settle"
            ));
            return Ok(ExitCode::Usage);
        }
        if explicit_request && opts.message.is_none() {
            let saved = head_meta
                .as_ref()
                .filter(|metadata| metadata.is_session_line())
                .and_then(|metadata| metadata.turn);
            return match (saved, settlement_tip.as_deref()) {
                (Some(turn), Some(tip)) if !turn_running => {
                    let named = NamedTurn {
                        tip,
                        turn,
                        metadata: head_meta.as_ref().expect("a saved turn has metadata"),
                        owner,
                    };
                    name_saved_turn(
                        store,
                        repo,
                        branch,
                        lk,
                        &link_disk_at_entry,
                        &opts,
                        named,
                        quiet,
                    )
                }
                _ => wait_for_turn(
                    store,
                    repo,
                    lk,
                    &link_disk_at_entry,
                    &opts,
                    absolute_len,
                    quiet,
                ),
            };
        }
        if opts.message.is_none()
            && recovered.is_none()
            && let (Some(tip), Some(metadata), Some(binding)) = (
                settlement_tip.as_deref(),
                head_meta.as_ref(),
                lk.native_binding.as_ref(),
            )
            && !metadata.is_file_line()
            && metadata.runtime_instances.contains(&lk.session_id)
            && !metadata.runtime_instances.contains(&binding.thread_id)
        {
            // Source-qualified identity and native UUID jointly prove saved runtime fields.
            // Preserve the completed turn and its event objects when only that proof is absent.
            anyhow::ensure!(
                binding.key()? == lk.session_id,
                "native capture identity changed"
            );
            let mut metadata = metadata.clone();
            metadata.committer_account = credentials::current_account()?;
            metadata.runtime_instances.push(binding.thread_id.clone());
            metadata.kind = Kind::File;
            metadata.milestone = None;
            if let Err(pending) = privacy::protect_metadata(repo.root(), &mut metadata) {
                return privacy_pending(&lk, quiet, 0, pending.reason, None, opts.completed_only);
            }
            let tree = super::plumbing::tree_apply_owned(
                repo,
                tip,
                vec![
                    (
                        meta::FILE.into(),
                        Some(meta::to_text(&metadata)?.into_bytes()),
                    ),
                    ("privacy/envelope.json".into(), None),
                ],
            )?;
            record_supervisor_prepared()?;
            let (name, email) = commit_author(repo, owner)?;
            let commit = super::plumbing::commit_tree_as(
                repo,
                &tree,
                &[tip],
                "agit: record native capture identity",
                (&name, &email),
            )?;
            maybe_interleave_publication(repo, branch);
            super::plumbing::update_branch_cas_and_refresh(repo, branch, &commit, tip, false)?;
            if lk.materialized_from.is_some() {
                lk.materialized_from = Some(commit.clone());
                let current =
                    std::fs::read(link::link_path(store, &lk.source, &lk.session_id)).ok();
                if current.is_none() || current == link_disk_at_entry {
                    link::write_settled(store, &lk)?;
                }
            }
            record_supervisor_result(&commit)?;
            return Ok(ExitCode::Ok);
        }
        // No new turn. Two legal moves remain: a `-m` file commit, or a no-op.
        if let Some(msg) = &opts.message {
            let public_meta = if recovered.is_some() {
                meta::read_at_ref_result(
                    repo,
                    settlement_tip.as_deref().expect("recovery branch tip"),
                )?
            } else {
                head_meta.clone()
            };
            return file_commit(
                repo,
                slug,
                branch,
                settlement_tip.as_deref(),
                &public_meta,
                msg,
                &opts.paths,
                quiet,
            );
        }
        if !quiet {
            let tip_id = settlement_tip
                .as_deref()
                .map(|tip| tip[..10.min(tip.len())].to_string())
                .unwrap_or_default();
            ui::info(format_args!("nothing new since {tip_id}."));
            let tail = region.rsplit('\n').find(|l| !l.is_empty()).unwrap_or("");
            if !tail.is_empty() && serde_json::from_str::<serde_json::Value>(tail).is_err() {
                println!(
                    "{}",
                    ui::dim(
                        "  skipped a half-written trailing line (in-flight turns don’t settle)"
                    )
                );
            } else if let Some(why) = &in_flight {
                explain_in_flight(why);
            }
        }
        return Ok(ExitCode::Ok);
    }

    if opts.message.is_some() {
        ui::error("there are turns to settle — a `-m` file commit isn’t legal right now.");
        ui::hint(
            "settle turns with `agit commit` first; shared-file changes go through `agit commit -m`",
        );
        return Ok(ExitCode::Precondition);
    }

    // Privacy sees only the complete native suffix selected by the settlement boundary.
    let privacy_start = if materialized_mode {
        region_start
    } else {
        native_prefix.0
    };
    let privacy_end = region_start + new_chunks.last().expect("non-empty chunks").end_byte;
    let mut protected_increment = privacy::transform(
        Some(repo.root()),
        &text[privacy_start..privacy_end],
        PrivacyMode::ProtectJsonl,
    );
    // Only turns the privacy worker processed under the whole policy settle; the rest waits for
    // the next settlement. A backlog larger than one budget therefore settles over several
    // settlements, and no byte the worker did not protect reaches the branch.
    let (processed, processed_len) =
        privacy::processed(&protected_increment, &text[privacy_start..privacy_end]);
    let processed_end = if protected_increment.status == PrivacyStatus::Partial {
        privacy_start
    } else {
        privacy_start + processed_len
    };
    let refused_record = (protected_increment.reason
        == Some(crate::domain::privacy::projector::Reason::Oversize))
    .then(|| {
        text[processed_end..privacy_end]
            .split_inclusive('\n')
            .map(str::len)
            .max()
            .unwrap_or(0)
    });
    let settled = new_chunks
        .iter()
        .take_while(|chunk| {
            let end = region_start + chunk.end_byte;
            end <= processed_end && (processed_end == privacy_end || text[..end].ends_with('\n'))
        })
        .count();
    let unsettled = new_chunks.len() - settled;
    if settled == 0 {
        // No turn lands now, so a milestone or tag named in this command waits on the link for
        // the turn it names, its summary protected as wait_for_turn protects it. When even that
        // protection cannot run, the command says the milestone was not recorded.
        if explicit_request && let Some(from) = request_from {
            let summary = match &opts.milestone {
                Some(summary) => match privacy::protect_for_commit(
                    Some(repo.root()),
                    summary,
                    PrivacyMode::ProtectText,
                ) {
                    Ok(protected) => Some(protected),
                    Err(_) => return milestone_unprotected(quiet),
                },
                None => None,
            };
            lk.pending_milestone = Some(link::PendingMilestone {
                summary,
                tag: opts.tag.clone(),
                from_bytes: from as u64,
            });
            if !write_link_unless_moved(store, &lk, &link_disk_at_entry)? {
                ui::error(
                    "the session link changed while this command ran; the milestone was not recorded",
                );
                ui::hint("run the same command again");
                return Ok(ExitCode::Precondition);
            }
            if !quiet {
                ui::info(format_args!(
                    "the turn this milestone names hasn't been saved yet; it goes on it when it is saved"
                ));
            }
        }
        return privacy_pending(
            &lk,
            quiet,
            unsettled,
            protected_increment.reason,
            refused_record.map(|bytes| (bytes, format!("{slug}@{branch}"))),
            opts.completed_only,
        );
    }
    let privacy_end = if unsettled > 0 {
        new_chunks.truncate(settled);
        let end = region_start + new_chunks.last().expect("settled chunks").end_byte;
        // Protection keeps one output line for each native input line.
        let lines = text[privacy_start..end].split_inclusive('\n').count();
        let kept = processed
            .split_inclusive('\n')
            .take(lines)
            .map(str::len)
            .sum();
        protected_increment.content.truncate(kept);
        protected_increment.unprocessed = 0;
        end
    } else {
        privacy_end
    };
    let mut protected_full = if materialized_mode {
        text[..region_start].to_owned()
    } else {
        native_prefix.1
    };
    if materialized_mode {
        protected_full.push_str(&protected_increment.content);
    } else if protected_full.is_empty() {
        // Only the materialized path reads the increment again, so a native one hands its
        // buffer over rather than holding a second copy of it.
        protected_full = std::mem::take(&mut protected_increment.content);
    } else {
        protected_full.push_str(&std::mem::take(&mut protected_increment.content));
    }
    protected_full.push_str(&text[privacy_end..]);
    let materialized_projection = if materialized_mode {
        Some(native::Projection::new(
            &text[privacy_start..privacy_end],
            &protected_increment.content,
        )?)
    } else {
        None
    };

    // Slow-path resume materializes only HEAD VIEW. Preserve HEAD LOG as the immutable evidence
    // prefix and HEAD VIEW as the provenance-bearing projection prefix; the runtime baseline is
    // merely a derived copy and must never be wrapped back over either one. V0 snapshots could
    // legally carry VIEW-only surgery markers, so make those reachable while retaining the old LOG
    // bytes as an exact prefix before the first v1 snapshot is built.
    let materialized_base = if materialized_mode {
        let snapshot = head_meta.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "a materialized session cannot settle without a committed HEAD snapshot"
            )
        })?;
        let tip = settlement_tip
            .as_deref()
            .expect("materialized settlement requires a frozen branch tip");
        let (log, view) = if let Some(snapshot) = recovered.as_ref() {
            snapshot.verify(repo)?;
            if lk.native_privacy_recovery()? {
                (snapshot.log.to_string(), snapshot.view.to_string())
            } else {
                let view = snapshot.legacy_evidence_view()?.to_string();
                let log = storage::make_view_reachable(&snapshot.log, &view)?;
                (log, view)
            }
        } else {
            let log =
                storage::materialize_at(repo.root(), tip, meta::LOG_FILE).map_err(|error| {
                    anyhow::anyhow!("cannot read committed LOG at {tip}: {error:#}")
                })?;
            let view =
                storage::materialize_at(repo.root(), tip, meta::VIEW_FILE).map_err(|error| {
                    anyhow::anyhow!("cannot read committed VIEW at {tip}: {error:#}")
                })?;
            (log, view)
        };
        let log = if snapshot.layout == meta::LayoutVersion::V0 {
            storage::make_view_reachable(&log, &view)?
        } else {
            log
        };
        Some((log, view))
    } else {
        None
    };

    // Prove the metadata destination is contained in the repository before either storage bytes
    // or an optional --code side commit can be created. meta::write repeats the check at publish
    // time; this early boundary prevents a rejected meta symlink from leaving a half-upgraded tree.
    meta::ensure_write_safe(repo.root())?;

    // Root LOG/VIEW/events were ordinary user paths in v0. Prove that both the immutable source
    // tree and the real checkout leave that namespace free before the first v1 byte is written (or
    // before --code can create its side commit). V1 snapshots instead rely on storage's topology
    // checks below, which also reject symlinked event namespaces.
    if has_head
        && head_meta
            .as_ref()
            .map(|snapshot| snapshot.layout)
            .unwrap_or(meta::LayoutVersion::V0)
            == meta::LayoutVersion::V0
    {
        let tip = settlement_tip
            .as_deref()
            .expect("v0 upgrade preflight requires a frozen branch tip");
        super::plumbing::ensure_v1_upgrade_preflight(repo, tip)?;
    } else if !has_head {
        // Root LOG/VIEW/events are user-owned until the first v1 commit is published. Refuse an
        // unborn settlement before object construction rather than overwriting tracked, ignored
        // or untracked bytes while materializing the winning checkout after its CAS.
        super::plumbing::ensure_v1_namespace_available_in_worktree(repo)?;
    }

    // Object construction must use the frozen baseline even if another writer advances the ref.
    maybe_interleave_settlement(repo, branch);

    // ── One commit per turn ──
    //
    // The identity is the one the branch already claimed; a newborn session line (between
    // `import` creating the branch and its first turn) has claimed none, and the first turn mints
    // it here on the spot — that moment is what `session_hash` exists for.
    let claim = head_meta
        .as_ref()
        .map(|m| m.session.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let cwd = lk.cwd.clone().unwrap_or_default();
            meta::session_hash(&cwd, protected_full.as_bytes())
        });
    let source = runtime.as_str();

    let (author, email) = commit_author(repo, owner)?;

    let cwd = lk.cwd.clone().unwrap_or_else(|| ".".into());
    let total = new_chunks.len();
    let turn_number = |i: usize, c: &Chunk| {
        c.user_turn.map_or(head_turn_base + 1 + i as u32, |turn| {
            if materialized_mode {
                head_turn_base + turn
            } else {
                prepared.map_or(0, |p| p.state.prompts_before) + turn
            }
        })
    };
    // Several native completions can share one user turn; the milestone goes on the last. A
    // request goes on the first turn ending at or after the point it was asked for; when none
    // of the turns landing now reaches it, it waits on the link.
    let milestone_index = match (opts.milestone_turn, request_from) {
        (None, Some(from)) => new_chunks
            .iter()
            .position(|c| source_origin + region_start + c.end_byte >= from),
        (None, None) => total.checked_sub(1),
        (Some(wanted), _) => {
            let found = new_chunks
                .iter()
                .enumerate()
                .rev()
                .find(|(i, c)| turn_number(*i, c) == wanted)
                .map(|(i, _)| i);
            if found.is_none() {
                let first = new_chunks.first().map(|c| turn_number(0, c));
                let last = new_chunks.last().map(|c| turn_number(total - 1, c));
                ui::error(&format!(
                    "turn #{wanted} is not among the turns this settlement lands (#{} to #{})",
                    first.unwrap_or_default(),
                    last.unwrap_or_default()
                ));
                return Ok(ExitCode::Usage);
            }
            found
        }
    };
    crate::telemetry::runtime(&lk.source);
    let mut last_sha = String::new();
    let mut milestone_sha = None;
    // Every branch, including an unborn one, is settled without touching the real index/worktree:
    // build every turn as an unreachable object chain first, then move the ref once with the
    // frozen old-tip expectation. In particular, two first writers both expect the ref to be
    // absent; exactly one root commit can publish and the loser cannot parent onto mutable HEAD.
    let old_head = settlement_tip;
    let mut pending_parent = old_head.clone();
    let mut landed = Vec::with_capacity(total);

    // --code: commit the code repo before the last chunk, so the anchor names the new sha.
    //
    // The code checkout is the directory `agit commit --code` runs in, not the claim's recorded
    // cwd: the claim records where the runtime was launched, and an agent (a fork in particular)
    // may edit a different checkout. Committing in the launch directory puts the commit on the
    // user's own branch there, with none of the agent's changes in it.
    let code_dir = if opts.code {
        std::env::current_dir()?.to_string_lossy().into_owned()
    } else {
        cwd.clone()
    };
    let mut code_anchor: Option<(String, Completeness)> = None;
    if opts.code {
        match code_commit(&code_dir, &format!("{slug}@{branch}"))? {
            CodeCommit::Anchored(code, completeness) => code_anchor = Some((code, completeness)),
            CodeCommit::Skipped => {}
            CodeCommit::Untracked(paths) => {
                refuse_untracked_code_paths(&code_dir, &paths);
                return Ok(ExitCode::Precondition);
            }
        }
    }
    let cwd_state = if opts.historical {
        None
    } else {
        meta::cwd_state_of(Path::new(&code_dir))
    };
    let unborn_base_tree = if old_head.is_none() {
        Some(unborn_worktree_tree(repo)?)
    } else {
        None
    };

    if !quiet && total > 1 {
        ui::progress(format_args!("  preparing {total} turns"));
    }
    let observed_code = code_anchor
        .as_ref()
        .map(|(code, _)| code.clone())
        .or_else(|| meta::code_of(Path::new(&code_dir)));
    let mut observations = Meta::new(claim.clone(), source.to_string(), cwd.clone());
    observations.committer_account = credentials::current_account()?;
    observations.fork_origin = head_meta.as_ref().and_then(|head| head.fork_origin.clone());
    observations.source_ref = head_meta.as_ref().and_then(|head| head.source_ref.clone());
    observations.source_commit = head_meta
        .as_ref()
        .and_then(|head| head.source_commit.clone());
    // Only a line's first settlement can mark it a capture; later ones carry what it says.
    let first_turn = head_meta
        .as_ref()
        .is_none_or(|head| !head.is_session_line() || head.turn.is_none());
    observations.capture = head_meta
        .as_ref()
        .and_then(|head| head.capture.clone())
        .or_else(|| {
            (opts.capture && first_turn).then(|| meta::CaptureOrigin {
                runtime: source.to_string(),
                session: lk.session_id.clone(),
            })
        });
    observations.session_privacy = match head_meta.as_ref().filter(|head| head.is_session_line()) {
        Some(head) => head.session_privacy.clone(),
        None => Some(match &lk.session_privacy {
            Some(privacy) => privacy.clone(),
            None => crate::domain::session_privacy::SessionPrivacy::new(
                observations.committer_account.clone(),
            )?,
        }),
    };
    observations.runtime_instances.push(lk.session_id.clone());
    if lk.native_thread_id() != lk.session_id {
        observations
            .runtime_instances
            .push(lk.native_thread_id().to_owned());
    }
    observations.cwd_is_agent_repository = crate::domain::repo::Repo::open(Path::new(&cwd))
        .and_then(|code| {
            let code = code
                .common_dir_with_policy(crate::domain::repo::ReadPolicy::LocalOnly)
                .ok()?;
            let agent = repo
                .common_dir_with_policy(crate::domain::repo::ReadPolicy::LocalOnly)
                .ok()?;
            code.canonicalize().ok().zip(agent.canonicalize().ok())
        })
        .is_some_and(|(code, agent)| code == agent);
    observations.code = observed_code.clone();
    observations.cwd_state = cwd_state.clone();
    observations.milestone = opts.milestone.clone();
    // A bound source whose home cannot be resolved records no title rather than one read from
    // this process's default home.
    observations.title = lk.native_home().ok().and_then(|home| {
        crate::adapter::native_title::native_title_after(
            source,
            lk.native_thread_id(),
            &text,
            home.as_deref(),
            prepared.map_or(&[], |p| p.titles.as_slice()),
        )
    });
    if let Err(pending) = privacy::protect_metadata(repo.root(), &mut observations) {
        return privacy_pending(
            &lk,
            quiet,
            new_chunks.len(),
            pending.reason,
            None,
            opts.completed_only,
        );
    }
    let mut native = if materialized_base.is_none() {
        Some(native::NativeSnapshots::new(
            &text,
            &protected_full,
            &ir,
            source,
            &claim,
            new_chunks.last().expect("non-empty chunks").end_byte,
            settled_prefix.as_deref(),
        )?)
    } else {
        None
    };
    // Native bytes, redaction and code observations must be immutable before another turn
    // can run. Memory collection is a separate file commit and cannot advance this boundary.
    record_supervisor_prepared()?;
    for (i, c) in new_chunks.iter().enumerate() {
        let turn_no = turn_number(i, c);
        let milestone_here = milestone_index == Some(i);
        let absolute_end = source_origin + region_start + c.end_byte;
        if !quiet && total > 1 {
            ui::progress(format_args!("  building turn {}/{}", i + 1, total));
        }

        let mut snap = observations.clone();
        snap.kind = Kind::Turn;
        snap.turn = Some(turn_no);
        snap.baseline_bytes = Some(absolute_end as u64);
        let last = i + 1 == total;
        if !last {
            snap.cwd_state = None;
        }
        if !milestone_here {
            snap.milestone = None;
        }
        // Historical imports cannot prove the workspace state at any captured turn. During
        // live settlement, only the last turn can use the workspace state observed now.
        snap.completeness = if opts.historical || !last {
            snap.code.as_ref().map(|_| Completeness::Unknown)
        } else {
            code_anchor.as_ref().map(|(_, k)| *k).or_else(|| {
                snap.code.as_ref().map(|_| {
                    if cwd_state_is_dirty(cwd_state.as_ref()) {
                        Completeness::Partial
                    } else {
                        Completeness::Exact
                    }
                })
            })
        };
        if milestone_here {
            snap.milestone = match opts.milestone.as_deref().map(|value| {
                privacy::protect_for_commit(Some(repo.root()), value, PrivacyMode::ProtectText)
            }) {
                None => None,
                Some(Ok(value)) => Some(value),
                Some(Err(pending)) => {
                    return privacy_pending(
                        &lk,
                        quiet,
                        new_chunks.len(),
                        pending.reason,
                        None,
                        opts.completed_only,
                    );
                }
            };
        }
        // The message is assembled from protected parts: the subject is cut from the protected
        // prompt, the milestone line is the protected milestone, and the code line is a commit
        // id. Plain publication sends this message as written. The pass over the assembled
        // message is a backstop for a part added without protection; it cannot repair a cut
        // through a raw value, which is why the prompt is protected before the subject is cut.
        let prompt = if c.prompt.trim().is_empty() {
            String::new()
        } else {
            match privacy::protect_for_commit(
                Some(repo.root()),
                &c.prompt,
                PrivacyMode::ProtectText,
            ) {
                Ok(prompt) => prompt,
                Err(pending) => {
                    return privacy_pending(
                        &lk,
                        quiet,
                        new_chunks.len(),
                        pending.reason,
                        None,
                        opts.completed_only,
                    );
                }
            }
        };
        let subject = crate::domain::turn::gist_of(&prompt);
        let mut msg = if subject.is_empty() {
            format!("agit: turn #{turn_no}")
        } else {
            subject
        };
        if let Some(m) = &snap.milestone {
            msg.push_str(&format!("\n\nmilestone: {m}"));
        }
        if i + 1 == total
            && opts.code
            && let Some((a, _)) = &code_anchor
        {
            msg.push_str(&format!("\n\ncode: {a}"));
        }
        let protected_message =
            match privacy::protect_for_commit(Some(repo.root()), &msg, PrivacyMode::ProtectText) {
                Ok(message) => message,
                Err(pending) => {
                    return privacy_pending(
                        &lk,
                        quiet,
                        new_chunks.len(),
                        pending.reason,
                        None,
                        opts.completed_only,
                    );
                }
            };
        let snap_text = meta::to_text(&snap)?;
        let base = pending_parent
            .as_deref()
            .or(unborn_base_tree.as_deref())
            .expect("snapshot base tree");
        let tree = if let Some(native) = native.as_mut() {
            // The first snapshot replaces the base's storage; the event files a v1 base already
            // holds for events still listed are kept rather than wrapped and written again, so a
            // long conversation's settled history isn't rebuilt in memory on every commit.
            let kept = if i == 0
                && old_head.is_some()
                && settles_incrementally()
                && super::plumbing::storage_layout_at(repo, base)? == meta::LayoutVersion::V1
            {
                let paths = repo
                    .ls_tree_result(base)?
                    .into_iter()
                    .filter(|path| path.starts_with(&format!("{}/", meta::EVENTS_DIR)))
                    .collect();
                let mut kept = native.reuse(c.end_byte, &paths)?;
                if let Some(settled) = settled_prefix.as_ref() {
                    kept.extend(settled.paths().iter().cloned());
                }
                kept
            } else {
                std::collections::BTreeSet::new()
            };
            let mut files = native.files(&protected_full, c.end_byte)?;
            if i == 0 {
                if old_head.is_none() {
                    unborn_session_snapshot_files(repo, base, files, &snap_text)?
                } else {
                    super::plumbing::session_snapshot_tree_files(
                        repo, base, files, &snap_text, &kept,
                    )?
                }
            } else {
                files.insert(meta::FILE.into(), snap_text.as_bytes().to_vec());
                super::plumbing::tree_apply_owned(
                    repo,
                    base,
                    files
                        .into_iter()
                        .map(|(path, bytes)| (path, Some(bytes)))
                        .collect(),
                )?
            }
        } else {
            let (base_log, base_view) = materialized_base
                .as_ref()
                .expect("materialized history retains its committed LOG and VIEW");
            let projected_end = materialized_projection
                .as_ref()
                .expect("materialized projection")
                .end(c.end_byte)?;
            let (log, view) = extend_materialized_snapshot(
                base_log,
                base_view,
                &protected_increment.content[..projected_end],
                source,
                &claim,
            )?;
            super::plumbing::session_snapshot_tree(repo, base, &log, &view, &snap_text)?
        };
        // An envelope authenticates its published snapshot, never a locally continued child.
        let tree = super::plumbing::tree_apply_owned(
            repo,
            &tree,
            vec![("privacy/envelope.json".into(), None)],
        )?;
        let parents = pending_parent
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        // A historical import is authored when the turn happened and committed when it was
        // imported; live settlement records the turn as it ends, so both are now.
        let authored_at = c.ended_at.filter(|_| opts.historical);
        last_sha = super::plumbing::commit_tree_authored(
            repo,
            &tree,
            &parents,
            &protected_message,
            (&author, &email),
            authored_at,
        )?;
        pending_parent = Some(last_sha.clone());
        if milestone_here {
            milestone_sha = Some(last_sha.clone());
        }
        let protected_subject = protected_message
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned();
        landed.push((turn_no, protected_subject, last_sha.clone()));
    }

    // Publication must retain both the frozen parent and the active session claim while another
    // writer attempts to advance the branch or reroute the runtime.
    maybe_interleave_publication(repo, branch);

    // Keep the route recheck, branch publication, and watermark write under one per-link lock.
    // A reroute may use another branch lock, so the branch lock alone cannot protect this gap.
    match (old_head.as_deref(), pending_parent.as_deref()) {
        (Some(old), Some(new)) => {
            super::plumbing::update_branch_cas_and_refresh(repo, branch, new, old, false)?;
        }
        (None, Some(new)) => {
            // `None` is not an instruction to inspect mutable HEAD: update-ref's empty old value
            // is an atomic assertion that this branch is still absent. The checkout journal is
            // durable before that CAS, so a hard stop after publication can only converge forward
            // to this immutable root on the next startup.
            super::plumbing::update_absent_branch_cas_and_refresh(repo, branch, new)?;
        }
        (_, None) => unreachable!("new_chunks is non-empty, so settlement built a commit"),
    }
    lk.settled_at = Some(chrono::Utc::now().timestamp());
    if unsettled > 0 {
        crate::domain::privacy::pending::record(
            &lk.session_id,
            crate::domain::privacy::service::reason_name(protected_increment.reason),
            unsettled,
            refused_record.map(|bytes| bytes as u64),
        );
        if let Some(bytes) = refused_record.filter(|_| !quiet) {
            warn_refused_record(Some(&format!("{slug}@{branch}")), bytes as u64, unsettled);
        }
    } else {
        crate::domain::privacy::pending::clear(&lk.session_id);
    }
    if !quiet {
        // A commit that continues the turn before it carries the same ordinal; `agit log`
        // marks it the same way, and `#n` names the whole turn.
        let mut previous = head_meta.as_ref().and_then(|snapshot| snapshot.turn);
        for (turn_no, subject, sha) in &landed {
            let marker = if previous == Some(*turn_no) { '+' } else { '#' };
            previous = Some(*turn_no);
            ui::info(format_args!(
                "{marker}{turn_no} {} {subject}",
                &sha[..9.min(sha.len())]
            ));
        }
    }

    crate::telemetry::observe(crate::telemetry::Observation::SettledTurns(total as u64));
    // Settling advances the link's baseline.
    lk.agent = Some(slug.split('/').nth(1).unwrap_or(slug).to_string());
    lk.branch = Some(branch.to_string());
    let new_baseline = region_start + new_chunks.last().map(|c| c.end_byte).unwrap_or(0);
    if materialized_mode {
        lk.privacy_recovery = None;
        lk.privacy_recovery_format = None;
        // The baseline being replaced still proves the tip it was recorded for.
        if let (Some(tip), Some(bytes), Some(sha256)) = (
            lk.materialized_from.clone(),
            lk.baseline_bytes,
            lk.baseline_hash.clone(),
        ) {
            lk.retain_settled_prefix(link::NativeCheckpoint { tip, bytes, sha256 });
        }
        use sha2::Digest as _;
        lk.baseline_bytes = Some(new_baseline as u64);
        lk.baseline_hash = Some(hex::encode(sha2::Sha256::digest(&bytes[..new_baseline])));
        lk.materialized_from = Some(last_sha.clone());
    } else if std::str::from_utf8(bytes).is_ok() {
        // The checkpoint being replaced was verified or proven again for this settlement's frozen
        // tip above, so it still proves that tip after the branch moves on.
        if let Some(previous) = lk
            .native_checkpoint
            .take()
            .filter(|previous| Some(previous.tip.as_str()) == old_head.as_deref())
        {
            lk.retain_settled_prefix(previous);
        }
        use sha2::Digest as _;
        lk.native_checkpoint = Some(link::NativeCheckpoint {
            tip: last_sha.clone(),
            bytes: (source_origin + new_baseline) as u64,
            sha256: match prepared {
                Some(prepared) => prepared
                    .hash(new_baseline)
                    .context("published cut precedes its verified continuation")?,
                None => hex::encode(sha2::Sha256::digest(&bytes[..new_baseline])),
            },
        });
    }
    lk.native_continuation = continuation::seed(&lk, repo, bytes, new_baseline, prepared);
    // The same lock (`link::lock`) as import's claim/rollback critical section, plus a CAS:
    // write only while the disk still holds what it held when settlement started — a claim
    // rerouted mid-settlement must not be flattened by a whole-file write of the old watermark.
    // The turns themselves already landed on the branch under an expected-old CAS, so skipping
    // the watermark advance costs at most a rescan of the already-committed prefix next time.
    match (&milestone_sha, request_from) {
        (Some(_), _) => lk.pending_milestone = None,
        (None, Some(from)) if explicit_request => {
            lk.pending_milestone = Some(link::PendingMilestone {
                summary: observations.milestone.clone(),
                tag: opts.tag.clone(),
                from_bytes: from as u64,
            });
            if !quiet {
                ui::info(format_args!(
                    "the turn this milestone names hasn't been saved yet; it goes on it when it is saved"
                ));
            }
        }
        // A request that waited keeps waiting until its turn lands.
        _ => {}
    }
    let link_disk_now = std::fs::read(link::link_path(store, &lk.source, &lk.session_id)).ok();
    // No link on disk = no claim to flatten, so a first settlement persists as usual.
    if link_disk_now.is_none() || link_disk_now == link_disk_at_entry {
        link::write_settled(store, &lk)?;
    } else if !quiet {
        ui::warning(
            "the session link was re-routed while this settlement ran — leaving the new claim in place",
        );
    }

    // --tag goes on the milestone's turn. It is a user tag; the PRD has no per-commit machine
    // tag. A waiting tag whose turn has not landed keeps waiting with its milestone.
    if let (Some(t), Some(sha)) = (&opts.tag, &milestone_sha) {
        repo.git(&["tag", t, sha])?;
        if !quiet {
            ui::success(&format!("tagged {t}"));
        }
    }

    if !quiet {
        ui::info(format_args!(
            "\n{} settled {} turns → {}",
            ui::ok(ui::theme::symbols().check),
            total,
            ui::bold(&format!("{slug} @ {branch}"))
        ));
        if let Some(why) = &in_flight {
            explain_in_flight(why);
        }
        if protected_increment.replacements > 0 {
            ui::info(format_args!(
                "  protected {} secret occurrence(s) with reversible local mappings",
                protected_increment.replacements
            ));
        }
        if protected_increment.omitted > 0 {
            ui::warning(&omitted_records_warning(protected_increment.omitted));
        }
        // A refused record was named above, and settling again meets it again.
        if unsettled > 0 && refused_record.is_none() {
            let reason = privacy::reason_name(protected_increment.reason);
            let steps = crate::domain::privacy::pending::steps(reason);
            ui::warning(&format!(
                "privacy check pending ({reason}): {unsettled} later turn{} stay unsettled{}",
                if unsettled == 1 { "" } else { "s" },
                if steps.is_none() {
                    "; the next settlement tries again"
                } else {
                    ""
                }
            ));
            for step in steps.into_iter().flatten() {
                ui::hint(&step);
            }
        }
        if fresh {
            ui::info(format_args!(
                "{}",
                ui::dim(&format!(
                    "  created the local repo for {slug}; the first `agit push` will create the remote"
                ))
            ));
        }
        ui::info(format_args!(
            "{}",
            ui::dim("  next: agit push to publish · agit log to read history")
        ));
    }
    record_supervisor_result(&last_sha)?;
    Ok(ExitCode::Ok)
}

/// The branch's last saved turn, which a milestone asked for while nothing new is left to settle
/// names.
struct NamedTurn<'a> {
    tip: &'a str,
    turn: u32,
    metadata: &'a Meta,
    owner: &'a str,
}

/// Names the last saved turn: a milestone lands as one commit on the session line whose meta is
/// the turn's own with the protected summary added, and a tag goes on that commit, or on the
/// turn's commit when no summary was given.
#[allow(clippy::too_many_arguments)]
fn name_saved_turn(
    store: &Store,
    repo: &Repo,
    branch: &str,
    mut lk: Link,
    link_disk_at_entry: &Option<Vec<u8>>,
    opts: &SettleOpts,
    named: NamedTurn<'_>,
    quiet: bool,
) -> CmdResult {
    use crate::domain::privacy::{projector::Mode as PrivacyMode, service as privacy};
    let NamedTurn {
        tip,
        turn,
        metadata,
        owner,
    } = named;
    let mut target = tip.to_owned();
    if let Some(summary) = &opts.milestone {
        let mut metadata = metadata.clone();
        metadata.committer_account = credentials::current_account()?;
        metadata.kind = Kind::File;
        metadata.milestone = Some(summary.clone());
        if privacy::protect_metadata(repo.root(), &mut metadata).is_err() {
            return milestone_unprotected(quiet);
        }
        let protected = metadata.milestone.clone().unwrap_or_default();
        let message = format!("agit: milestone for turn #{turn}\n\nmilestone: {protected}");
        let Ok(message) =
            privacy::protect_for_commit(Some(repo.root()), &message, PrivacyMode::ProtectText)
        else {
            return milestone_unprotected(quiet);
        };
        let tree = super::plumbing::tree_apply_owned(
            repo,
            tip,
            vec![
                (
                    meta::FILE.into(),
                    Some(meta::to_text(&metadata)?.into_bytes()),
                ),
                ("privacy/envelope.json".into(), None),
            ],
        )?;
        record_supervisor_prepared()?;
        let (name, email) = commit_author(repo, owner)?;
        let commit =
            super::plumbing::commit_tree_as(repo, &tree, &[tip], &message, (&name, &email))?;
        maybe_interleave_publication(repo, branch);
        super::plumbing::update_branch_cas_and_refresh(repo, branch, &commit, tip, false)?;
        if lk.materialized_from.is_some() {
            lk.materialized_from = Some(commit.clone());
        }
        record_supervisor_result(&commit)?;
        if !quiet {
            ui::success(&format!("turn #{turn} is named: {protected}"));
        }
        target = commit;
    }
    if let Some(tag) = &opts.tag {
        repo.git(&["tag", tag, &target])?;
        if !quiet {
            ui::success(&format!("tagged {tag}"));
        }
    }
    let moved = lk.materialized_from.as_deref() == Some(target.as_str()) && target != tip;
    if (lk.pending_milestone.take().is_some() || moved)
        && !write_link_unless_moved(store, &lk, link_disk_at_entry)?
        && !quiet
    {
        ui::warning(
            "the session link was re-routed while this command ran — leaving the new claim in place",
        );
    }
    Ok(ExitCode::Ok)
}

/// Keeps a milestone or tag asked for while its turn is still running on the link, with the
/// summary protected, for the settlement that lands that turn.
fn wait_for_turn(
    store: &Store,
    repo: &Repo,
    mut lk: Link,
    link_disk_at_entry: &Option<Vec<u8>>,
    opts: &SettleOpts,
    transcript_bytes: usize,
    quiet: bool,
) -> CmdResult {
    use crate::domain::privacy::{projector::Mode as PrivacyMode, service as privacy};
    let summary = match &opts.milestone {
        Some(summary) => {
            match privacy::protect_for_commit(Some(repo.root()), summary, PrivacyMode::ProtectText)
            {
                Ok(protected) => Some(protected),
                Err(_) => return milestone_unprotected(quiet),
            }
        }
        None => None,
    };
    lk.pending_milestone = Some(link::PendingMilestone {
        summary: summary.clone(),
        tag: opts.tag.clone(),
        from_bytes: transcript_bytes as u64,
    });
    if !write_link_unless_moved(store, &lk, link_disk_at_entry)? {
        ui::error(
            "the session link changed while this command ran; the milestone was not recorded",
        );
        ui::hint("run the same command again");
        return Ok(ExitCode::Precondition);
    }
    if !quiet {
        let what = match (&summary, &opts.tag) {
            (Some(summary), Some(tag)) => format!("the milestone \"{summary}\" and the tag {tag}"),
            (Some(summary), None) => format!("the milestone \"{summary}\""),
            (None, Some(tag)) => format!("the tag {tag}"),
            (None, None) => unreachable!("only a named milestone or tag waits"),
        };
        ui::info(format_args!(
            "this turn hasn't been saved yet; {what} goes on it when it is saved"
        ));
        ui::hint(
            "the turn is saved when it ends, or by the next `agit commit`; nothing else to do",
        );
    }
    Ok(ExitCode::Ok)
}

fn milestone_unprotected(quiet: bool) -> CmdResult {
    if !quiet {
        ui::error("the privacy check could not run, so the milestone was not recorded");
        ui::hint("run the same command again; `agit doctor` if it keeps failing");
    }
    Ok(ExitCode::Precondition)
}

/// Writes the link while the disk still holds what it held when the command started, so a claim
/// rerouted in the meantime is never flattened. Returns whether it wrote.
fn write_link_unless_moved(
    store: &Store,
    lk: &Link,
    link_disk_at_entry: &Option<Vec<u8>>,
) -> crate::Result<bool> {
    let current = std::fs::read(link::link_path(store, &lk.source, &lk.session_id)).ok();
    if current.is_none() || current == *link_disk_at_entry {
        link::write(store, lk)?;
        return Ok(true);
    }
    Ok(false)
}

/// A `-m` file commit: it touches shared files only (the three session files are excluded), and
/// the message is required.
#[allow(clippy::too_many_arguments)]
fn file_commit(
    repo: &Repo,
    slug: &str,
    branch: &str,
    expected_tip: Option<&str>,
    head_meta: &Option<Meta>,
    msg: &str,
    paths: &[String],
    quiet: bool,
) -> CmdResult {
    file_commit_with_staging(
        repo,
        slug,
        branch,
        expected_tip,
        head_meta,
        msg,
        paths,
        quiet,
        true,
    )
}

/// Commit the session worktree index without reading or settling its runtime transcript.
pub(super) fn commit_staged_files(repo: &Repo, slug: &str, branch: &str, msg: &str) -> CmdResult {
    anyhow::ensure!(
        !msg.trim().is_empty(),
        "a file commit requires a non-empty message"
    );
    let tip = repo.git(&[
        "rev-parse",
        "--verify",
        &format!("refs/heads/{branch}^{{commit}}"),
    ])?;
    let head = meta::read_at_ref_result(repo, tip.trim())?;
    anyhow::ensure!(
        head.is_some(),
        "the selected branch has no AgentGit metadata"
    );
    file_commit_with_staging(
        repo,
        slug,
        branch,
        Some(tip.trim()),
        &head,
        msg,
        &[],
        false,
        false,
    )
}

/// Envelopes are publication output; shared-file edits cannot restore or introduce them.
fn is_managed_file_commit_path(layout: meta::LayoutVersion, path: &str) -> bool {
    meta::is_storage_path_for(layout, path) || path == "privacy/envelope.json"
}

#[allow(clippy::too_many_arguments)]
fn file_commit_with_staging(
    repo: &Repo,
    slug: &str,
    branch: &str,
    expected_tip: Option<&str>,
    head_meta: &Option<Meta>,
    msg: &str,
    paths: &[String],
    quiet: bool,
    stage_worktree: bool,
) -> CmdResult {
    if let Some(tip) = expected_tip {
        super::privacy::require_native_edit(repo, tip)?;
    }
    // Validate literal pathspecs before any normalization or staging. Ancestor pathspecs are
    // allowed and are sanitized after `git add`, just as ordinary `git commit` would stage them.
    let layout = head_meta
        .as_ref()
        .map(|snapshot| snapshot.layout)
        .unwrap_or(meta::LayoutVersion::V0);
    for path in paths {
        if is_managed_file_commit_path(layout, path) {
            ui::error(&format!(
                "`{path}` is managed by the AgentGit storage format and cannot be included in a file commit."
            ));
            return Ok(ExitCode::Precondition);
        }
    }

    // This must precede every `git add`: a symlinked session/meta.json is corruption, not a reason
    // to stage shared files and fail only after the index has already changed.
    meta::ensure_write_safe(repo.root())?;
    let mut original = FileCommitState::capture(repo)?;
    let result = file_commit_inner(
        repo,
        slug,
        branch,
        expected_tip,
        head_meta,
        msg,
        paths,
        quiet,
        layout,
        stage_worktree,
        &mut original,
    );
    match result {
        Ok(FileCommitOutcome::Published) => Ok(ExitCode::Ok),
        Ok(FileCommitOutcome::Noop) => {
            original.restore()?;
            Ok(ExitCode::Ok)
        }
        Err(error) => match original.restore() {
            Ok(()) => Err(error),
            Err(rollback) => anyhow::bail!(
                "file commit failed ({error:#}) and restoring its original index/managed files also failed ({rollback:#})"
            ),
        },
    }
}

fn file_commit_git_path(repo: &Repo, name: &str) -> crate::Result<std::path::PathBuf> {
    let value = repo.git(&["rev-parse", "--git-path", name])?;
    anyhow::ensure!(!value.is_empty(), "git returned an empty path for {name}");
    let path = std::path::PathBuf::from(value);
    Ok(if path.is_absolute() {
        path
    } else {
        repo.root().join(path)
    })
}

/// Run one native Git hook against the real checkout/index.
///
/// Resolve through `rev-parse --git-path` so `core.hooksPath` works, then use Git's portable shell
/// alias dispatcher to execute the path. That dispatcher handles native binaries and shebang
/// scripts on Git for Windows too, while remaining available at the project's Git 2.28 floor
/// (`git hook run` only arrived in 2.36). A `-m` commit never opens an editor, so Git documents
/// `GIT_EDITOR=:` for its hooks; expose the same repository/index environment and cwd.
fn run_file_commit_hook(repo: &Repo, name: &str, args: &[&std::ffi::OsStr]) -> crate::Result<()> {
    let path = file_commit_git_path(repo, &format!("hooks/{name}"))?;
    let metadata = match std::fs::metadata(&path) {
        Ok(metadata) => metadata,
        // Git explicitly documents `core.hooksPath=/dev/null` as the way to disable hooks. The
        // resolved candidate is then `/dev/null/<hook>`, whose lookup fails with ENOTDIR rather
        // than ENOENT. Both mean that this hook is absent; permission and I/O failures still fail
        // closed because Git would not treat those as an intentional disablement.
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(());
        }
        Err(error) => {
            return Err(anyhow::anyhow!(
                "cannot inspect {name} hook {}: {error}",
                path.display()
            ));
        }
    };
    anyhow::ensure!(
        metadata.is_file(),
        "{name} hook {} is not a regular file",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Ok(());
        }
    }
    let index = file_commit_git_path(repo, "index")?;
    let git_dir = repo.git(&["rev-parse", "--absolute-git-dir"])?;
    let mut command = crate::infra::git_runtime::command();
    command
        .arg("--no-replace-objects")
        .arg("-c")
        .arg(r#"alias.agit-run-hook=!f() { hook="$1"; shift; "$hook" "$@"; }; f"#)
        .arg("-C")
        .arg(repo.root())
        .arg("agit-run-hook")
        .arg(&path)
        .args(args)
        .current_dir(repo.root())
        .env("GIT_DIR", git_dir)
        .env("GIT_WORK_TREE", repo.root())
        .env("GIT_INDEX_FILE", index)
        .env("GIT_PREFIX", "")
        .env("GIT_EDITOR", ":");
    let status = command
        .status()
        .map_err(|error| anyhow::anyhow!("cannot run {name} hook {}: {error}", path.display()))?;
    anyhow::ensure!(
        status.success(),
        "{name} hook declined the file commit ({status})"
    );
    Ok(())
}

fn file_commit_message_path(repo: &Repo) -> crate::Result<std::path::PathBuf> {
    file_commit_git_path(repo, "COMMIT_EDITMSG")
}

#[derive(Clone, Copy)]
enum FileCommitCleanup {
    Strip { comment_char: Option<char> },
    Whitespace,
    Verbatim,
}

/// Resolve Git's configured cleanup mode before any hook runs.
///
/// A file commit is authored with `-m` semantics and never opens an editor. Git therefore maps an
/// unset or explicit `default` mode to `whitespace`; `scissors` also only cuts when the message is
/// edited, so it has whitespace behavior here. Read through `git config` rather than parsing files
/// so includes, scope precedence and command-environment overrides stay native.
fn file_commit_cleanup(repo: &Repo, initial_message: &str) -> crate::Result<FileCommitCleanup> {
    let output = crate::infra::git_runtime::command()
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(repo.root())
        .args(["config", "--null", "--get", "commit.cleanup"])
        .output()?;
    if output.status.code() == Some(1) {
        return Ok(FileCommitCleanup::Whitespace);
    }
    if !output.status.success() {
        anyhow::bail!(
            "git config --get commit.cleanup failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    anyhow::ensure!(
        output.stdout.last() == Some(&0)
            && output.stdout[..output.stdout.len() - 1]
                .iter()
                .all(|byte| *byte != 0),
        "git config returned a malformed commit.cleanup value"
    );
    let value = std::str::from_utf8(&output.stdout[..output.stdout.len() - 1])
        .map_err(|_| anyhow::anyhow!("commit.cleanup is not valid UTF-8"))?;
    match value {
        "strip" => Ok(FileCommitCleanup::Strip {
            comment_char: file_commit_uses_auto_comment_char(repo)?
                .then(|| auto_file_commit_comment_char(initial_message))
                .transpose()?,
        }),
        "verbatim" => Ok(FileCommitCleanup::Verbatim),
        "default" | "whitespace" | "scissors" => Ok(FileCommitCleanup::Whitespace),
        _ => anyhow::bail!("invalid commit.cleanup mode {value:?}"),
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct FileCommitGitVersion {
    major: u32,
    minor: u32,
}

impl FileCommitGitVersion {
    const COMMENT_STRING_ALIAS: Self = Self {
        major: 2,
        minor: 45,
    };
}

fn parse_file_commit_git_version(output: &[u8]) -> crate::Result<FileCommitGitVersion> {
    let output = std::str::from_utf8(output)
        .map_err(|_| anyhow::anyhow!("git --version output is not valid UTF-8"))?;
    let version = output
        .trim()
        .strip_prefix("git version ")
        .and_then(|rest| rest.split_ascii_whitespace().next())
        .ok_or_else(|| anyhow::anyhow!("malformed git --version output {output:?}"))?;
    let mut components = version.split('.');
    let major = components
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("malformed git version {version:?}"))?;
    let minor = components
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("malformed git version {version:?}"))?;
    Ok(FileCommitGitVersion { major, minor })
}

fn file_commit_git_version() -> crate::Result<FileCommitGitVersion> {
    let output = crate::infra::git_runtime::command()
        .arg("--version")
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "git --version failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    parse_file_commit_git_version(&output.stdout)
}

fn auto_comment_char_from_config(
    version: FileCommitGitVersion,
    config: &[u8],
) -> crate::Result<bool> {
    if config.is_empty() {
        return Ok(false);
    }
    anyhow::ensure!(
        config.last() == Some(&0),
        "git config returned malformed comment configuration"
    );
    let mut effective = None;
    for record in config[..config.len() - 1].split(|byte| *byte == 0) {
        let Some(separator) = record.iter().position(|byte| *byte == b'\n') else {
            anyhow::bail!("git config returned malformed comment configuration");
        };
        let (name, value) = record.split_at(separator);
        let value = &value[1..];
        match name {
            b"core.commentchar" => effective = Some(value),
            b"core.commentstring" if version >= FileCommitGitVersion::COMMENT_STRING_ALIAS => {
                effective = Some(value);
            }
            b"core.commentstring" => {}
            _ => anyhow::bail!("git config returned unexpected comment key"),
        }
    }
    Ok(effective.is_some_and(|value| value.eq_ignore_ascii_case(b"auto")))
}

fn file_commit_uses_auto_comment_char(repo: &Repo) -> crate::Result<bool> {
    let version = file_commit_git_version()?;
    let output = crate::infra::git_runtime::command()
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(repo.root())
        .args([
            "config",
            "--null",
            "--get-regexp",
            r"^core\.(commentchar|commentstring)$",
        ])
        .output()?;
    if output.status.code() == Some(1) {
        return Ok(false);
    }
    if !output.status.success() {
        anyhow::bail!(
            "git config --get-regexp for comment configuration failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    auto_comment_char_from_config(version, &output.stdout)
}

/// Match Git's `core.commentChar=auto` candidate order and timing: select from the initial authored
/// message before prepare/commit hooks edit `COMMIT_EDITMSG`.
fn auto_file_commit_comment_char(message: &str) -> crate::Result<char> {
    const CANDIDATES: &[u8] = b"#;@!$%^&|:";
    let mut available = [true; CANDIDATES.len()];
    let bytes = message.as_bytes();
    for (index, byte) in bytes.iter().copied().enumerate() {
        if index != 0 && !matches!(bytes[index - 1], b'\n' | b'\r') {
            continue;
        }
        if let Some(candidate) = CANDIDATES.iter().position(|candidate| *candidate == byte) {
            available[candidate] = false;
        }
    }
    CANDIDATES
        .iter()
        .zip(available)
        .find_map(|(candidate, available)| available.then_some(char::from(*candidate)))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "unable to select a comment character that is not used in the commit message"
            )
        })
}

fn cleanup_file_commit_message(
    repo: &Repo,
    edited: String,
    cleanup: FileCommitCleanup,
) -> crate::Result<String> {
    let cleaned = match cleanup {
        FileCommitCleanup::Strip { comment_char } => {
            if let Some(comment_char) = comment_char {
                let config = format!("core.commentChar={comment_char}");
                super::plumbing::raw_git(
                    repo,
                    &["-c", &config, "stripspace", "--strip-comments"],
                    Some(&edited),
                )?
            } else {
                super::plumbing::raw_git(repo, &["stripspace", "--strip-comments"], Some(&edited))?
            }
        }
        FileCommitCleanup::Whitespace => {
            super::plumbing::raw_git(repo, &["stripspace"], Some(&edited))?
        }
        FileCommitCleanup::Verbatim => edited,
    };
    // Native Git accepts a whitespace-only message in verbatim mode, but still rejects a truly
    // zero-byte message. Other modes have already reduced whitespace-only input to zero bytes.
    anyhow::ensure!(
        !cleaned.is_empty(),
        "file commit message became empty after hooks and cleanup"
    );
    Ok(cleaned)
}

/// Mirror the default authored-message path of `git commit -m`: pre-commit sees the prepared real
/// index, prepare-commit-msg and commit-msg share COMMIT_EDITMSG, and the final hook-edited bytes
/// get the configured non-editor cleanup before `commit-tree` consumes them.
fn prepare_file_commit_message(repo: &Repo, message: &str) -> crate::Result<String> {
    let initial = format!("{message}\n");
    let cleanup = file_commit_cleanup(repo, &initial)?;
    run_file_commit_hook(repo, "pre-commit", &[])?;
    let path = file_commit_message_path(repo)?;
    std::fs::write(&path, initial.as_bytes())
        .map_err(|error| anyhow::anyhow!("cannot write {}: {error}", path.display()))?;
    run_file_commit_hook(
        repo,
        "prepare-commit-msg",
        &[path.as_os_str(), std::ffi::OsStr::new("message")],
    )?;
    run_file_commit_hook(repo, "commit-msg", &[path.as_os_str()])?;
    let edited = std::fs::read_to_string(&path)
        .map_err(|error| anyhow::anyhow!("cannot read {}: {error}", path.display()))?;
    cleanup_file_commit_message(repo, edited, cleanup)
}

/// Create a file-commit object without moving a ref while preserving the cleaned message bytes.
///
/// `commit-tree -m` discards trailing blank lines even after `commit.cleanup=verbatim`; `-F -`
/// retains the exact COMMIT_EDITMSG payload, matching native `git commit` for every cleanup mode.
fn commit_file_commit_tree(
    repo: &Repo,
    tree: &str,
    parents: &[&str],
    message: &str,
) -> crate::Result<String> {
    repo.ensure_committer()?;
    crate::domain::repo::integrity::refuse_damaged_parents(repo, parents)?;
    let mut args = vec!["commit-tree", tree];
    for parent in parents {
        args.push("-p");
        args.push(parent);
    }
    args.extend(["-F", "-"]);
    let commit = super::plumbing::raw_git(repo, &args, Some(message))?;
    let commit = commit.trim();
    anyhow::ensure!(
        !commit.is_empty() && commit.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "git commit-tree returned an invalid object id"
    );
    Ok(commit.to_owned())
}

struct FileCommitTreeEntry {
    mode: String,
    kind: String,
    oid: String,
}

fn file_commit_tree_entry(
    repo: &Repo,
    tree: &str,
    path: &str,
) -> crate::Result<Option<FileCommitTreeEntry>> {
    let output = repo.git_bytes_result(&["ls-tree", "-z", "--full-name", tree, "--", path])?;
    if output.is_empty() {
        return Ok(None);
    }
    anyhow::ensure!(
        output.last() == Some(&0) && output[..output.len() - 1].iter().all(|byte| *byte != 0),
        "git returned multiple or unterminated tree entries for {path}"
    );
    let record = &output[..output.len() - 1];
    let tab = record
        .iter()
        .position(|byte| *byte == b'\t')
        .ok_or_else(|| anyhow::anyhow!("git returned a malformed tree entry for {path}"))?;
    anyhow::ensure!(
        &record[tab + 1..] == path.as_bytes(),
        "git returned the wrong tree path for {path}"
    );
    let header = std::str::from_utf8(&record[..tab])
        .map_err(|_| anyhow::anyhow!("git returned a non-UTF-8 tree entry for {path}"))?;
    let mut fields = header.split_ascii_whitespace();
    let mode = fields
        .next()
        .ok_or_else(|| anyhow::anyhow!("git tree entry for {path} omitted its mode"))?;
    let kind = fields
        .next()
        .ok_or_else(|| anyhow::anyhow!("git tree entry for {path} omitted its type"))?;
    let oid = fields
        .next()
        .ok_or_else(|| anyhow::anyhow!("git tree entry for {path} omitted its object id"))?;
    anyhow::ensure!(
        fields.next().is_none(),
        "git tree entry for {path} has extra fields"
    );
    Ok(Some(FileCommitTreeEntry {
        mode: mode.into(),
        kind: kind.into(),
        oid: oid.into(),
    }))
}

fn file_commit_tree_paths(repo: &Repo, base: &str, tree: &str) -> crate::Result<Vec<String>> {
    let output = repo.git_bytes_result(&[
        "diff-tree",
        "-r",
        "--no-renames",
        "--name-only",
        "-z",
        base,
        tree,
        "--",
    ])?;
    output
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| {
            std::str::from_utf8(path)
                .map(str::to_owned)
                .map_err(|_| anyhow::anyhow!("file-commit tree path is not valid UTF-8"))
        })
        .collect()
}

fn normalize_staged_file_commit_attributes(repo: &Repo, base: &str) -> crate::Result<()> {
    if !staged_paths(repo, base)?
        .iter()
        .any(|path| path == meta::ATTRS_FILE)
    {
        return Ok(());
    }
    let output = repo.git_bytes_result(&["ls-files", "--stage", "-z", "--", meta::ATTRS_FILE])?;
    let text = if output.is_empty() {
        None
    } else {
        anyhow::ensure!(
            output.last() == Some(&0) && output[..output.len() - 1].iter().all(|byte| *byte != 0),
            "staged .gitattributes has multiple or unterminated index entries"
        );
        let record = &output[..output.len() - 1];
        let tab = record
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(|| anyhow::anyhow!("staged .gitattributes index entry is malformed"))?;
        anyhow::ensure!(
            &record[tab + 1..] == meta::ATTRS_FILE.as_bytes(),
            "git returned the wrong staged attributes path"
        );
        let header = std::str::from_utf8(&record[..tab])
            .map_err(|_| anyhow::anyhow!("staged .gitattributes index entry is not UTF-8"))?;
        let mut fields = header.split_ascii_whitespace();
        let mode = fields
            .next()
            .ok_or_else(|| anyhow::anyhow!("staged .gitattributes omitted its mode"))?;
        let oid = fields
            .next()
            .ok_or_else(|| anyhow::anyhow!("staged .gitattributes omitted its object id"))?;
        let stage = fields
            .next()
            .ok_or_else(|| anyhow::anyhow!("staged .gitattributes omitted its stage"))?;
        anyhow::ensure!(
            fields.next().is_none(),
            "staged .gitattributes index entry has extra fields"
        );
        anyhow::ensure!(
            mode == "100644" && stage == "0",
            "refusing staged .gitattributes mode {mode} stage {stage}"
        );
        let bytes = repo.git_bytes_result(&["cat-file", "blob", oid])?;
        Some(
            String::from_utf8(bytes)
                .map_err(|_| anyhow::anyhow!("staged .gitattributes is not UTF-8"))?,
        )
    };
    let normalized = storage::attributes_text_strict(text.as_deref())?;
    let oid = super::plumbing::raw_git(
        repo,
        &["hash-object", "-w", "--no-filters", "--stdin"],
        Some(&normalized),
    )?;
    repo.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("100644,{},{}", oid.trim(), meta::ATTRS_FILE),
    ])?;
    Ok(())
}

fn validate_file_commit_tree(
    repo: &Repo,
    base: &str,
    tree: &str,
    layout: meta::LayoutVersion,
    expected_meta: Option<&[u8]>,
) -> crate::Result<()> {
    let changed = file_commit_tree_paths(repo, base, tree)?;
    let leaked: Vec<&str> = changed
        .iter()
        .map(String::as_str)
        .filter(|path| {
            is_managed_file_commit_path(layout, path)
                && !(expected_meta.is_some() && *path == meta::FILE)
        })
        .collect();
    anyhow::ensure!(
        leaked.is_empty(),
        "file commit hook staged managed storage paths: {}",
        leaked.join(", ")
    );
    anyhow::ensure!(
        changed.iter().any(|path| path != meta::FILE),
        "file commit hooks left no shared-file changes staged"
    );

    let actual_meta = file_commit_tree_entry(repo, tree, meta::FILE)?;
    match (expected_meta, actual_meta) {
        (Some(expected), Some(entry)) => {
            anyhow::ensure!(
                entry.mode == "100644" && entry.kind == "blob",
                "file commit hook changed staged {} to mode {} type {}",
                meta::FILE,
                entry.mode,
                entry.kind
            );
            let actual = repo.git_bytes_result(&["cat-file", "blob", &entry.oid])?;
            anyhow::ensure!(
                actual == expected,
                "file commit hook changed the staged AgentGit metadata"
            );
        }
        (Some(_), None) => anyhow::bail!("file commit hook removed the staged AgentGit metadata"),
        (None, Some(_)) => {
            anyhow::bail!("file commit hook introduced AgentGit metadata on an unborn branch")
        }
        (None, None) => {}
    }

    if layout == meta::LayoutVersion::V1 {
        let entry = file_commit_tree_entry(repo, tree, meta::ATTRS_FILE)?
            .ok_or_else(|| anyhow::anyhow!("file commit tree has no v1 .gitattributes"))?;
        anyhow::ensure!(
            entry.mode == "100644" && entry.kind == "blob",
            "file commit hook changed staged {} to mode {} type {}",
            meta::ATTRS_FILE,
            entry.mode,
            entry.kind
        );
        let bytes = repo.git_bytes_result(&["cat-file", "blob", &entry.oid])?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| anyhow::anyhow!("staged .gitattributes is not UTF-8"))?;
        let normalized = storage::attributes_text_strict(Some(text))?;
        anyhow::ensure!(
            normalized.as_bytes() == bytes,
            "file commit hook staged non-canonical v1 .gitattributes"
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn file_commit_inner(
    repo: &Repo,
    slug: &str,
    branch: &str,
    expected_tip: Option<&str>,
    head_meta: &Option<Meta>,
    msg: &str,
    paths: &[String],
    quiet: bool,
    layout: meta::LayoutVersion,
    stage_worktree: bool,
    original: &mut FileCommitState,
) -> crate::Result<FileCommitOutcome> {
    // V1 owns only the marked AgentGit blocks, not the whole shared attributes file. Normalize
    // those blocks before any git add so user rules can be committed while malformed/symlinked
    // storage policy still fails without changing the index.
    if layout == meta::LayoutVersion::V1 {
        storage::ensure_attributes(repo.root())?;
    }
    if stage_worktree && paths.is_empty() {
        repo.git(&["add", "-A", "--", "."])?;
    } else if stage_worktree {
        for p in paths {
            repo.git(&["add", "--", p])?;
        }
    }
    // Pathspecs such as `.` or `session` can include managed descendants even though the literal
    // argument itself is not a storage path. Always sanitize the index after every add, and fail if
    // Git cannot prove those paths were removed from the file-commit payload.
    let managed: &[&str] = match layout {
        meta::LayoutVersion::V0 => &[meta::FILE, meta::LEGACY_LOG_FILE, meta::LEGACY_VIEW_FILE],
        meta::LayoutVersion::V1 => &[
            meta::LOG_FILE,
            meta::VIEW_FILE,
            meta::EVENTS_DIR,
            meta::FILE,
            meta::LEGACY_LOG_FILE,
            meta::LEGACY_VIEW_FILE,
        ],
    };
    // Every committed-state comparison is against the immutable tip frozen by settle_bytes. An
    // unborn branch uses Git's own empty-tree object rather than consulting mutable HEAD.
    let empty_tree;
    let base = match expected_tip {
        Some(tip) => tip,
        None => {
            empty_tree = repo
                .git(&["hash-object", "-w", "-t", "tree", "--stdin"])?
                .trim()
                .to_owned();
            empty_tree.as_str()
        }
    };
    let mut reset = vec!["reset", "-q", base, "--"];
    reset.extend_from_slice(managed);
    reset.push("privacy/envelope.json");
    repo.git(&reset)?;
    if layout == meta::LayoutVersion::V1 {
        normalize_staged_file_commit_attributes(repo, base)?;
    }
    let staged = staged_paths(repo, base)?;
    let leaked: Vec<&str> = staged
        .iter()
        .map(String::as_str)
        .filter(|path| is_managed_file_commit_path(layout, path))
        .collect();
    anyhow::ensure!(
        leaked.is_empty(),
        "file commit still contains managed storage paths after index sanitization: {}",
        leaked.join(", ")
    );
    if staged.is_empty() {
        if !quiet {
            ui::info(format_args!(
                "nothing staged (changes are all on the exclusion list). `agit commit` settles turns."
            ));
        }
        return Ok(FileCommitOutcome::Noop);
    }
    // A file commit's meta keeps HEAD's form and identity fields, sets kind=File, and leaves
    // turn alone. **The form does not move** — a file commit landing on a session line does not
    // turn it into a file line (both forms are fixed at birth and never convert).
    let expected_meta = if let Some(tip) = head_meta {
        let mut m = tip.clone();
        m.committer_account = credentials::current_account()?;
        m.kind = Kind::File;
        m.milestone = None;
        let expected = meta::to_text(&m)?.into_bytes();
        meta::write(repo.root(), &m)?;
        repo.git(&["add", "--", meta::FILE])?;
        Some(expected)
    } else {
        None
    };
    let staged = staged_paths(repo, base)?;
    let leaked: Vec<&str> = staged
        .iter()
        .map(String::as_str)
        .filter(|path| is_managed_file_commit_path(layout, path) && *path != meta::FILE)
        .collect();
    anyhow::ensure!(
        leaked.is_empty(),
        "file commit contains managed storage paths: {}",
        leaked.join(", ")
    );

    let message = prepare_file_commit_message(repo, msg)?;
    // Hooks may update ordinary staged files just like native `git commit`. Re-normalize the two
    // managed worktree files after they return, but do not implicitly stage those repairs: the
    // hook's real-index choices remain authoritative and are validated in the frozen tree below.
    meta::ensure_write_safe(repo.root())?;
    if let Some(expected) = expected_meta.as_deref() {
        std::fs::write(repo.root().join(meta::FILE), expected)?;
    }
    if layout == meta::LayoutVersion::V1 {
        storage::ensure_attributes(repo.root())?;
        normalize_staged_file_commit_attributes(repo, base)?;
    }

    // Keep Git's normal staging semantics: the real index (including pre-existing partial staging)
    // is the source of the tree. Freeze it once, then validate that exact immutable object. This
    // closes the validation/write-tree gap in which a concurrent `git add` could otherwise smuggle
    // a managed path or mode into the commit after the checks had passed.
    let tree = repo.git(&["write-tree"])?;
    validate_file_commit_tree(repo, base, tree.trim(), layout, expected_meta.as_deref())?;
    let tree = protect_file_commit_index(repo, base, tree.trim(), layout, original)?;
    validate_file_commit_tree(repo, base, tree.trim(), layout, expected_meta.as_deref())?;
    let message = crate::domain::privacy::service::protect_for_commit(
        Some(repo.root()),
        &message,
        crate::domain::privacy::projector::Mode::ProtectText,
    )?;

    // Build an unreachable commit with the frozen tip as its only parent, then publish it with
    // expected-old CAS. `git commit` cannot express that final CAS and may otherwise silently
    // parent the old metadata onto a tip advanced by a hook/concurrent process.
    let parents = expected_tip.into_iter().collect::<Vec<_>>();
    let commit = commit_file_commit_tree(repo, tree.trim(), &parents, &message)?;
    maybe_interleave_settlement(repo, branch);
    let refname = format!("refs/heads/{branch}");
    super::plumbing::update_ref_cas(repo, &refname, &commit, expected_tip)?;
    // Native Git documents post-commit as notification-only: it runs after the commit is final and
    // cannot affect the outcome. In particular, never convert its failure into a transactional
    // error after the CAS, because the outer rollback owns only the index and the two managed
    // worktree files, not a ref that may already have advanced again.
    let _ = run_file_commit_hook(repo, "post-commit", &[]);
    if !quiet {
        let subject = message.lines().next().unwrap_or(msg);
        ui::success(&format!(
            "file commit landed on {slug} @ {branch}: {subject}"
        ));
    }
    Ok(FileCommitOutcome::Published)
}

enum FileCommitOutcome {
    Noop,
    Published,
}

/// Freeze and protect the selected staged bytes; an unstaged edit is a separate local layer.
fn protect_file_commit_index(
    repo: &Repo,
    base: &str,
    tree: &str,
    layout: meta::LayoutVersion,
    original: &mut FileCommitState,
) -> crate::Result<String> {
    let mut edits = Vec::new();
    let mut worktree_updates = Vec::new();
    for path in file_commit_tree_paths(repo, base, tree)? {
        if is_managed_file_commit_path(layout, &path) {
            continue;
        }
        let Some(entry) = file_commit_tree_entry(repo, tree, &path)? else {
            continue;
        };
        if entry.kind != "blob" || !matches!(entry.mode.as_str(), "100644" | "100755") {
            continue;
        }
        let bytes = read_protected_file_blob(repo, &entry.oid, &path)?;
        let Some(protected) = protect_shared_file_text(repo, &path, &bytes)? else {
            continue;
        };
        worktree_updates.push((path.clone(), bytes, protected.as_bytes().to_vec()));
        edits.push((path, Some(protected.into_bytes())));
    }
    if edits.is_empty() {
        return Ok(tree.to_owned());
    }
    let Ok(protected_tree) = super::plumbing::tree_apply_owned(repo, tree, edits) else {
        return Ok(tree.to_owned());
    };
    if !repo
        .git(&["write-tree"])
        .is_ok_and(|current| current.trim() == tree)
    {
        return Ok(protected_tree);
    }
    if repo.git(&["read-tree", &protected_tree]).is_err() {
        return Ok(tree.to_owned());
    }
    for (path, staged, protected) in worktree_updates {
        let mut local = repo.root().to_path_buf();
        let regular = Path::new(&path).components().all(|component| {
            local.push(component);
            std::fs::symlink_metadata(&local)
                .is_ok_and(|metadata| !metadata.file_type().is_symlink())
        });
        if !regular || !std::fs::read(&local).is_ok_and(|current| current == staged) {
            continue;
        }
        let saved = (|| -> crate::Result<FileSnapshot> {
            let snapshot = FileSnapshot::capture(local.clone())?;
            let mut temporary =
                tempfile::NamedTempFile::new_in(local.parent().context("file has no parent")?)?;
            std::io::Write::write_all(&mut temporary, &protected)?;
            temporary
                .as_file()
                .set_permissions(std::fs::metadata(&local)?.permissions())?;
            temporary.persist(&local)?;
            Ok(snapshot)
        })();
        if let Ok(saved) = saved {
            original.protected_files.push(saved);
        }
    }
    Ok(protected_tree)
}

fn read_protected_file_blob(repo: &Repo, oid: &str, _path: &str) -> crate::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    repo.git_cat_file_batch(vec![oid.to_owned()], 8 * 1024 * 1024, |_, _, body| {
        if let crate::domain::repo::ObjectBody::Read(content) = body {
            bytes.extend_from_slice(content);
        }
        Ok(())
    })?;
    Ok(bytes)
}

/// A shared file's text protected for a commit, `None` when it needs no change, or [`Pending`]
/// (as an error) while it has not passed protection in full. A file commit is explicit and can be
/// retried, so it waits rather than committing what the worker did not protect.
fn protect_shared_file_text(
    repo: &Repo,
    path: &str,
    bytes: &[u8],
) -> crate::Result<Option<String>> {
    if matches!(crate::domain::lfs::Pointer::parse(bytes), Ok(Some(_))) {
        return Ok(None);
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(None);
    };
    if text.contains('\0') {
        return Ok(None);
    }
    let mode = if path.ends_with(".json") || path.ends_with(".jsonl") {
        crate::domain::privacy::projector::Mode::ProtectJsonl
    } else {
        crate::domain::privacy::projector::Mode::ProtectText
    };
    let protected =
        crate::domain::privacy::service::protect_for_commit(Some(repo.root()), text, mode)?;
    Ok((protected != text).then_some(protected))
}

fn staged_paths(repo: &Repo, base: &str) -> crate::Result<Vec<String>> {
    let bytes = repo.git_bytes_result(&["diff", "--cached", "--name-only", "-z", base, "--"])?;
    bytes
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| {
            std::str::from_utf8(path)
                .map(str::to_owned)
                .map_err(|_| anyhow::anyhow!("staged path is not valid UTF-8"))
        })
        .collect()
}

// This snapshots every path the file-commit implementation itself mutates. As with native Git,
// arbitrary worktree side effects created by a user hook are owned by that hook and are not
// guessed at or deleted during rollback.
struct FileCommitState {
    index: FileSnapshot,
    attributes: FileSnapshot,
    meta: FileSnapshot,
    protected_files: Vec<FileSnapshot>,
}

impl FileCommitState {
    fn capture(repo: &Repo) -> crate::Result<Self> {
        let git_index = repo.git(&["rev-parse", "--git-path", "index"])?;
        let git_index = std::path::PathBuf::from(git_index.trim());
        let git_index = if git_index.is_absolute() {
            git_index
        } else {
            repo.root().join(git_index)
        };
        Ok(Self {
            index: FileSnapshot::capture(git_index)?,
            attributes: FileSnapshot::capture(repo.root().join(meta::ATTRS_FILE))?,
            meta: FileSnapshot::capture(repo.root().join(meta::FILE))?,
            protected_files: Vec::new(),
        })
    }

    fn restore(&self) -> crate::Result<()> {
        // Restore worktree bytes before the index: if either path cannot be restored, leaving the
        // exact original index in place would falsely describe a worktree state that no longer
        // exists. A successful rollback restores all three byte layers.
        for file in &self.protected_files {
            file.restore()?;
        }
        self.attributes.restore()?;
        self.meta.restore()?;
        self.index.restore()?;
        Ok(())
    }
}

enum FileSnapshotBody {
    Missing,
    Regular {
        bytes: Vec<u8>,
        permissions: std::fs::Permissions,
    },
    // Storage preflights reject these before changing them. Retain the shape so rollback can
    // verify that the rejected operation did not replace the user's path behind our back.
    NonRegular,
}

struct FileSnapshot {
    path: std::path::PathBuf,
    body: FileSnapshotBody,
}

impl FileSnapshot {
    fn capture(path: std::path::PathBuf) -> crate::Result<Self> {
        let body = match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => FileSnapshotBody::Regular {
                bytes: std::fs::read(&path)?,
                permissions: metadata.permissions(),
            },
            Ok(_) => FileSnapshotBody::NonRegular,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => FileSnapshotBody::Missing,
            Err(error) => return Err(error.into()),
        };
        Ok(Self { path, body })
    }

    fn restore(&self) -> crate::Result<()> {
        match &self.body {
            FileSnapshotBody::Missing => match std::fs::symlink_metadata(&self.path) {
                Ok(metadata) if metadata.file_type().is_file() => {
                    std::fs::remove_file(&self.path)?;
                    Ok(())
                }
                Ok(_) => anyhow::bail!(
                    "cannot restore missing path {} because it became non-regular",
                    self.path.display()
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
            },
            FileSnapshotBody::Regular { bytes, permissions } => {
                match std::fs::symlink_metadata(&self.path) {
                    Ok(metadata) if !metadata.file_type().is_file() => anyhow::bail!(
                        "cannot restore regular file {} because it became non-regular",
                        self.path.display()
                    ),
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
                let parent = self.path.parent().ok_or_else(|| {
                    anyhow::anyhow!(
                        "cannot restore path without a parent: {}",
                        self.path.display()
                    )
                })?;
                std::fs::create_dir_all(parent)?;
                let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
                {
                    use std::io::Write as _;
                    temporary.write_all(bytes)?;
                }
                temporary.as_file().sync_all()?;
                std::fs::set_permissions(temporary.path(), permissions.clone())?;
                temporary.persist(&self.path).map_err(|error| error.error)?;
                Ok(())
            }
            FileSnapshotBody::NonRegular => match std::fs::symlink_metadata(&self.path) {
                Ok(metadata) if !metadata.file_type().is_file() => Ok(()),
                Ok(_) => anyhow::bail!(
                    "cannot restore non-regular path {} because it became a regular file",
                    self.path.display()
                ),
                Err(error) => Err(error.into()),
            },
        }
    }
}

/// What `--code` did in the code checkout.
enum CodeCommit {
    /// The anchor names the checkout's HEAD, after the commit when there was one; it is exact
    /// unless the worktree still differs from it.
    Anchored(String, Completeness),
    /// A safety gate refused the automatic commit **on the code side**; the session settlement
    /// still proceeds and records partial for a dirty worktree. Turning this expected degradation
    /// into a refusal would throw away the transcript as well, while the warning said only
    /// "skipping the automatic commit".
    Skipped,
    /// The checkout holds untracked paths. Nothing tells whose they are, so none is staged and
    /// the whole settlement refuses before it writes anything; a code commit without them would
    /// anchor a tree that silently lacks files the agent may have created.
    Untracked(Vec<String>),
}

/// `--code`: make one commit in the code checkout at `cwd` and return the anchor.
///
/// Only tracked changes and what is already staged go in: `git add -A` would sweep every stray
/// screenshot, cache and editor file of the checkout onto whatever branch it has checked out.
fn code_commit(cwd: &str, what: &str) -> crate::Result<CodeCommit> {
    let p = Path::new(cwd);
    let is_repo = meta::code_of(p).is_some();
    if !is_repo {
        ui::warning("--code: cwd isn’t a git repo — skipping the code commit and anchor");
        return Ok(CodeCommit::Skipped);
    }
    // **The filter check comes before any git command that touches the worktree.**
    //
    // Standing in front of `git add` is not enough: ahead of it sits a `git status
    // --porcelain`, and `status` **runs the clean filter** while working out which paths changed,
    // so that arbitrary command has already run before the gate comes down.
    //
    // `GIT_SAFE` turns off hooks and fsmonitor, but a filter cannot be turned off: git reads the
    // worktree's `.gitattributes`, takes the name it assigns a file, looks up
    // `filter.<name>.clean` in the repository config, and runs it. The agent can write both of
    // those — so "record the changes" becomes "run an arbitrary command for the agent, with no
    // approval". Git has no `--no-filters` (`-c filter.X.clean=` has to name each filter, and the
    // names are chosen by the other side), so the answer on sight is to not do it.
    //
    // `git config --get-regexp` only reads config and never touches the worktree, so it is itself
    // safe.
    if let Some(names) = meta::configured_clean_filters(p) {
        ui::warning(&format!(
            "--code: this repo configures a git clean/smudge filter ({names}) — skipping the automatic commit"
        ));
        println!(
            "{}",
            ui::dim(
                "  a filter is an arbitrary command git runs while staging, and the agent can write both the filter and .gitattributes"
            )
        );
        println!(
            "{}",
            ui::dim("  commit it yourself if that filter is one you set up")
        );
        return Ok(CodeCommit::Skipped);
    }

    let untracked = untracked_code_paths(p)?;
    if !untracked.is_empty() {
        return Ok(CodeCommit::Untracked(untracked));
    }

    if code_repo_dirty(p) {
        let msg = format!("work: {what} (agit commit --code)");
        // The same reason as the adjacent `code_repo_dirty`, and these two need guarding more
        // than `status` does: `add` runs `core.fsmonitor` and `commit` runs hooks (`pre-commit` /
        // `commit-msg` / `prepare-commit-msg`) — and this function runs **inside** the repo the
        // agent has just been writing to. One line written into `.git/hooks/pre-commit` and the
        // next `agit commit --code` executes it for the agent, with no approval at all. See
        // `meta::GIT_SAFE`.
        let out = code_git(p, &["add", "-u"])?;
        if !out.status.success() {
            anyhow::bail!(
                "git add -u failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        // A worktree can be dirty with nothing to stage (a submodule's own untracked files, say);
        // `git commit` would then fail on an empty index.
        let staged = !code_git(p, &["diff", "--cached", "--quiet"])?
            .status
            .success();
        if staged {
            let out = code_git(p, &["commit", "-m", &msg])?;
            if !out.status.success() {
                anyhow::bail!(
                    "git commit failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            // The commit lands on whatever this checkout has checked out, which may be a branch
            // the user works on; say which, and where.
            let branch = code_git(p, &["symbolic-ref", "--quiet", "--short", "HEAD"])
                .ok()
                .filter(|out| out.status.success())
                .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
                .map_or_else(
                    || "a detached HEAD".to_string(),
                    |b| format!("branch `{b}`"),
                );
            ui::success(&format!(
                "--code: committed tracked changes on {branch} in {}",
                ui::tilde(p)
            ));
        }
    }
    let sha = meta::code_of(p).expect("just verified it’s a repo");
    // What `git add -u` cannot record (a submodule's own uncommitted changes, say) is still in
    // the worktree; an anchor called exact would then claim a code state HEAD cannot restore.
    let completeness = if code_repo_dirty(p) {
        Completeness::Partial
    } else {
        Completeness::Exact
    };
    Ok(CodeCommit::Anchored(sha, completeness))
}

/// Untracked, not ignored paths in the code checkout, as `git status` names them (an untracked
/// directory is one entry).
fn untracked_code_paths(p: &Path) -> crate::Result<Vec<String>> {
    // `git status` runs `core.fsmonitor` inside the checkout the agent writes to; `code_git`
    // applies `meta::GIT_SAFE`. The caller has already refused clean filters.
    // An explicit mode, because `status.showUntrackedFiles=no` would otherwise hide them all.
    // Submodule worktrees stay unread: their files never show as untracked here, and reading
    // them would run the submodules' own clean filters.
    let out = code_git(
        p,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=all",
        ],
    )?;
    if !out.status.success() {
        anyhow::bail!(
            "git status failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut entries = text.split('\0').filter(|e| !e.is_empty());
    let mut untracked = Vec::new();
    while let Some(entry) = entries.next() {
        if let Some(path) = entry.strip_prefix("?? ") {
            untracked.push(path.to_string());
        } else if matches!(entry.as_bytes().first(), Some(b'R' | b'C')) {
            // A rename or copy carries its source path as the next NUL-separated field.
            entries.next();
        }
    }
    Ok(untracked)
}

fn refuse_untracked_code_paths(code_dir: &str, paths: &[String]) {
    const SHOWN: usize = 10;
    ui::error(&format!(
        "--code: {} has untracked files; agit stages only tracked changes and will not guess which of these belong to the commit:",
        ui::tilde(Path::new(code_dir))
    ));
    for path in paths.iter().take(SHOWN) {
        eprintln!("  {path}");
    }
    if paths.len() > SHOWN {
        eprintln!("  … and {} more", paths.len() - SHOWN);
    }
    ui::hint("`git add` the ones that belong to this work, and remove or ignore the rest");
    ui::hint(
        "run `agit commit --code` from the checkout the agent edited, or drop --code to settle the session only",
    );
}

fn code_git(p: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    crate::infra::git_runtime::command()
        .args(crate::domain::meta::GIT_SAFE)
        .args(args)
        .current_dir(p)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
}

fn cwd_state_is_dirty(state: Option<&meta::CwdState>) -> bool {
    match state.map(|state| state.worktree) {
        Some(meta::WorktreeStatus::Clean) | None => false,
        Some(meta::WorktreeStatus::Dirty)
        | Some(meta::WorktreeStatus::Conflicted)
        | Some(meta::WorktreeStatus::Unknown) => true,
    }
}

fn code_repo_dirty(cwd: &Path) -> bool {
    // **The filter gate belongs in the status check itself.**
    //
    // `git status --porcelain` **runs the clean filter** while working out which paths changed.
    // Keeping the check inside the status decision keeps a future call site from going around the
    // filter gate.
    //
    // A configured filter counts as "dirty": that is the conservative answer to "cannot tell",
    // and `code_commit` refuses the automatic commit outright further up.
    if meta::configured_clean_filters(cwd).is_some() {
        return true;
    }
    // This runs inside **the user's own code repo**, which the agent has just written to.
    // `git status` executes `core.fsmonitor` — see `meta::GIT_SAFE`. Submodules are compared
    // explicitly: `submodule.<name>.ignore` would otherwise hide edits HEAD cannot restore.
    crate::infra::git_runtime::command()
        .args(crate::domain::meta::GIT_SAFE)
        .args(["status", "--porcelain", "--ignore-submodules=none"])
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(false)
}

// ───────────────────── Legacy-form lookup (compat) ──────────────────────

enum Located {
    Found(Box<Link>),
    Explained(ExitCode),
}

fn locate(store: &Store, sel: &str) -> crate::Result<Located> {
    let all = link::list(store);
    if all.is_empty() {
        ui::error("no sessions adopted yet.");
        ui::hint("adopt one with `agit import` and record the first version");
        return Ok(Located::Explained(ExitCode::Precondition));
    }
    let by_session: Vec<Link> = all
        .iter()
        .filter(|l| l.session_id.starts_with(sel))
        .cloned()
        .collect();
    match by_session.len() {
        1 => Ok(Located::Found(Box::new(
            by_session.into_iter().next().unwrap(),
        ))),
        0 => {
            ui::error(&format!(
                "no native session id starts with `{sel}`; name owner/repo@branch or an adopted session id explicitly."
            ));
            Ok(Located::Explained(ExitCode::Ref))
        }
        n => {
            ui::error(&format!("`{sel}` matches {n} sessions."));
            Ok(Located::Explained(ExitCode::Ref))
        }
    }
}

/// The legacy call site of `agit import`: record the initial version (now = per-turn settlement).
/// `owner` is the namespace the repo lives in (one's own name or the org it belongs to) and
/// `author` is the signed-in account: the version is recorded in the former's repo and signed with
/// the latter's name. When the link records a namespace, that is the directory — no guessing by
/// name.
pub fn record(store: &Store, lk: Link, agent: &str, owner: &str, author: &str) -> CmdResult {
    if lk.branch.is_none() {
        anyhow::bail!("the imported session has no explicit branch claim");
    }
    let repo_dir = if lk.owner.is_some() {
        crate::infra::config::repo_dir(owner, agent)?
    } else {
        super::clone::checkout_for_recording(owner, agent)?
    };
    record_at(
        store,
        lk,
        agent,
        owner,
        author,
        &repo_dir,
        true,
        None,
        false,
        Default::default(),
    )
}

/// Import settlement uses the repository selected before its adoption writes.
///
/// With `automatic_push` false the settlement stays local even when automatic pushing is on, and
/// one line names the `agit push` that publishes it on purpose. A `milestone` lands on the named
/// turn, or on the last settled turn without one.
#[allow(clippy::too_many_arguments)]
pub(super) fn record_at(
    store: &Store,
    lk: Link,
    agent: &str,
    owner: &str,
    author: &str,
    repo_dir: &Path,
    automatic_push: bool,
    milestone: Option<(String, Option<u32>)>,
    capture: bool,
    codex_import: CodexImport,
) -> CmdResult {
    let branch = lk
        .branch
        .clone()
        .ok_or_else(|| anyhow::anyhow!("the imported session has no explicit branch claim"))?;
    let slug = format!("{owner}/{agent}");
    let (milestone, milestone_turn) =
        milestone.map_or((None, None), |(text, turn)| (Some(text), turn));
    let opts = SettleOpts {
        milestone,
        milestone_turn,
        tag: None,
        code: false,
        completed_only: false,
        native_completions: Vec::new(),
        stop_receipt: None,
        historical: true,
        codex_import,
        message: None,
        paths: vec![],
        quiet: false,
        capture,
    };
    if automatic_push {
        return settle(store, repo_dir, &slug, &branch, lk, author, opts);
    }
    let result = settle_local(store, repo_dir, &slug, &branch, lk, author, opts);
    if matches!(result, Ok(ExitCode::Ok)) && Repo::at(repo_dir).auto_push_enabled().unwrap_or(false)
    {
        let target = format!("{slug}@{branch}");
        ui::warning(&format!(
            "{target} is saved locally and not pushed automatically: this import names a session other than the current conversation; publish it on purpose with `agit push {}`",
            ui::session::shell_arg(&target)
        ));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Codex session settles only into a session line of its own folder or one above it.
    #[test]
    fn a_codex_session_settles_only_into_a_line_of_its_own_folder() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir_all(project.join("sub")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let at = |path: &std::path::Path| path.to_string_lossy().into_owned();
        assert!(settles_in_folder(Some(&at(&project)), &at(&project)));
        assert!(settles_in_folder(
            Some(&at(&project.join("sub"))),
            &at(&project)
        ));
        assert!(!settles_in_folder(Some(&at(&elsewhere)), &at(&project)));
        assert!(!settles_in_folder(None, &at(&project)));
        assert!(settles_in_folder(Some(&at(&elsewhere)), ""));
    }
    use crate::domain::link::Link;
    use crate::domain::store::Store;

    /// The RC supervisor reads a clean exit with nothing committed as "nothing to settle" and stops
    /// retrying, so its settlement fails when the privacy check could not run at all, and the wait
    /// is recorded for `agit status`. A hook's settlement stays a clean exit: the next turn tries
    /// again, and a failing hook would show an error in the person's terminal. A clean exit for the
    /// supervisor leaves its turns unsettled with nobody told.
    #[test]
    fn a_privacy_check_that_could_not_run_fails_the_supervisors_settlement() {
        if crate::rc::in_isolated_test(
            "commands::commit::tests::a_privacy_check_that_could_not_run_fails_the_supervisors_settlement",
        ) {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        // SAFETY: the isolated child runs this test alone on one thread.
        unsafe {
            std::env::set_var("AGIT_HOME", home.path());
        }
        let link = Link::new("claude-code", "session-a", None);
        let reason = Some(crate::domain::privacy::projector::Reason::SpawnFailed);
        assert_eq!(
            privacy_pending(&link, true, 2, reason, None, true).unwrap(),
            ExitCode::Precondition
        );
        assert_eq!(
            privacy_pending(&link, true, 2, reason, None, false).unwrap(),
            ExitCode::Ok
        );
        assert_eq!(
            crate::domain::privacy::pending::load()["session-a"].reason,
            "spawn_failed"
        );
        // The attempt right after a failed start finds the worker held back: still unable to run.
        let held = Some(crate::domain::privacy::projector::Reason::Backoff);
        assert_eq!(
            privacy_pending(&link, true, 2, held, None, true).unwrap(),
            ExitCode::Precondition
        );
        let busy = Some(crate::domain::privacy::projector::Reason::LockBusy);
        assert_eq!(
            privacy_pending(&link, true, 2, busy, None, true).unwrap(),
            ExitCode::Ok,
            "a worker busy with another caller is the ordinary wait"
        );
    }

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("store");
        std::fs::create_dir_all(&root).unwrap();
        (d, Store::at(root))
    }

    #[test]
    fn a_repo_name_cannot_select_its_only_adopted_session() {
        let (_dir, store) = store();
        let mut selected = Link::new("codex", "explicit-native-session", None);
        selected.agent = Some("qa".into());
        selected.owner = Some("me".into());
        selected.branch = Some("work".into());
        link::write(&store, &selected).unwrap();
        assert!(matches!(
            locate(&store, "qa").unwrap(),
            Located::Explained(_)
        ));
        assert!(matches!(
            locate(&store, "explicit-native-session").unwrap(),
            Located::Found(_)
        ));
    }

    const META: &str = r#"{"type":"session_meta","payload":{"id":"AB","cwd":"/repo/one"}}"#;

    #[test]
    fn opencode_v2_saves_through_idle_while_the_next_reply_can_still_change() {
        let meta = "{\"kind\":\"opencode.meta\",\"version\":\"2.4.3\"}\n";
        let turn = concat!(
            "{\"kind\":\"session_message\",\"type\":\"user\",\"data\":{\"text\":\"question\"}}\n",
            "{\"kind\":\"session_message\",\"type\":\"assistant\",\"data\":{\"content\":[{\"type\":\"text\",\"text\":\"partial\"}]}}\n",
        );
        let idle = "{\"kind\":\"session_message\",\"type\":\"idle\",\"data\":{\"outcome\":\"succeeded\"}}\n";
        let boundary = |text: &str| completed_native_boundary("opencode", text).unwrap();
        let first = format!("{meta}{turn}");
        assert_eq!(boundary(&first), None);
        let completed = format!("{first}{idle}");
        let streaming = format!("{completed}{turn}");
        assert!(has_in_flight_turn("opencode", &streaming).unwrap());
        assert_eq!(boundary(&streaming), Some(completed.len() as u64));
        let finished = format!(
            "{completed}{}{idle}",
            turn.replace("partial", "final answer")
        );
        assert_eq!(boundary(&finished), Some(finished.len() as u64));
        let transitional = first.replace("2.4.3", "1.19.5");
        assert_eq!(boundary(&transitional), Some(transitional.len() as u64));
    }

    fn codex_user(t: &str) -> String {
        format!(
            "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"{t}\"}}]}}}}\n"
        )
    }

    fn codex_asst(t: &str) -> String {
        format!(
            "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{t}\"}}]}}}}\n"
        )
    }

    /// A merge or runtime switch may skip the records before the next prompt only where
    /// settlement never offers them alone. A runtime that closes turns natively may still be
    /// continuing its turn, and a partial line may be the next prompt: skipping either lets a new
    /// writer replace one that holds unsettled work.
    #[test]
    fn leading_turnless_len_skips_only_records_settlement_never_offers_alone() {
        let reply = "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}\n";
        let prompt = "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"next\"}}\n";
        let partial = "{\"type\":\"user\",\"message\":{\"content\":\"unfin";
        for tail in [prompt, partial] {
            assert_eq!(
                leading_turnless_len("claude-code", &format!("{reply}{tail}")).unwrap(),
                Some(reply.len()),
                "{tail}"
            );
        }
        assert_eq!(
            leading_turnless_len("claude-code", reply).unwrap(),
            Some(reply.len())
        );
        let call = "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"exec\",\"call_id\":\"call\",\"arguments\":\"{}\"}}\n";
        assert_eq!(leading_turnless_len("codex", call).unwrap(), None);
    }

    #[cfg(feature = "rc")]
    #[test]
    fn native_archive_waits_for_turn_end_after_tool_results_and_commentary() {
        let end = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n";
        let task = serde_json::json!({"type":"response_item", "payload":{
            "type":"agent_message", "author":"/root", "recipient":"/root/worker",
            "content":[
                {"type":"input_text", "text":"Message Type: NEW_TASK\nTask name: /root/worker\nSender: /root\nPayload:\n"},
                {"type":"encrypted_content", "encrypted_content":"opaque-delegated-task"}
            ]
        }});
        let header = serde_json::json!({"type":"session_meta","payload":{"id":"n","cwd":"/tmp","thread_source":"subagent","agent_path":"/root/worker"}});
        let first = format!("{header}\n{task}\n{}", codex_asst("ready"));
        assert_eq!(completed_native_boundary("codex", &first).unwrap(), None);
        let settled = format!("{first}{end}");
        let mut active = format!(
            "{settled}{}{}{}{}",
            codex_user("continue"),
            codex_asst("Working"),
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"exec\",\"call_id\":\"call\",\"arguments\":\"{}\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"call\",\"output\":\"done\"}}\n",
        );
        for suffix in [codex_asst("More work"), codex_asst("Final answer")] {
            active.push_str(&suffix);
            assert_eq!(
                completed_native_boundary("codex", &active).unwrap(),
                Some(settled.len() as u64)
            );
        }
        active.push_str(end);
        assert_eq!(
            completed_native_boundary("codex", &active).unwrap(),
            Some(active.len() as u64)
        );
        let aborted = format!(
            "{active}{}{}{}{}",
            codex_user("cancel this turn"),
            codex_asst("Starting the requested work"),
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"exec\",\"call_id\":\"pending\",\"arguments\":\"{}\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"turn_aborted\",\"reason\":\"interrupted\"}}\n",
        );
        assert_eq!(
            completed_native_boundary("codex", &aborted).unwrap(),
            Some(aborted.len() as u64)
        );
        let ir = crate::adapter::get("codex")
            .unwrap()
            .parse(&aborted)
            .unwrap();
        assert_eq!(crate::domain::turn::completed_count(&ir), 3);
        assert!(!has_in_flight_turn("codex", &aborted).unwrap());
        let adapter = crate::adapter::get("codex").unwrap();
        assert_eq!(
            turn_chunks(&aborted, &ir, &adapter.open_tool_calls(&aborted))
                .last()
                .unwrap()
                .end_byte,
            aborted.len()
        );
    }

    fn opts() -> SettleOpts {
        SettleOpts {
            milestone: None,
            milestone_turn: None,
            tag: None,
            code: false,
            completed_only: false,
            native_completions: Vec::new(),
            stop_receipt: None,
            historical: false,
            codex_import: Default::default(),
            message: None,
            paths: vec![],
            quiet: false,
            capture: false,
        }
    }

    /// A Claude Code turn whose agent is woken again by a background task's notification, with
    /// no new prompt, settles in parts: the reply the first Stop reports, then at each later Stop
    /// exactly the work since, as a further commit under the same ordinal, and the next prompt's
    /// commit starts after all of it. Skipping by turn ordinal would report "nothing new" at the
    /// later Stops and fold the continuation into the next prompt's commit. A settlement that
    /// catches up on several Stops lands one commit per turn it reaches, not one per execution.
    ///
    /// The cut never lands half an execution, and the merge precondition reads the same cut:
    /// nothing settles while the work has a call without output or has not written its reply
    /// (the Stop hook waits for that record), including a reply one chain writes while another
    /// chain's call is still open, and a thinking or call record its writer stamped terminal.
    /// An execution that ends without a terminal reply (an interruption, a generated reply) or
    /// a manual compaction still settles at its Stop instead of reading as unfinished until the
    /// next reply; work that ends some other way is closed by the next prompt and lands as a
    /// part of its own turn.
    #[test]
    fn claude_notification_continuations_settle_at_their_own_stop_under_the_same_turn() {
        let (_directory, store) = store();
        let (_repository, repo) = setup_repo();
        let records = |text: &str| {
            text.lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .collect::<Vec<_>>()
        };
        let line = |value: serde_json::Value| format!("{value}\n");
        let prompt = |text: &str| {
            line(
                serde_json::json!({"type": "user", "sessionId": "AB", "cwd": "/repo/one",
                "message": {"role": "user", "content": text}}),
            )
        };
        let call = |id: &str, command: &str| {
            line(
                serde_json::json!({"type": "assistant", "message": {"role": "assistant",
                "model": "claude-opus-4-5", "stop_reason": "tool_use", "content": [
                    {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": command}}]}}),
            )
        };
        let output = |id: &str, text: &str| {
            line(
                serde_json::json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": id, "content": text}]}}),
            )
        };
        let reply = |text: &str| {
            line(
                serde_json::json!({"type": "assistant", "message": {"role": "assistant",
                "model": "claude-opus-4-5", "stop_reason": "end_turn",
                "content": [{"type": "text", "text": text}]}}),
            )
        };
        let stopped = line(
            serde_json::json!({"type": "system", "subtype": "stop_hook_summary",
            "hookCount": 1, "hookInfos": [{"command": "agit hooks settle", "durationMs": 1}],
            "hookErrors": [], "preventedContinuation": false, "stopReason": "",
            "level": "suggestion"}),
        );
        let notification = "<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n<summary>Background command \"cargo test\" completed</summary>\n</task-notification>";
        let woken = format!(
            "{stopped}{}{}{}",
            line(
                serde_json::json!({"type": "queue-operation", "operation": "enqueue",
                "content": notification})
            ),
            line(serde_json::json!({"type": "queue-operation", "operation": "dequeue"})),
            line(serde_json::json!({"type": "user", "promptSource": "system",
                "message": {"role": "user", "content": notification}})),
        );
        let settle = |text: &str, fresh| {
            let mut claim = link::get(&store, "claude-code", "AB").unwrap_or_else(|| {
                let mut claim = link();
                claim.source = "claude-code".into();
                claim
            });
            claim.source = "claude-code".into();
            assert_eq!(
                settle_bytes(
                    &store,
                    &repo,
                    "alice/photo",
                    "main",
                    claim,
                    text.as_bytes(),
                    "alice",
                    opts(),
                    fresh,
                    true
                )
                .unwrap(),
                ExitCode::Ok
            );
            repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned()
        };
        let pending = crate::adapter::claude_code::stop_record_pending;
        let in_flight = |text: &str| has_in_flight_turn("claude-code", text).unwrap();
        let log_at = |revision: &str| {
            let (log, _) = storage::materialize_pair_at(repo.root(), revision).unwrap();
            records(&transcript::unwrap_strict(&log).unwrap())
        };
        // Settling `text` lands exactly one further commit of turn 1 on `tip`, holding `settled`.
        let lands_part = |text: &str, settled: &str, tip: &str| {
            assert!(!in_flight(text));
            let landed = settle(text, false);
            assert_eq!(meta::read_at_ref(&repo, "HEAD").unwrap().turn, Some(1));
            assert_eq!(repo.git(&["rev-parse", "HEAD^"]).unwrap().trim(), tip);
            assert_eq!(log_at("HEAD"), records(settled));
            landed
        };

        let first = format!(
            "{}{}{}{}",
            prompt("run the test suite in the background"),
            call("toolu_1", "cargo test &"),
            output("toolu_1", "Command running in background with ID: b1"),
            reply("The suite is running in the background.")
        );
        assert!(!pending(&first));
        let first_tip = settle(&first, true);
        assert_eq!(meta::read_at_ref(&repo, "HEAD").unwrap().turn, Some(1));

        let running = format!("{first}{woken}{}", call("toolu_2", "cat b1.output"));
        let unflushed = format!("{running}{}", output("toolu_2", "test result: ok"));
        for (text, waits) in [
            (format!("{first}{woken}"), true),
            (running, false),
            (unflushed.clone(), true),
        ] {
            assert_eq!(pending(&text), waits);
            assert_eq!(
                settle(&text, false),
                first_tip,
                "an unfinished continuation settles"
            );
        }
        assert!(in_flight(&unflushed));

        let continued = format!("{unflushed}{}", reply("All tests pass."));
        assert!(!pending(&continued));
        let continued_tip = lands_part(&continued, &continued, &first_tip);
        assert_eq!(log_at("HEAD^"), records(&first));
        assert_eq!(settle(&continued, false), continued_tip);

        // One message whose writer stamps each block record with the message's stop reason.
        let stamped = |block: serde_json::Value| {
            line(
                serde_json::json!({"type": "assistant", "message": {"id": "msg_3",
                "role": "assistant", "model": "claude-opus-4-5", "stop_reason": "end_turn",
                "content": [block]}}),
            )
        };
        let thinking = format!(
            "{continued}{woken}{}{}{}",
            call("toolu_w", "date"),
            output("toolu_w", "Tue"),
            stamped(serde_json::json!({"type": "thinking", "thinking": "", "signature": "s"}))
        );
        let scheduled = format!(
            "{thinking}{}",
            stamped(
                serde_json::json!({"type": "tool_use", "id": "toolu_3", "name": "ScheduleWakeup",
                "input": {}})
            )
        );
        // The Stop keeps waiting while only the message's thinking block is on disk and stops
        // once its text lands; a trailing call is answered only after the Stop hooks return.
        assert!(pending(&thinking));
        assert!(!pending(&scheduled));
        let answered = format!(
            "{thinking}{}",
            stamped(serde_json::json!({"type": "text", "text": "It is Tuesday."}))
        );
        assert!(!pending(&answered));
        assert!(!in_flight(&answered));
        let other_chain = format!("{scheduled}{woken}{}", reply("The other chain is done."));
        for text in [&thinking, &scheduled, &other_chain] {
            assert_eq!(
                settle(text, false),
                continued_tip,
                "half an execution settles"
            );
        }
        assert!(in_flight(&other_chain));
        let joined = format!(
            "{other_chain}{}{}",
            output("toolu_3", "scheduled"),
            reply("Both chains are done.")
        );
        let mut tip = lands_part(&joined, &joined, &continued_tip);
        let mut text = joined;

        let interrupted = line(
            serde_json::json!({"type": "user", "message": {"role": "user",
            "content": [{"type": "text", "text": "[Request interrupted by user]"}]}}),
        );
        let generated = line(
            serde_json::json!({"type": "assistant", "message": {"role": "assistant",
            "model": "<synthetic>", "stop_reason": "stop_sequence",
            "content": [{"type": "text", "text": "No response requested."}]}}),
        );
        for (index, ending) in [interrupted, generated].into_iter().enumerate() {
            let id = format!("toolu_end_{index}");
            text = format!(
                "{text}{woken}{}{}{ending}",
                call(&id, "cargo build"),
                output(&id, "Finished")
            );
            tip = lands_part(&text, &text, &tip);
        }
        let compacted = format!(
            "{text}{}{}",
            line(
                serde_json::json!({"type": "system", "subtype": "compact_boundary",
                "compactMetadata": {"trigger": "manual", "preTokens": 1}})
            ),
            line(serde_json::json!({"type": "user", "isCompactSummary": true,
                "message": {"role": "user", "content": "Summary: the suite passes."}})),
        );
        text = format!(
            "{compacted}{}{}",
            prompt("<command-name>/compact</command-name>"),
            prompt("<local-command-stdout>Compacted</local-command-stdout>"),
        );
        tip = lands_part(&text, &compacted, &tip);

        let abandoned = format!(
            "{text}{woken}{}{}",
            call("toolu_4", "cargo fmt"),
            output("toolu_4", "formatted")
        );
        assert!(in_flight(&abandoned));
        assert_eq!(settle(&abandoned, false), tip);
        let next = format!(
            "{abandoned}{}{}",
            prompt("now fix the warning"),
            reply("Fixed.")
        );
        let second_tip = settle(&next, false);
        assert_eq!(meta::read_at_ref(&repo, "HEAD").unwrap().turn, Some(2));
        assert_eq!(meta::read_at_ref(&repo, "HEAD^").unwrap().turn, Some(1));
        assert_eq!(repo.git(&["rev-parse", "HEAD~2"]).unwrap().trim(), tip);
        assert_eq!(log_at("HEAD^"), records(&abandoned));
        assert_eq!(log_at("HEAD"), records(&next));

        // A settlement that catches up on several Stops lands one commit per turn it reaches:
        // the rest of turn 2 as one further part, turn 3 as one commit, and nothing of the
        // execution still running. Each execution closes with the duration record the writer
        // adds, which is a completion of its own.
        let duration = line(
            serde_json::json!({"type": "system", "subtype": "turn_duration",
            "durationMs": 1}),
        );
        let wake = |text: &str, id: &str, said: &str| {
            format!(
                "{text}{woken}{}{}{}{duration}",
                call(id, "cargo test"),
                output(id, "ok"),
                reply(said)
            )
        };
        let second_done = wake(
            &wake(&next, "toolu_5", "Second pass done."),
            "toolu_6",
            "Third pass done.",
        );
        let third_done = wake(
            &format!(
                "{second_done}{}{}{duration}",
                prompt("now ship it"),
                reply("Shipping.")
            ),
            "toolu_7",
            "Shipped.",
        );
        let shipping = format!("{third_done}{woken}{}", call("toolu_8", "git push"));
        settle(&shipping, false);
        assert_eq!(meta::read_at_ref(&repo, "HEAD").unwrap().turn, Some(3));
        assert_eq!(meta::read_at_ref(&repo, "HEAD^").unwrap().turn, Some(2));
        assert_eq!(
            repo.git(&["rev-parse", "HEAD~2"]).unwrap().trim(),
            second_tip
        );
        assert_eq!(log_at("HEAD^"), records(&second_done));
        assert_eq!(log_at("HEAD"), records(&third_done));
    }

    #[test]
    fn native_completion_receipts_settle_an_unanswered_turn_and_its_continuation_separately() {
        let (_directory, store) = store();
        let (_repository, repo) = setup_repo();
        let records = |text: &str| {
            text.lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .collect::<Vec<_>>()
        };
        let stopped = "{\"type\":\"user\",\"sessionId\":\"AB\",\"message\":{\"role\":\"user\",\"content\":\"stopped before any reply\"}}\n";
        let continuation = format!(
            "{stopped}{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":\"continued without another prompt\",\"stop_reason\":\"end_turn\"}}}}\n"
        );
        let running = format!(
            "{continuation}{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"still in flight\"}}}}\n"
        );
        let settle = |text: &str, boundaries: Vec<usize>, fresh| {
            let mut options = opts();
            options.completed_only = true;
            options.native_completions = boundaries;
            let claim = link::get(&store, "claude-code", "AB").unwrap_or_else(|| {
                let mut claim = link();
                claim.source = "claude-code".into();
                claim
            });
            assert_eq!(
                settle_bytes(
                    &store,
                    &repo,
                    "alice/photo",
                    "main",
                    claim,
                    text.as_bytes(),
                    "alice",
                    options,
                    fresh,
                    true
                )
                .unwrap(),
                ExitCode::Ok
            );
        };
        settle(stopped, vec![stopped.len()], true);
        let stopped_tip = repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        assert_eq!(
            meta::read_at_ref(&repo, "HEAD").unwrap().baseline_bytes,
            Some(stopped.len() as u64)
        );
        let (log, _) = storage::materialize_pair_at(repo.root(), "HEAD").unwrap();
        assert_eq!(
            records(&transcript::unwrap_strict(&log).unwrap()),
            records(stopped)
        );

        settle(&running, vec![stopped.len()], false);
        let snapshot = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert_eq!(snapshot.turn, Some(1));
        assert_eq!(snapshot.baseline_bytes, Some(continuation.len() as u64));
        assert_eq!(
            repo.git(&["rev-parse", "HEAD^"]).unwrap().trim(),
            stopped_tip
        );
        let (log, view) = storage::materialize_pair_at(repo.root(), "HEAD").unwrap();
        assert_eq!(
            records(&transcript::unwrap_strict(&log).unwrap()),
            records(&continuation)
        );
        assert!(!view.contains("still in flight"));
        let caught_up = repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        settle(&running, vec![stopped.len()], false);
        assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap().trim(), caught_up);
        let finished = format!(
            "{running}{{\"type\":\"assistant\",\"message\":{{\"content\":\"done\",\"stop_reason\":\"end_turn\"}}}}\n{{\"type\":\"system\",\"subtype\":\"turn_duration\"}}\n"
        );
        let queued = "{\"type\":\"queue-operation\",\"operation\":\"enqueue\"}\n";
        let following = format!(
            "{finished}{queued}{{\"type\":\"user\",\"message\":{{\"content\":\"next prompt\"}}}}\n"
        );
        settle(&following, vec![stopped.len()], false);
        assert_eq!(repo.git(&["rev-parse", "HEAD^"]).unwrap().trim(), caught_up);
        assert_eq!(
            meta::read_at_ref(&repo, "HEAD").unwrap().baseline_bytes,
            Some(finished.len() as u64)
        );
        let finished_tip = repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        let next = format!(
            "{following}{{\"type\":\"assistant\",\"message\":{{\"content\":\"next done\",\"stop_reason\":\"end_turn\"}}}}\n{{\"type\":\"system\",\"subtype\":\"turn_duration\"}}\n"
        );
        settle(&next, vec![stopped.len()], false);
        assert_eq!(
            repo.git(&["rev-parse", "HEAD^"]).unwrap().trim(),
            finished_tip
        );
    }

    /// Each native completion of one user turn is dated by the events it covers. Dating every
    /// completion by the user turn's last event would give the first snapshot the second one's
    /// time, and a historical import would then author it an hour late.
    #[test]
    fn native_completions_of_one_user_turn_end_at_their_own_events() {
        use crate::adapter::Adapter as _;
        let region = concat!(
            "{\"type\":\"user\",\"timestamp\":\"2026-09-28T10:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"build it\"}}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2026-09-28T10:00:05Z\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"built\"}]}}\n",
            "{\"type\":\"system\",\"subtype\":\"turn_duration\"}\n",
            "{\"type\":\"assistant\",\"timestamp\":\"2026-09-28T11:00:00Z\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"continued\"}]}}\n",
            "{\"type\":\"system\",\"subtype\":\"turn_duration\"}\n",
        );
        let boundaries = crate::adapter::claude_code::completed_turn_boundaries(region);
        let mut ir = crate::adapter::claude_code::ClaudeCode
            .parse(region)
            .unwrap();
        annotate_completed_boundaries(region, &mut ir, &boundaries).unwrap();
        let chunks = completed_turn_chunks(region, &ir, &[], false, None);
        let at = |text: &str| {
            chrono::DateTime::parse_from_rfc3339(text)
                .unwrap()
                .timestamp()
        };
        assert_eq!(
            chunks
                .iter()
                .map(|chunk| (chunk.user_turn, chunk.ended_at))
                .collect::<Vec<_>>(),
            [
                (Some(1), Some(at("2026-09-28T10:00:05Z"))),
                (Some(1), Some(at("2026-09-28T11:00:00Z")))
            ]
        );
    }

    /// A real native carrier must resume to the same snapshots, prompts and absolute cuts as
    /// whole-input settlement. Reusing ordinals without the actual current prompt, or treating
    /// an invalid continuation as unchanged input, changes these observable results.
    #[test]
    fn native_source_replay_matches_whole_settlement() {
        use sha2::Digest as _;
        const CHILD: &str = "AGIT_TEST_NATIVE_SOURCE_REPLAY_CHILD";
        const COMPLETE: &str = "native source replay contract complete";
        if std::env::var_os(CHILD).is_none() {
            let isolated = tempfile::tempdir().unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "commands::commit::tests::native_source_replay_matches_whole_settlement",
                    "--nocapture",
                ])
                .env_clear();
            for key in ["PATH", "SystemRoot", "TEMP", "TMP"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            let output = command
                .env(CHILD, "1")
                .env("HOME", isolated.path())
                .env("USERPROFILE", isolated.path())
                .env("AGIT_HOME", isolated.path().join("agit"))
                .env("AGIT_HUB_URL", "https://hub.example.invalid")
                .env("AGIT_SKIP_SETUP", "1")
                .env("AGIT_TELEMETRY_DISABLED", "1")
                .env("CODEX_HOME", isolated.path().join("codex"))
                .env("CLAUDE_CONFIG_DIR", isolated.path().join("claude"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    if cfg!(windows) { "NUL" } else { "/dev/null" },
                )
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains(COMPLETE));
            return;
        }
        let id = "11111111-1111-1111-1111-111111111111";
        for runtime in ["codex", "claude-code"] {
            let (_directory, store) = store();
            let oracle_dir = tempfile::tempdir().unwrap();
            let oracle_store = Store::at(oracle_dir.path().join("store"));
            let (_repository, repo) = setup_repo();
            let path = if runtime == "codex" {
                std::path::PathBuf::from(std::env::var_os("CODEX_HOME").unwrap())
                    .join("sessions")
                    .join(format!("rollout-2026-01-01T00-00-00-{id}.jsonl"))
            } else {
                std::path::PathBuf::from(std::env::var_os("CLAUDE_CONFIG_DIR").unwrap())
                    .join("projects/fixture")
                    .join(format!("{id}.jsonl"))
            };
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let record = |value: serde_json::Value| format!("{value}\n");
            let prompt = |text: &str| {
                if runtime == "codex" {
                    codex_user(text)
                } else {
                    record(
                        serde_json::json!({"type":"user","sessionId":id,"cwd":"/repo/one","message":{"content":text}}),
                    )
                }
            };
            let reply = |text: &str| {
                if runtime == "codex" {
                    let mut value: serde_json::Value =
                        serde_json::from_str(&codex_asst(text)).unwrap();
                    if text.starts_with("older output") {
                        value["timestamp"] = "2025-12-31T00:00:00Z".into();
                    }
                    format!(
                        "{}{}",
                        record(value),
                        record(
                            serde_json::json!({"type":"event_msg","payload":{"type":"task_complete"}})
                        )
                    )
                } else {
                    let mut value = serde_json::json!({"type":"assistant","sessionId":id,"message":{"content":[{"type":"text","text":text}],"stop_reason":"end_turn"}});
                    if text.starts_with("older output") {
                        value["timestamp"] = "2025-12-31T00:00:00Z".into();
                    }
                    record(value)
                }
            };
            let header = if runtime == "codex" {
                format!("{}\n", META.replace("AB", id))
            } else {
                record(serde_json::json!({"type":"custom-title","customTitle":"A retained title"}))
            };
            let first = format!(
                "{header}{}{}{}{}",
                prompt("older request"),
                reply(&"older output ".repeat(8192)),
                prompt("current request"),
                reply("first phase")
            );
            std::fs::write(&path, &first).unwrap();
            let mut claim = Link::new(runtime, id, Some(Path::new("/repo/one")));
            claim.owner = Some("alice".into());
            claim.agent = Some("photo".into());
            claim.branch = Some("main".into());
            assert_eq!(
                settle_bytes(
                    &store,
                    &repo,
                    "alice/photo",
                    "main",
                    claim,
                    first.as_bytes(),
                    "alice",
                    opts(),
                    true,
                    true
                )
                .unwrap(),
                ExitCode::Ok
            );
            let base = repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned();
            repo.git(&["branch", "oracle", &base]).unwrap();
            let mut oracle_claim = link::get(&store, runtime, id).unwrap();
            oracle_claim.branch = Some("oracle".into());
            oracle_claim.native_checkpoint = None;
            oracle_claim.native_continuation = None;
            link::write(&oracle_store, &oracle_claim).unwrap();
            let compact = if runtime == "codex" {
                record(
                    serde_json::json!({"type":"compacted","timestamp":"2026-01-01T00:00:00Z","payload":{"replacement_history":[]}}),
                )
            } else {
                record(
                    serde_json::json!({"type":"system","subtype":"compact_boundary","timestamp":"2026-01-01T00:00:00Z"}),
                )
            };
            let second = format!(
                "{first}{}{compact}{}{}",
                reply("continued phase"),
                prompt("next request"),
                reply("done")
            );
            let active = format!("{second}{}", prompt("still running"));
            std::fs::write(&path, &active).unwrap();
            let claim = link::get(&store, runtime, id).unwrap();
            let prepared = continuation::Prepared::read(&claim, &repo, Some(&base))
                .expect("native source continuation");
            assert!(prepared.state.origin > 0);
            assert!(prepared.bytes.len() < active.len());
            assert!(prepared.proves(&StopReceipt {
                bytes: second.len(),
                sha256: hex::encode(sha2::Sha256::digest(second.as_bytes())),
            }));
            assert!(
                prepared
                    .bytes
                    .starts_with(&first.as_bytes()[prepared.state.origin as usize..])
            );
            let mut invalid = claim.clone();
            invalid.native_continuation.as_mut().unwrap().prompts_before += 1;
            assert!(continuation::Prepared::read(&invalid, &repo, Some(&base)).is_none());
            assert_eq!(invalid.read_bytes().unwrap(), active.as_bytes());
            let mut options = opts();
            options.historical = true;
            assert_eq!(
                settle_bytes_at(
                    &store,
                    &repo,
                    "alice/photo",
                    "main",
                    claim,
                    &prepared.bytes,
                    "alice",
                    options,
                    false,
                    true,
                    Some(base),
                    Some(&prepared)
                )
                .unwrap(),
                ExitCode::Ok
            );
            let mut options = opts();
            options.historical = true;
            assert_eq!(
                settle_bytes(
                    &oracle_store,
                    &repo,
                    "alice/photo",
                    "oracle",
                    oracle_claim,
                    &invalid.read_bytes().unwrap(),
                    "alice",
                    options,
                    false,
                    true
                )
                .unwrap(),
                ExitCode::Ok
            );
            for suffix in ["", "~1"] {
                let resumed = format!("refs/heads/main{suffix}");
                let whole = format!("refs/heads/oracle{suffix}");
                for format in ["%T", "%B", "%at"] {
                    assert_eq!(
                        repo.git(&["show", "-s", &format!("--format={format}"), &resumed])
                            .unwrap(),
                        repo.git(&["show", "-s", &format!("--format={format}"), &whole])
                            .unwrap()
                    );
                }
            }
            let current = link::get(&store, runtime, id).unwrap();
            assert_eq!(
                current.native_checkpoint.as_ref().unwrap().bytes,
                second.len() as u64
            );
            assert_eq!(
                current.native_checkpoint.as_ref().unwrap().sha256,
                link::get(&oracle_store, runtime, id)
                    .unwrap()
                    .native_checkpoint
                    .unwrap()
                    .sha256
            );
            let tip = repo.git(&["rev-parse", "refs/heads/main"]).unwrap();
            assert!(continuation::Prepared::read(&current, &repo, Some(tip.trim())).is_some());
            let rewritten = active.replacen("older output", "other output", 1);
            std::fs::write(&path, &rewritten).unwrap();
            assert!(continuation::Prepared::read(&current, &repo, Some(tip.trim())).is_none());
        }
        println!("{COMPLETE}");
    }

    /// Codex closes a native execution with `task_complete`, but only after its Stop hooks
    /// return; the Stop's receipt is what lets that execution settle at its own Stop. This pins
    /// that each execution lands exactly once and never in part: a settlement without a receipt
    /// leaves an execution that has no completion record in the runtime (no half turn), a
    /// receipt settles it under its user turn's ordinal, a goal continuation with no new prompt
    /// becomes a further commit of the same turn at its own Stop, and the `task_complete` written
    /// after a receipt never lands as a commit holding nothing else. A receipt is refused while
    /// a call made after the last completion has no output. A settlement that catches up on
    /// several executions lands one commit per user turn, so a commit per execution, or one
    /// commit spanning two prompts, fails it; supervised catch-up keeps each completion as its
    /// own commit. A resumed rollout keeps the same cut although its rendered prefix carries no
    /// completion records.
    #[test]
    fn native_completions_and_queued_stops_settle_each_execution_once_and_never_a_partial_turn() {
        let (_directory, store) = store();
        let (_repository, repo) = setup_repo();
        let end = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n";
        let first = format!("{META}\n{}{}{end}", codex_user("first"), codex_asst("done"));
        let active = format!("{first}{}{}", codex_user("second"), codex_asst("working"));
        let settle_with = |text: &str, completed_only, receipts: &[usize], fresh| {
            let mut options = opts();
            options.completed_only = completed_only;
            options.native_completions = receipts.to_vec();
            let claim = link::get(&store, "codex", "AB").unwrap_or_else(link);
            assert_eq!(
                settle_bytes(
                    &store,
                    &repo,
                    "alice/photo",
                    "main",
                    claim,
                    text.as_bytes(),
                    "alice",
                    options,
                    fresh,
                    true
                )
                .unwrap(),
                ExitCode::Ok
            );
        };
        let settle =
            |text: &str, completed_only, fresh| settle_with(text, completed_only, &[], fresh);
        // What the Stop hook passes: the receipt is refused or names the bytes the hook read.
        let stop = |text: &str| {
            let mut evidence = CodexStopEvidence::default();
            for line in text.split_inclusive('\n') {
                evidence.observe(line.as_bytes());
            }
            assert!(evidence.closed());
            let receipt = codex_stop_receipt(text.as_bytes()).expect("a finished execution");
            assert_eq!(receipt.bytes, text.len());
            let persisted = serde_json::to_vec(&receipt).unwrap();
            let receipt: StopReceipt = serde_json::from_slice(&persisted).unwrap();
            // A delayed worker uses the admitted execution even after the runtime starts another.
            let resumed = format!("{text}{end}{}", codex_asst("later unfinished execution"));
            let frozen = receipt.prefix(resumed.as_bytes()).unwrap();
            settle_with(
                std::str::from_utf8(frozen).unwrap(),
                false,
                &[receipt.bytes],
                false,
            );
            let rewritten = resumed.replacen("session_meta", "session_Meta", 1);
            assert!(receipt.prefix(rewritten.as_bytes()).is_err());
        };
        let head = || repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        settle(&active, true, true);
        let completed = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert_eq!(completed.turn, Some(1));
        assert_eq!(completed.baseline_bytes, Some(first.len() as u64));
        let first_tip = head();
        settle(&active, false, false);
        assert_eq!(
            head(),
            first_tip,
            "no completion and no receipt: nothing settles"
        );

        let calling = format!(
            "{active}{}",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"exec\",\"call_id\":\"open\",\"arguments\":\"{}\"}}\n"
        );
        assert!(codex_stop_receipt(calling.as_bytes()).is_none());
        let answered = format!(
            "{calling}{}{}",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"open\",\"output\":\"done\"}}\n",
            codex_asst("final reply")
        );
        stop(&answered);
        let answer = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert_eq!(answer.turn, Some(2));
        assert_eq!(answer.baseline_bytes, Some(answered.len() as u64));
        assert_eq!(repo.git(&["rev-parse", "HEAD^"]).unwrap().trim(), first_tip);
        let (_, view) = storage::materialize_pair_at(repo.root(), "HEAD").unwrap();
        assert!(view.contains("final reply"));
        let tip = head();
        let finished = format!("{answered}{end}");
        let mut queued = opts();
        queued.completed_only = true;
        assert_eq!(
            queued_completion_boundary("codex", finished.as_bytes(), &queued, 0).unwrap(),
            Some(answered.len())
        );
        let saved_claim = link::get(&store, "codex", "AB").unwrap();
        assert_eq!(
            queued_covered_tip(
                &saved_claim,
                Some(answered.len()),
                finished.as_bytes(),
                None,
                finished.len()
            ),
            Some(tip.as_str())
        );
        let rewritten = finished.replace("final reply", "other reply");
        assert!(
            queued_covered_tip(
                &saved_claim,
                Some(answered.len()),
                rewritten.as_bytes(),
                None,
                rewritten.len()
            )
            .is_none()
        );
        assert!(codex_stop_receipt(finished.as_bytes()).is_none());
        for completed_only in [false, true] {
            settle(&finished, completed_only, false);
            assert_eq!(head(), tip, "a lone task_complete is not a commit");
        }
        // Goal continuations complete without another user prompt opening a new ordinal.
        let continued = format!("{finished}{}", codex_asst("goal phase complete"));
        stop(&continued);
        let continuation = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert_eq!(continuation.turn, Some(2));
        assert_eq!(continuation.baseline_bytes, Some(continued.len() as u64));
        assert_eq!(repo.git(&["rev-parse", "HEAD^"]).unwrap().trim(), tip);
        let still_running = format!("{continued}{end}{}", codex_asst("next phase in progress"));
        let continued_tip = head();
        for completed_only in [false, true] {
            settle(&still_running, completed_only, false);
            assert_eq!(head(), continued_tip);
        }

        // Catching up on several Stops lands one commit per user turn: both phases of the goal
        // turn as one further part of it, the next prompt's turn as a commit of its own.
        let phase_a = format!("{still_running}{}{end}", codex_asst("phase A complete"));
        let phase_b = format!("{phase_a}{}{end}", codex_asst("phase B complete"));
        let bookkeeping = "{\"type\":\"turn_context\",\"payload\":{\"cwd\":\"/repo/one\",\"model\":\"fixture\"}}\n";
        let next_user = format!(
            "{phase_b}{bookkeeping}{}{}{end}",
            codex_user("third"),
            codex_asst("third complete")
        );
        let pending = format!("{next_user}{}", codex_asst("uncompleted continuation"));
        // Losing the acceleration checkpoint cannot fold settled parts into the catch-up or land
        // them again.
        let mut claim = link::get(&store, "codex", "AB").unwrap();
        claim.native_checkpoint = None;
        link::write(&store, &claim).unwrap();
        settle(&pending, false, false);
        assert_eq!(
            repo.git(&["rev-parse", "HEAD~2"]).unwrap().trim(),
            continued_tip
        );
        for (revision, boundary, ordinal) in
            [("HEAD~1", phase_b.len(), 2), ("HEAD", next_user.len(), 3)]
        {
            let metadata = meta::read_at_ref(&repo, revision).unwrap();
            assert_eq!(metadata.turn, Some(ordinal));
            assert_eq!(metadata.baseline_bytes, Some(boundary as u64));
            let (_, view) = storage::materialize_pair_at(repo.root(), revision).unwrap();
            assert!(view.contains("phase A complete"));
            assert!(view.contains("phase B complete"));
            assert_eq!(view.contains("third complete"), revision == "HEAD");
            assert_eq!(view.contains("turn_context"), revision == "HEAD");
            assert!(!view.contains("uncompleted continuation"));
        }
        // The settlement keeps the evidence it proved for its frozen tip once the branch moves
        // on, so a reader whose saved copy is that tip can still be served only what follows.
        let kept = link::get(&store, "codex", "AB").unwrap().settled_prefixes;
        assert_eq!(
            kept.first().map(|prefix| prefix.tip.as_str()),
            Some(continued_tip.as_str())
        );
        let caught_up = repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        // A checkpoint naming another tip never verifies. A settlement that lands nothing must
        // still leave the current tip's checkpoint, or every retry repeats the full comparison.
        let mut claim = link::get(&store, "codex", "AB").unwrap();
        let landed = claim.native_checkpoint.clone().unwrap();
        claim.native_checkpoint = Some(link::NativeCheckpoint {
            tip: "b".repeat(40),
            ..landed.clone()
        });
        link::write(&store, &claim).unwrap();
        settle(&pending, true, false);
        assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap().trim(), caught_up);
        let refreshed = link::get(&store, "codex", "AB")
            .unwrap()
            .native_checkpoint
            .unwrap();
        assert_eq!(refreshed.tip, caught_up);
        assert_eq!(refreshed.bytes, landed.bytes);
        assert_eq!(refreshed.sha256, landed.sha256);

        // Supervised catch-up keeps each native completion as its own commit, here after a
        // materialized resume that continues its retained user turn without another prompt.
        use sha2::Digest as _;
        let mut claim = link::get(&store, "codex", "AB").unwrap();
        claim.baseline_bytes = Some(next_user.len() as u64);
        claim.baseline_hash = Some(hex::encode(sha2::Sha256::digest(next_user.as_bytes())));
        claim.materialized_from = Some(caught_up.clone());
        link::write(&store, &claim).unwrap();
        let resumed_a = format!("{next_user}{}{end}", codex_asst("resumed phase A"));
        let resumed_b = format!("{resumed_a}{}{end}", codex_asst("resumed phase B"));
        let resumed_active = format!("{resumed_b}{}", codex_asst("resumed active phase"));
        settle(&resumed_active, true, false);
        assert_eq!(
            repo.git(&["rev-parse", "HEAD~2"]).unwrap().trim(),
            caught_up
        );
        for (revision, boundary) in [("HEAD~1", resumed_a.len()), ("HEAD", resumed_b.len())] {
            let metadata = meta::read_at_ref(&repo, revision).unwrap();
            assert_eq!(metadata.turn, Some(3));
            assert_eq!(metadata.baseline_bytes, Some(boundary as u64));
            let (_, view) = storage::materialize_pair_at(repo.root(), revision).unwrap();
            assert!(view.contains("third complete"));
            assert!(view.contains("resumed phase A"));
            assert_eq!(view.contains("resumed phase B"), revision == "HEAD");
            assert!(!view.contains("resumed active phase"));
        }
        let resumed_tip = repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        settle(&resumed_active, true, false);
        assert_eq!(
            repo.git(&["rev-parse", "HEAD"]).unwrap().trim(),
            resumed_tip
        );

        // After a settlement that ended at a completion record, the region past the baseline
        // holds none until the running execution completes; its `task_started` alone keeps an
        // answered execution out of a settlement without a receipt and out of a merge.
        let rested = format!("{resumed_active}{end}");
        settle(&rested, false, false);
        let rested_tip = head();
        let started = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n";
        let fourth = format!(
            "{rested}{started}{}{}",
            codex_user("fourth"),
            codex_asst("working on it")
        );
        assert!(has_in_flight_turn("codex", &fourth[rested.len()..]).unwrap());
        for completed_only in [false, true] {
            settle(&fourth, completed_only, false);
            assert_eq!(head(), rested_tip, "an answered execution settles in part");
        }
        let fourth_done = format!("{fourth}{end}");
        settle(&fourth_done, false, false);
        let done = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert_eq!(done.turn, Some(4));
        assert_eq!(done.baseline_bytes, Some(fourth_done.len() as u64));
        assert_eq!(
            repo.git(&["rev-parse", "HEAD^"]).unwrap().trim(),
            rested_tip
        );
    }

    #[test]
    fn explicit_files_and_turn_settlement_preserve_each_others_pending_work() {
        let (_d, store) = store();
        let (_h, repo) = setup_repo();
        let first = format!(
            "{META}\n{}{}",
            codex_user("make a report"),
            codex_asst("ready")
        );
        settle_bytes(
            &store,
            &repo,
            "alice/photo",
            "main",
            link(),
            first.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        let before = storage::materialize_pair_at(repo.root(), "HEAD").unwrap();
        std::fs::write(repo.root().join("report.md"), "staged report\n").unwrap();
        repo.git(&["add", "--", "report.md"]).unwrap();
        std::fs::write(repo.root().join("report.md"), "later draft\n").unwrap();
        std::fs::write(repo.root().join("untracked.md"), "not selected\n").unwrap();
        commit_staged_files(&repo, "alice/photo", "main", "publish report").unwrap();
        assert_eq!(repo.show("HEAD", "report.md").unwrap(), "staged report");
        assert!(repo.show("HEAD", "untracked.md").is_none());
        assert_eq!(
            std::fs::read_to_string(repo.root().join("report.md")).unwrap(),
            "later draft\n"
        );
        let after = storage::materialize_pair_at(repo.root(), "HEAD").unwrap();
        assert_eq!(after, before);
        let file_meta = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert_eq!(file_meta.kind, Kind::File);
        assert_eq!(file_meta.turn, Some(1));
        assert!(!file_meta.is_file_line());

        repo.git(&["add", "--", "report.md"]).unwrap();
        std::fs::write(repo.root().join("report.md"), "uncommitted final draft\n").unwrap();
        let second = format!(
            "{first}{}{}",
            codex_user("revise it"),
            codex_asst("revised")
        );
        settle_bytes(
            &store,
            &repo,
            "alice/photo",
            "main",
            link(),
            second.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap();
        assert_eq!(repo.show("HEAD", "report.md").unwrap(), "staged report");
        assert_eq!(
            repo.git_bytes_result(&["show", ":report.md"]).unwrap(),
            b"later draft\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.root().join("report.md")).unwrap(),
            "uncommitted final draft\n"
        );
        assert_eq!(meta::read_at_ref(&repo, "HEAD").unwrap().turn, Some(2));
        commit_staged_files(&repo, "alice/photo", "main", "publish revision").unwrap();
        assert_eq!(repo.show("HEAD", "report.md").unwrap(), "later draft");
        assert_eq!(meta::read_at_ref(&repo, "HEAD").unwrap().turn, Some(2));
    }

    fn setup_repo() -> (tempfile::TempDir, Repo) {
        let d = tempfile::tempdir().unwrap();
        let r = Repo::init(&d.path().join("agents/alice/photo")).unwrap();
        (d, r)
    }

    #[cfg(unix)]
    fn install_hook(repo: &Repo, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt as _;

        let path = file_commit_git_path(repo, &format!("hooks/{name}")).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    #[cfg(unix)]
    fn captured_index_bytes(state: &FileCommitState) -> Vec<u8> {
        match &state.index.body {
            FileSnapshotBody::Regular { bytes, .. } => bytes.clone(),
            _ => panic!("initialized repository must have a real index"),
        }
    }

    #[cfg(unix)]
    fn captured_index_bytes_or_missing(state: &FileCommitState) -> Option<Vec<u8>> {
        match &state.index.body {
            FileSnapshotBody::Missing => None,
            FileSnapshotBody::Regular { bytes, .. } => Some(bytes.clone()),
            FileSnapshotBody::NonRegular => panic!("git index must be regular or absent"),
        }
    }

    #[cfg(unix)]
    fn raw_commit_message(repo: &Repo, commit: &str) -> Vec<u8> {
        let object = repo
            .git_bytes_result(&["cat-file", "commit", commit])
            .unwrap();
        let body = object
            .windows(2)
            .position(|window| window == b"\n\n")
            .expect("commit object has a header terminator")
            + 2;
        object[body..].to_vec()
    }

    fn link() -> Link {
        let mut l = Link::new("codex", "AB", Some(Path::new("/repo/one")));
        l.agent = Some("photo".into());
        l.branch = Some("main".into());
        l
    }

    #[test]
    fn session_settlement_refuses_main_before_initializing_repo() {
        let (_d, s) = store();
        let repo_root = tempfile::tempdir().unwrap();
        let repo_dir = repo_root.path().join("agents/alice/photo");
        let code = settle(
            &s,
            &repo_dir,
            "alice/photo",
            "main",
            link(),
            "alice",
            opts(),
        )
        .unwrap();
        assert_eq!(code, ExitCode::Precondition);
        assert!(
            !repo_dir.exists(),
            "a refused session must not initialize a repo"
        );
    }

    /// A resolved claim cannot advance history after its persisted metadata becomes unreadable.
    #[test]
    fn settlement_preserves_a_missing_or_unreadable_resolved_link() {
        const CHILD: &str = "AGIT_TEST_SETTLEMENT_FINAL_LINK_CHILD";
        const COMPLETE: &str = "settlement final-link controls completed";
        if std::env::var_os(CHILD).is_none() {
            let isolated = tempfile::tempdir().unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "commands::commit::tests::settlement_preserves_a_missing_or_unreadable_resolved_link",
                    "--nocapture",
                ])
                .env_clear();
            for key in ["PATH", "SystemRoot", "TEMP", "TMP"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            let output = command
                .env(CHILD, "1")
                .env("HOME", isolated.path())
                .env("USERPROFILE", isolated.path())
                .env("AGIT_HOME", isolated.path().join("agit"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    if cfg!(windows) { "NUL" } else { "/dev/null" },
                )
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains(COMPLETE));
            return;
        }
        for malformed in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let store = Store::at(root.path().join("store"));
            let repo_dir = root.path().join("repo");
            std::fs::create_dir(&repo_dir).unwrap();
            run_code_git(&repo_dir, &["init", "-b", "work"]);
            let carriers = [
                (meta::LOG_FILE, b"retained LOG evidence\n".as_slice()),
                (meta::VIEW_FILE, b"retained VIEW evidence\n".as_slice()),
            ];
            for (path, bytes) in carriers {
                std::fs::write(repo_dir.join(path), bytes).unwrap();
            }
            run_code_git(&repo_dir, &["add", "."]);
            run_code_git(
                &repo_dir,
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-m",
                    "fixture: preserve settlement carriers",
                ],
            );
            let before_refs = run_code_git(&repo_dir, &["show-ref"]);
            let before_tree = run_code_git(&repo_dir, &["rev-parse", "HEAD^{tree}"]);
            let mut claim = Link::new("fixture-runtime", "AB", Some(&repo_dir));
            claim.owner = Some("alice".into());
            claim.agent = Some("photo".into());
            claim.branch = Some("work".into());
            let path = link::write(&store, &claim).unwrap();
            let evidence = b"{\"superseded_by\":\"replacement\",";
            if malformed {
                std::fs::write(&path, evidence).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
            for quiet in [false, true] {
                let mut options = opts();
                options.quiet = quiet;
                let outcome = settle(
                    &store,
                    &repo_dir,
                    "alice/photo",
                    "work",
                    claim.clone(),
                    "alice",
                    options,
                )
                .unwrap();
                assert_eq!(
                    outcome,
                    if quiet {
                        ExitCode::Ok
                    } else {
                        ExitCode::Policy
                    }
                );
                if malformed {
                    assert_eq!(std::fs::read(&path).unwrap(), evidence);
                } else {
                    assert!(!path.exists());
                }
                assert_eq!(run_code_git(&repo_dir, &["show-ref"]), before_refs);
                assert_eq!(
                    run_code_git(&repo_dir, &["rev-parse", "HEAD^{tree}"]),
                    before_tree
                );
                for (path, bytes) in carriers {
                    assert_eq!(std::fs::read(repo_dir.join(path)).unwrap(), bytes);
                }
            }
        }
        println!("{COMPLETE}");
    }

    /// A destination change waits until the claimed branch publishes its pending transcript.
    /// The lock probe makes an early guard release fail even if the import thread is delayed.
    #[test]
    fn settlement_publishes_before_concurrent_import_reroutes_the_session() {
        use std::sync::mpsc;
        use std::time::Duration;

        const CHILD: &str = "AGIT_TEST_SETTLEMENT_REROUTE";
        let Some(root) = std::env::var_os(CHILD).map(std::path::PathBuf::from) else {
            let isolated = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "commands::commit::tests::settlement_publishes_before_concurrent_import_reroutes_the_session",
                    "--nocapture",
                ])
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env(CHILD, isolated.path())
                .env("HOME", isolated.path().join("home"))
                .env("AGIT_HOME", isolated.path().join("agit"))
                .env("AGIT_SECRETS_KEYSTORE", "file")
                .env("AGIT_HUB_URL", "http://127.0.0.1:1")
                .env("AGIT_YES", "1")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "isolated concurrency test failed:\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };

        let store = Store::open_or_init().unwrap();
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let runtime_id = "aaaaaaaa-0000-4000-8000-000000000083";
        let transcript_dir = root
            .join("home/.claude/projects")
            .join(crate::adapter::claude_code::slug_for(&workspace));
        std::fs::create_dir_all(&transcript_dir).unwrap();
        let transcript_path = transcript_dir.join(format!("{runtime_id}.jsonl"));
        let transcript = [
            serde_json::json!({"type": "user", "uuid": "user", "sessionId": runtime_id,
                "cwd": workspace, "message": {"role": "user", "content": "pending transcript"}}),
            serde_json::json!({"type": "assistant", "uuid": "assistant", "parentUuid": "user",
                "sessionId": runtime_id, "message": {"role": "assistant", "content": "settled answer"}}),
        ]
        .into_iter()
        .map(|event| format!("{event}\n"))
        .collect::<String>();
        std::fs::write(transcript_path, &transcript).unwrap();

        let hub = "http://127.0.0.1:1";
        credentials::save_at(
            &root.join("agit/credentials").join(format!(
                "{}.json",
                crate::infra::config::hub_host_key(hub).unwrap()
            )),
            &credentials::HubCredential {
                account_id: None,
                username: "alice".into(),
                email: None,
                hub: Some(hub.into()),
                access_token: "test-token".into(),
                access_expires_at: "2099-01-01T00:00:00Z".into(),
                refresh_token: "test-refresh".into(),
                refresh_expires_at: "2099-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
        let repo_dir = crate::infra::config::repo_dir("alice", "photo").unwrap();
        let mut lk = Link::new("claude-code", runtime_id, Some(&workspace));
        link::write(&store, &lk).unwrap();
        let placed = super::super::import::place_legacy_commit_branch(
            &mut lk,
            &store,
            "photo",
            "alice",
            "alice",
            &repo_dir,
            "work".into(),
        )
        .unwrap();
        assert!(matches!(placed, super::super::import::Placed::Ready(_)));
        let repo = Repo::open(&repo_dir).unwrap();
        let before = repo.git(&["rev-parse", "refs/heads/work"]).unwrap();
        let (paused_tx, paused_rx) = mpsc::channel();
        let (probe_tx, probe_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let importer_store = store.clone();
        let importer_repo = repo_dir.clone();
        let importer_before = before.clone();
        let importer = std::thread::spawn(move || {
            paused_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            let probe = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(
                    link::link_path(&importer_store, "claude-code", runtime_id)
                        .with_extension("json.lock"),
                )
                .unwrap();
            let probe_result = fs2::FileExt::try_lock_exclusive(&probe);
            let blocked = probe_result
                .as_ref()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock);
            drop(probe);
            probe_tx.send(blocked).unwrap();
            let outcome = super::super::import::run(super::super::import::Args {
                session: Some(runtime_id.into()),
                bundle: None,
                name: Some("other".into()),
                from: Some("claude-code".into()),
                link_only: false,
                repo: None,
                branch: Some("work".into()),
                onto: None,
                propose_lineage: false,
                independent: true,
                max_executions: None,
                privacy: false,
                milestone: None,
                milestone_turn: None,
                project_capture: false,
            });
            let repo = Repo::open(&importer_repo).unwrap();
            assert_ne!(
                repo.git(&["rev-parse", "refs/heads/work"]).unwrap(),
                importer_before
            );
            assert!(
                storage::materialize_at(repo.root(), "refs/heads/work", meta::LOG_FILE)
                    .unwrap()
                    .contains("pending transcript")
            );
            let _ = finished_tx.send(());
            outcome
        });
        let frozen = before.clone();
        interleave_next_publication(move |repo, branch| {
            assert_eq!(
                repo.git(&["rev-parse", &format!("refs/heads/{branch}")])
                    .unwrap(),
                frozen
            );
            paused_tx.send(()).unwrap();
            assert!(
                probe_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
                "the session claim must stay locked until branch publication"
            );
            assert!(
                matches!(finished_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
                "import must wait while the claimed branch is unpublished"
            );
        });
        let outcome = settle(
            &store,
            &repo_dir,
            "alice/photo",
            "work",
            lk,
            "alice",
            opts(),
        );
        assert_eq!(outcome.unwrap(), ExitCode::Ok);
        assert_eq!(importer.join().unwrap().unwrap(), ExitCode::Ok);
        let current = link::get(&store, "claude-code", runtime_id).unwrap();
        assert!(link::claims_branch(&current, "alice", "other", "work"));
        assert_ne!(repo.git(&["rev-parse", "refs/heads/work"]).unwrap(), before);
    }

    fn run_code_git(cwd: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(crate::domain::meta::GIT_SAFE)
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[test]
    fn a_repository_owned_filter_skips_only_the_code_side_commit() {
        let d = tempfile::tempdir().unwrap();
        run_code_git(d.path(), &["init"]);
        run_code_git(d.path(), &["config", "user.name", "Test"]);
        run_code_git(d.path(), &["config", "user.email", "test@example.com"]);
        run_code_git(
            d.path(),
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/code.git",
            ],
        );
        std::fs::write(d.path().join("seed.txt"), "seed\n").unwrap();
        run_code_git(d.path(), &["add", "seed.txt"]);
        run_code_git(d.path(), &["commit", "-m", "seed"]);
        let before = run_code_git(d.path(), &["rev-parse", "HEAD"]);

        // The agent can write the repository config in a permissive session, then rely on an
        // unattended settlement to execute it. Detection must happen before status/add touch the
        // worktree, but it must degrade only the optional code-side commit.
        run_code_git(
            d.path(),
            &["config", "filter.agent-controlled.clean", "false"],
        );
        std::fs::write(d.path().join("work.txt"), "uncommitted\n").unwrap();

        assert_eq!(
            meta::configured_clean_filters(d.path()).as_deref(),
            Some("agent-controlled")
        );
        assert!(matches!(
            code_commit(d.path().to_str().unwrap(), "test").unwrap(),
            CodeCommit::Skipped
        ));
        assert_eq!(run_code_git(d.path(), &["rev-parse", "HEAD"]), before);
        assert!(d.path().join("work.txt").exists());
    }

    /// A change `git add -u` cannot stage (inside a submodule's own worktree) leaves the parent
    /// dirty with an empty index: the code side makes no commit, and the anchor is partial, also
    /// when the user's config tells `git status` to ignore that submodule's dirt. An
    /// implementation that calls every successful pass exact would anchor a HEAD that lacks it.
    /// A clean filter the submodule configures skips the automatic commit like the parent's own
    /// and is never run: `git add` and `git status` in the parent run it inside the submodule.
    /// It is found from a subdirectory too, where `ls-files` alone lists nothing outside it.
    #[test]
    fn a_change_the_code_commit_cannot_stage_leaves_a_partial_anchor() {
        let d = tempfile::tempdir().unwrap();
        let (sub, parent) = (d.path().join("sub"), d.path().join("parent"));
        for dir in [&sub, &parent] {
            std::fs::create_dir(dir).unwrap();
            run_code_git(dir, &["init", "-q"]);
            run_code_git(dir, &["config", "user.name", "Test"]);
            run_code_git(dir, &["config", "user.email", "test@example.com"]);
            std::fs::write(dir.join("seed.txt"), "seed\n").unwrap();
            run_code_git(dir, &["add", "seed.txt"]);
            run_code_git(dir, &["commit", "-q", "-m", "seed"]);
        }
        run_code_git(
            &parent,
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/code.git",
            ],
        );
        run_code_git(
            &parent,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                sub.to_str().unwrap(),
                "sub",
            ],
        );
        run_code_git(&parent, &["commit", "-q", "-m", "add submodule"]);
        run_code_git(&parent, &["config", "submodule.sub.ignore", "dirty"]);
        let before = run_code_git(&parent, &["rev-parse", "HEAD"]);
        std::fs::write(parent.join("sub/seed.txt"), "changed\n").unwrap();

        assert!(matches!(
            code_commit(parent.to_str().unwrap(), "test").unwrap(),
            CodeCommit::Anchored(_, Completeness::Partial)
        ));
        assert_eq!(run_code_git(&parent, &["rev-parse", "HEAD"]), before);

        let marker = d.path().join("filter-ran");
        let checkout = parent.join("sub");
        run_code_git(
            &checkout,
            &[
                "config",
                "filter.probe.clean",
                &format!("touch {} && cat", marker.display()),
            ],
        );
        std::fs::write(checkout.join(".gitattributes"), "seed.txt filter=probe\n").unwrap();
        // Same size as the committed content, so only re-hashing (through the filter) can tell.
        std::fs::write(checkout.join("seed.txt"), "SEED\n").unwrap();
        std::fs::create_dir(parent.join("nested")).unwrap();
        for dir in [parent.clone(), parent.join("nested")] {
            assert_eq!(
                meta::configured_clean_filters(&dir).as_deref(),
                Some("probe in sub")
            );
        }
        assert!(matches!(
            code_commit(parent.to_str().unwrap(), "test").unwrap(),
            CodeCommit::Skipped
        ));
        assert!(meta::cwd_state_of(&parent).is_some());
        assert!(!marker.exists(), "a submodule's clean filter ran");
    }

    #[test]
    fn a_non_git_cwd_skips_only_the_optional_code_side_commit() {
        let d = tempfile::tempdir().unwrap();
        assert!(matches!(
            code_commit(d.path().to_str().unwrap(), "test").unwrap(),
            CodeCommit::Skipped
        ));
    }

    #[test]
    fn unknown_cwd_state_is_conservatively_partial() {
        let state = meta::CwdState {
            origin: None,
            head: None,
            branch: None,
            worktree: meta::WorktreeStatus::Unknown,
            staged: 0,
            unstaged: 0,
            untracked: 0,
            conflicted: 0,
            status_digest: None,
        };
        assert!(cwd_state_is_dirty(Some(&state)));
        assert!(!cwd_state_is_dirty(None));
        assert!(!cwd_state_is_dirty(Some(&meta::CwdState {
            worktree: meta::WorktreeStatus::Clean,
            ..state
        })));
    }

    #[test]
    fn optional_settlement_tip_requires_the_exact_branch_ref() {
        let (_d, repo) = setup_repo();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        std::fs::write(repo.root().join("seed.txt"), "seed\n").unwrap();
        repo.add_all().unwrap();
        repo.commit("seed").unwrap();
        repo.git(&["branch", "-m", "seed"]).unwrap();
        repo.git(&["branch", "main/child"]).unwrap();

        assert_eq!(
            optional_branch_commit(&repo, "refs/heads/main").unwrap(),
            None,
            "a child ref must not make its absent parent branch look born"
        );
        assert_eq!(
            optional_branch_commit(&repo, "refs/heads/main/child").unwrap(),
            Some(repo.git(&["rev-parse", "refs/heads/main/child"]).unwrap())
        );
    }

    #[test]
    fn optional_settlement_tip_propagates_a_corrupt_ref() {
        let (_d, repo) = setup_repo();
        let refs = repo.root().join(".git/refs/heads");
        std::fs::create_dir_all(&refs).unwrap();
        std::fs::write(refs.join("main"), "not-an-object-id\n").unwrap();

        let error = optional_branch_commit(&repo, "refs/heads/main").unwrap_err();
        assert!(error.to_string().contains("for-each-ref"), "{error:#}");
    }

    /// Two complete turns of conversation → two turn commits, each message the first line of
    /// that turn's user prompt, with turn ordinals one and two.
    #[test]
    fn settles_one_commit_per_turn() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let text = format!(
            "{META}\n{}{}{}{}",
            codex_user("fix the refund path"),
            codex_asst("ok, reading the code first"),
            codex_user("add one more test"),
            codex_asst("test added")
        );
        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            text.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(code, ExitCode::Ok);
        assert_eq!(repo.commit_count(), 2, "one turn is one commit");
        let subjects = repo.git(&["log", "--format=%s", "--reverse"]).unwrap();
        let lines: Vec<&str> = subjects.lines().collect();
        assert_eq!(
            lines[0], "fix the refund path",
            "the commit message is that turn's first prompt line"
        );
        assert_eq!(lines[1], "add one more test");
        // the turn ordinal goes into meta
        let snap = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert_eq!(snap.turn, Some(2));
        assert_eq!(snap.kind, Kind::Turn);
        // An intermediate commit's transcript stops at the first turn.
        let first = repo.git(&["rev-parse", "HEAD~1"]).unwrap();
        let t1 = repo.show(first.trim(), meta::LOG_FILE).unwrap();
        assert!(
            !t1.contains("add one more test"),
            "the first commit does not contain the second turn"
        );
    }

    /// Only the last turn of a settlement is anchored to the workspace it was settled from;
    /// every earlier turn in the same batch gets `Unknown`. An implementation that stamps
    /// today's sha as `Exact` on all of them claims a code state those turns never saw.
    #[test]
    fn only_the_last_settled_turn_claims_an_exact_code_anchor() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let code = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(code.path())
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@x")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@x")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&[
            "remote",
            "add",
            "origin",
            "https://example.invalid/code.git",
        ]);
        git(&["commit", "-q", "--allow-empty", "-m", "root"]);
        let mut lk = Link::new("codex", "AB", Some(code.path()));
        lk.agent = Some("photo".into());
        lk.branch = Some("main".into());
        let text = format!(
            "{META}\n{}{}{}{}",
            codex_user("fix the refund path"),
            codex_asst("ok, reading the code first"),
            codex_user("add one more test"),
            codex_asst("test added")
        );
        let code_head = run_code_git(code.path(), &["rev-parse", "HEAD"]);
        let changed_code = code.path().to_owned();
        SETTLEMENT_PREPARED_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                std::fs::write(changed_code.join("next-turn.txt"), "next turn").unwrap();
                run_code_git(
                    &changed_code,
                    &[
                        "-c",
                        "user.name=t",
                        "-c",
                        "user.email=t@x",
                        "commit",
                        "--allow-empty",
                        "-m",
                        "next turn",
                    ],
                );
            }));
        });
        let exit = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            lk,
            text.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(exit, ExitCode::Ok);
        assert_eq!(repo.commit_count(), 2);
        let last = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert!(last.code.is_some());
        assert_eq!(last.completeness, Some(Completeness::Exact));
        let state = last.cwd_state.as_ref().expect("cwd state is captured");
        assert_ne!(code_head, run_code_git(code.path(), &["rev-parse", "HEAD"]));
        assert_eq!(
            state.origin.as_deref(),
            Some("https://example.invalid/code.git")
        );
        assert_eq!(state.head.as_deref(), Some(code_head.as_str()));
        assert_eq!(state.worktree, meta::WorktreeStatus::Clean);
        assert_eq!(
            (
                state.staged,
                state.unstaged,
                state.untracked,
                state.conflicted
            ),
            (0, 0, 0, 0)
        );
        let first = meta::read_at_ref(&repo, "HEAD~1").unwrap();
        assert!(first.code.is_some());
        assert_eq!(first.completeness, Some(Completeness::Unknown));
        assert!(first.cwd_state.is_none());
    }

    /// Two first writers can both freeze the same genuinely absent branch ref. The loser must
    /// publish with an expected-absent CAS, not fall back to `git commit` after the winner has made
    /// mutable HEAD exist: otherwise the same logical "turn 1" becomes a child turn on that root.
    #[test]
    fn concurrent_first_settlements_publish_exactly_one_parentless_root() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        std::fs::write(repo.root().join("memory.md"), "staged layer\n").unwrap();
        repo.git(&["add", "--", "memory.md"]).unwrap();
        std::fs::write(repo.root().join("memory.md"), "worktree layer\n").unwrap();
        std::fs::write(repo.root().join(".gitignore"), "ignored-staged.txt\n").unwrap();
        std::fs::write(
            repo.root().join("ignored-staged.txt"),
            "staged ignored layer\n",
        )
        .unwrap();
        repo.git(&["add", "--", ".gitignore"]).unwrap();
        repo.git(&["add", "-f", "--", "ignored-staged.txt"])
            .unwrap();
        std::fs::write(
            repo.root().join("ignored-staged.txt"),
            "worktree ignored layer\n",
        )
        .unwrap();
        std::fs::write(
            repo.root().join(meta::ATTRS_FILE),
            "*.user-defined binary\n",
        )
        .unwrap();

        let stale = format!(
            "{META}\n{}{}",
            codex_user("stale first turn"),
            codex_asst("must not be published")
        );
        let winner = format!(
            "{META}\n{}{}",
            codex_user("winning first turn"),
            codex_asst("only this root is published")
        );
        let winner_store = s.clone();
        let winner_head = std::rc::Rc::new(std::cell::RefCell::new(None));
        let winner_head_from_hook = winner_head.clone();
        interleave_next_settlement(move |repo, branch| {
            let code = settle_bytes(
                &winner_store,
                repo,
                "alice/photo",
                branch,
                link(),
                winner.as_bytes(),
                "alice",
                opts(),
                true,
                false,
            )
            .unwrap();
            assert_eq!(code, ExitCode::Ok);
            *winner_head_from_hook.borrow_mut() = Some(repo.git(&["rev-parse", "HEAD"]).unwrap());
        });

        let error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            stale.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("already exists") || message.contains("cannot lock ref"),
            "{message}"
        );

        let winner_head = winner_head
            .borrow()
            .clone()
            .expect("the interleaved first writer published");
        assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap(), winner_head);
        assert_eq!(repo.git(&["rev-list", "--count", "HEAD"]).unwrap(), "1");
        assert_eq!(
            repo.git(&["rev-list", "--parents", "-n", "1", "HEAD"])
                .unwrap()
                .split_ascii_whitespace()
                .count(),
            1,
            "the winning first turn must be a parentless root"
        );
        assert_eq!(
            repo.git(&["show", "-s", "--format=%s", "HEAD"]).unwrap(),
            "winning first turn"
        );
        let committed_log = storage::materialize_at(repo.root(), "HEAD", meta::LOG_FILE).unwrap();
        assert!(committed_log.contains("winning first turn"));
        assert!(!committed_log.contains("stale first turn"));
        assert_eq!(
            storage::materialize_worktree(repo.root(), meta::LOG_FILE).unwrap(),
            committed_log,
            "the stale proposal must not alter the winning managed checkout"
        );
        assert_eq!(
            repo.show("HEAD", "memory.md").unwrap(),
            "worktree layer",
            "root settlement keeps the historical git-add -A worktree-wins semantics"
        );
        assert_eq!(
            repo.show("HEAD", "ignored-staged.txt").unwrap(),
            "worktree ignored layer",
            "a force-added ignored path remains tracked when the temporary index is refreshed"
        );
        assert!(
            repo.show("HEAD", meta::ATTRS_FILE)
                .unwrap()
                .contains("*.user-defined binary"),
            "canonical storage attributes must preserve user rules"
        );
        assert_eq!(
            repo.git(&["write-tree"]).unwrap(),
            repo.git(&["rev-parse", "HEAD^{tree}"]).unwrap(),
            "only the CAS winner may align the real index"
        );
        assert!(
            repo.git(&["status", "--porcelain"]).unwrap().is_empty(),
            "the stale first writer must leave the winner's checkout clean"
        );
    }

    /// A concurrent settler can advance the branch after this process has read the committed
    /// prefix. The stale process must keep the original tip as both its parent and CAS expectation;
    /// otherwise it can parent the already-consumed runtime turn onto the new tip a second time.
    #[test]
    fn concurrent_tip_advance_after_snapshot_cannot_repeat_runtime_turn() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let first = format!("{META}\n{}{}", codex_user("turn one"), codex_asst("got it"));
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            first.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        let old = repo.git(&["rev-parse", "HEAD"]).unwrap();

        let full = format!("{first}{}{}", codex_user("turn two"), codex_asst("done"));
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            full.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap();
        let concurrent = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let concurrent_log = storage::materialize_at(repo.root(), &concurrent, meta::LOG_FILE)
            .expect("concurrent settlement must be readable");
        assert!(concurrent_log.contains("turn two"));

        // Recreate the stale reader's starting point while retaining the already-built concurrent
        // result. The failpoint below lands that result after settle_bytes freezes `old` and reads
        // its baseline, exactly where the historical race occurred.
        crate::commands::plumbing::update_branch_cas_and_refresh(
            &repo,
            "main",
            &old,
            &concurrent,
            false,
        )
        .unwrap();
        assert!(
            !storage::materialize_at(repo.root(), "HEAD", meta::LOG_FILE)
                .unwrap()
                .contains("turn two")
        );

        let link_path = link::link_path(&s, "codex", "AB");
        let link_before = std::fs::read(&link_path).unwrap();
        let old_for_hook = old.clone();
        let concurrent_for_hook = concurrent.clone();
        interleave_next_settlement(move |repo, branch| {
            crate::commands::plumbing::update_branch_cas_and_refresh(
                repo,
                branch,
                &concurrent_for_hook,
                &old_for_hook,
                false,
            )
            .unwrap();
        });

        let error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            full.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("expected"), "{error:#}");

        assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap(), concurrent);
        assert_eq!(
            storage::materialize_at(repo.root(), "HEAD", meta::LOG_FILE).unwrap(),
            concurrent_log,
            "the failed stale settlement must not alter the winning checkout"
        );
        assert_eq!(
            repo.git(&["rev-list", "--count", "HEAD"]).unwrap(),
            "2",
            "the second runtime turn must remain reachable exactly once"
        );
        assert_eq!(
            repo.git(&["log", "--format=%s", "--grep=^turn two$", "HEAD"])
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_eq!(std::fs::read(&link_path).unwrap(), link_before);
        assert!(
            repo.git(&["status", "--porcelain"]).unwrap().is_empty(),
            "a rejected stale settlement must leave index and worktree clean"
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_commit_treats_dev_null_hooks_path_as_disabled() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        init_main_file_line(&repo);
        repo.git(&["config", "core.hooksPath", "/dev/null"])
            .unwrap();
        std::fs::write(
            repo.root().join("memory.md"),
            "hooks deliberately disabled\n",
        )
        .unwrap();

        let mut options = opts();
        options.message = Some("commit without hooks".into());
        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            options,
            false,
            false,
        )
        .unwrap();

        assert_eq!(code, ExitCode::Ok);
        assert_eq!(
            repo.show("HEAD", "memory.md").unwrap(),
            "hooks deliberately disabled"
        );
        assert!(repo.git(&["status", "--porcelain"]).unwrap().is_empty());
    }

    #[test]
    fn file_commit_git_version_parser_accepts_supported_vendor_formats() {
        assert_eq!(
            parse_file_commit_git_version(b"git version 2.28.0\n").unwrap(),
            FileCommitGitVersion {
                major: 2,
                minor: 28,
            }
        );
        assert_eq!(
            parse_file_commit_git_version(b"git version 2.47.1.windows.1\n").unwrap(),
            FileCommitGitVersion {
                major: 2,
                minor: 47,
            }
        );
        assert_eq!(
            parse_file_commit_git_version(b"git version 2.39.5 (Apple Git-154)\n").unwrap(),
            FileCommitGitVersion {
                major: 2,
                minor: 39,
            }
        );
        assert!(parse_file_commit_git_version(b"git version unknown\n").is_err());
    }

    #[test]
    fn file_commit_comment_alias_respects_git_version_and_config_order() {
        let old = FileCommitGitVersion {
            major: 2,
            minor: 44,
        };
        let modern = FileCommitGitVersion::COMMENT_STRING_ALIAS;

        assert!(
            auto_comment_char_from_config(old, b"core.commentchar\nAuTo\0").unwrap(),
            "core.commentChar=auto predates the alias"
        );
        assert!(
            !auto_comment_char_from_config(old, b"core.commentstring\nauto\0").unwrap(),
            "Git before 2.45 ignores core.commentString"
        );
        assert!(
            auto_comment_char_from_config(old, b"core.commentchar\nauto\0core.commentstring\n#\0",)
                .unwrap(),
            "an ignored new alias cannot override the old key"
        );
        assert!(
            auto_comment_char_from_config(
                modern,
                b"core.commentchar\n#\0core.commentstring\nauto\0",
            )
            .unwrap(),
            "the later alias wins on Git 2.45 and newer"
        );
        assert!(
            !auto_comment_char_from_config(
                modern,
                b"core.commentstring\nauto\0core.commentchar\n;\0",
            )
            .unwrap(),
            "the legacy spelling can still override the new alias when it appears later"
        );
        assert!(!auto_comment_char_from_config(modern, b"").unwrap());
        assert!(auto_comment_char_from_config(modern, b"core.commentchar\nauto").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn file_commit_respects_git_cleanup_configuration() {
        let raw = "hook subject   \n\n\n# hash comment   \n; semicolon comment   \nbody   \n# ------------------------ >8 ------------------------\ncut body   \n\n\n";
        let whitespace = "hook subject\n\n# hash comment\n; semicolon comment\nbody\n# ------------------------ >8 ------------------------\ncut body\n";
        let strip_hash = "hook subject\n\n; semicolon comment\nbody\ncut body\n";
        let strip_semicolon = "hook subject\n\n# hash comment\nbody\n# ------------------------ >8 ------------------------\ncut body\n";
        for (case, cleanup, comment_char, hook_message, expected) in [
            ("default", "default", "#", raw, whitespace),
            ("whitespace", "whitespace", "#", raw, whitespace),
            // `-m` never opens an editor, so Git does not apply the scissors cut line.
            ("scissors", "scissors", "#", raw, whitespace),
            ("strip", "strip", "#", raw, strip_hash),
            ("strip custom comment", "strip", ";", raw, strip_semicolon),
            ("verbatim", "verbatim", "#", raw, raw),
            // Native Git accepts non-empty whitespace when cleanup is explicitly verbatim.
            ("verbatim whitespace", "verbatim", "#", "   \n\n", "   \n\n"),
        ] {
            let (_d, s) = store();
            let (_h, repo) = setup_repo();
            init_main_file_line(&repo);
            repo.git(&["config", "commit.cleanup", cleanup]).unwrap();
            repo.git(&["config", "core.commentChar", comment_char])
                .unwrap();
            std::fs::write(repo.root().join("memory.md"), format!("{case}\n")).unwrap();
            install_hook(
                &repo,
                "commit-msg",
                &format!("printf '%s' '{hook_message}' > \"$1\""),
            );

            let mut options = opts();
            options.message = Some(format!("original {case}"));
            let code = settle_bytes(
                &s,
                &repo,
                "alice/photo",
                "main",
                link(),
                b"",
                "alice",
                options,
                false,
                false,
            )
            .unwrap();

            assert_eq!(code, ExitCode::Ok, "{case}");
            assert_eq!(
                raw_commit_message(&repo, "HEAD"),
                expected.as_bytes(),
                "{case} message bytes differ from native git commit cleanup"
            );
            assert!(
                repo.git(&["status", "--porcelain"]).unwrap().is_empty(),
                "{case} left the checkout dirty"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn file_commit_auto_comment_char_preserves_hash_lines_added_by_real_hook() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        init_main_file_line(&repo);
        repo.git(&["config", "commit.cleanup", "strip"]).unwrap();
        repo.git(&["config", "core.commentChar", "auto"]).unwrap();
        std::fs::write(repo.root().join("memory.md"), "auto comment char\n").unwrap();
        install_hook(
            &repo,
            "commit-msg",
            r#"printf '# hash line
; selected auto comment
body
' > "$1""#,
        );

        let mut options = opts();
        // Git sees this initial hash-prefixed line before hooks and therefore selects `;`, the
        // first available character in its `#;@!$%^&|:` candidate order.
        options.message = Some("# initial hash line".into());
        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            options,
            false,
            false,
        )
        .unwrap();

        assert_eq!(code, ExitCode::Ok);
        assert_eq!(
            raw_commit_message(&repo, "HEAD"),
            b"# hash line\nbody\n",
            "auto cleanup must preserve the hook's hash-authored content"
        );
        assert!(repo.git(&["status", "--porcelain"]).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn file_commit_comment_string_auto_preserves_hash_lines_added_by_real_hook() {
        if file_commit_git_version().unwrap() < FileCommitGitVersion::COMMENT_STRING_ALIAS {
            return;
        }

        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        init_main_file_line(&repo);
        repo.git(&["config", "commit.cleanup", "strip"]).unwrap();
        repo.git(&["config", "core.commentString", "auto"]).unwrap();
        std::fs::write(repo.root().join("memory.md"), "auto comment string\n").unwrap();
        install_hook(
            &repo,
            "commit-msg",
            r#"printf '# hash line
; selected auto comment
body
' > "$1""#,
        );

        let mut options = opts();
        options.message = Some("# initial hash line".into());
        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            options,
            false,
            false,
        )
        .unwrap();

        assert_eq!(code, ExitCode::Ok);
        assert_eq!(raw_commit_message(&repo, "HEAD"), b"# hash line\nbody\n");
        assert!(repo.git(&["status", "--porcelain"]).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn file_commit_runs_hooks_in_order_and_post_failure_cannot_undo_publication() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        init_main_file_line(&repo);
        repo.git(&["config", "core.hooksPath", ".git/file-commit-hooks"])
            .unwrap();
        let old = repo.git(&["rev-parse", "HEAD"]).unwrap();
        std::fs::write(repo.root().join("memory.md"), "shared memory\n").unwrap();

        install_hook(
            &repo,
            "pre-commit",
            r#"test "${GIT_EDITOR-}" = ":"
git diff --cached --name-only > .git/file-commit-pre-index
git show :session/meta.json > .git/file-commit-pre-meta
printf 'staged by pre-commit\n' > hook-added.md
printf '*.hook binary\n' > .gitattributes
git add -- hook-added.md .gitattributes
printf 'pre\n' >> .git/file-commit-hook-order"#,
        );
        install_hook(
            &repo,
            "prepare-commit-msg",
            r#"test "${2-}" = "message"
test -f "$1"
printf '\n# kept hook comment\nprepared-by-hook\n' >> "$1"
printf 'prepare\n' >> .git/file-commit-hook-order"#,
        );
        install_hook(
            &repo,
            "commit-msg",
            r#"grep -q '^prepared-by-hook$' "$1"
printf '\ncommit-msg-edited\n' >> "$1"
printf 'commit-msg\n' >> .git/file-commit-hook-order"#,
        );
        install_hook(
            &repo,
            "post-commit",
            r#"git diff --cached --quiet
test "$(git show HEAD:hook-added.md)" = "staged by pre-commit"
git rev-parse HEAD > .git/file-commit-post-head
printf 'post\n' >> .git/file-commit-hook-order
exit 42"#,
        );

        let mut options = opts();
        options.message = Some("base message".into());
        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            options,
            false,
            false,
        )
        .unwrap();
        assert_eq!(code, ExitCode::Ok, "post-commit is notification-only");

        let head = repo.git(&["rev-parse", "HEAD"]).unwrap();
        assert_ne!(head, old);
        assert_eq!(
            std::fs::read_to_string(repo.root().join(".git/file-commit-hook-order")).unwrap(),
            "pre\nprepare\ncommit-msg\npost\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.root().join(".git/file-commit-post-head"))
                .unwrap()
                .trim(),
            head
        );
        let pre_index =
            std::fs::read_to_string(repo.root().join(".git/file-commit-pre-index")).unwrap();
        assert!(pre_index.lines().any(|path| path == "memory.md"));
        assert_eq!(
            std::fs::read(repo.root().join(".git/file-commit-pre-meta")).unwrap(),
            repo.git_bytes_result(&["show", &format!("HEAD:{}", meta::FILE)])
                .unwrap(),
            "pre-commit must read the same prepared real-index metadata that is published"
        );
        assert_eq!(
            repo.show_raw("HEAD", "hook-added.md").unwrap(),
            "staged by pre-commit\n",
            "a hook must operate on the same real index used to build the commit tree"
        );
        assert_eq!(
            repo.show_raw("HEAD", meta::ATTRS_FILE).unwrap(),
            storage::attributes_text_strict(Some("*.hook binary\n")).unwrap(),
            "hook-staged user attributes must retain their rules with canonical managed blocks"
        );
        let message = repo.git(&["show", "-s", "--format=%B", "HEAD"]).unwrap();
        let base = message.find("base message").unwrap();
        let comment = message.find("# kept hook comment").unwrap();
        let prepared = message.find("prepared-by-hook").unwrap();
        let committed = message.find("commit-msg-edited").unwrap();
        assert!(base < comment && comment < prepared && prepared < committed);
        assert!(
            repo.git(&["diff", "--cached", "--name-only"])
                .unwrap()
                .is_empty(),
            "post-commit must see an index matching the published HEAD"
        );
    }

    #[cfg(unix)]
    #[test]
    fn blocking_file_commit_hooks_restore_ref_index_meta_and_attributes_exactly() {
        for (blocking, expected_order) in [
            ("pre-commit", "pre\n"),
            ("prepare-commit-msg", "pre\nprepare\n"),
            ("commit-msg", "pre\nprepare\ncommit-msg\n"),
        ] {
            let (_d, s) = store();
            let (_h, repo) = setup_repo();
            init_main_file_line(&repo);
            let head_before = repo.git(&["rev-parse", "HEAD"]).unwrap();

            std::fs::write(repo.root().join(meta::ATTRS_FILE), "*.staged binary\n").unwrap();
            repo.git(&["add", "--", meta::ATTRS_FILE]).unwrap();
            std::fs::write(repo.root().join(meta::ATTRS_FILE), "*.worktree binary\n").unwrap();
            std::fs::write(repo.root().join("memory.md"), "staged memory\n").unwrap();
            repo.git(&["add", "--", "memory.md"]).unwrap();
            std::fs::write(repo.root().join("memory.md"), "unstaged memory\n").unwrap();
            std::fs::write(repo.root().join("untracked.md"), "keep untracked\n").unwrap();

            let status_before = repo
                .git_bytes_result(&["status", "--porcelain=v1", "-z"])
                .unwrap();
            let attrs_before = std::fs::read(repo.root().join(meta::ATTRS_FILE)).unwrap();
            let meta_before = std::fs::read(repo.root().join(meta::FILE)).unwrap();
            let staged_before = repo
                .git_bytes_result(&["diff", "--cached", head_before.trim(), "--"])
                .unwrap();
            let unstaged_before = repo.git_bytes_result(&["diff", "--"]).unwrap();
            let index_before = captured_index_bytes(&FileCommitState::capture(&repo).unwrap());

            let dirty_managed = r#"printf 'hook attrs\n' > .gitattributes
printf 'hook meta\n' > session/meta.json
git add -- .gitattributes session/meta.json"#;
            let pre_commit = if blocking == "pre-commit" {
                format!("printf 'pre\\n' >> .git/file-commit-hook-order\n{dirty_managed}\nexit 23")
            } else {
                "printf 'pre\\n' >> .git/file-commit-hook-order".into()
            };
            install_hook(&repo, "pre-commit", &pre_commit);
            let prepare_commit_msg = if blocking == "prepare-commit-msg" {
                format!(
                    "printf 'prepare\\n' >> .git/file-commit-hook-order\n{dirty_managed}\nexit 24"
                )
            } else {
                "printf 'prepare\\n' >> .git/file-commit-hook-order".into()
            };
            install_hook(&repo, "prepare-commit-msg", &prepare_commit_msg);
            let commit_msg = if blocking == "commit-msg" {
                format!(
                    "printf 'commit-msg\\n' >> .git/file-commit-hook-order\n{dirty_managed}\nexit 25"
                )
            } else {
                "printf 'commit-msg\\n' >> .git/file-commit-hook-order".into()
            };
            install_hook(&repo, "commit-msg", &commit_msg);
            install_hook(
                &repo,
                "post-commit",
                "printf 'post\\n' >> .git/file-commit-hook-order",
            );

            let mut options = opts();
            options.message = Some(format!("blocked by {blocking}"));
            let error = settle_bytes(
                &s,
                &repo,
                "alice/photo",
                "main",
                link(),
                b"",
                "alice",
                options,
                false,
                false,
            )
            .unwrap_err();
            assert!(error.to_string().contains(blocking), "{error:#}");
            assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap(), head_before);

            let index_after = captured_index_bytes(&FileCommitState::capture(&repo).unwrap());
            assert_eq!(index_after, index_before, "{blocking} changed index bytes");
            assert_eq!(
                std::fs::read(repo.root().join(meta::ATTRS_FILE)).unwrap(),
                attrs_before,
                "{blocking} changed attributes worktree bytes"
            );
            assert_eq!(
                std::fs::read(repo.root().join(meta::FILE)).unwrap(),
                meta_before,
                "{blocking} changed metadata worktree bytes"
            );
            assert_eq!(
                repo.git_bytes_result(&["diff", "--cached", head_before.trim(), "--"])
                    .unwrap(),
                staged_before
            );
            assert_eq!(
                repo.git_bytes_result(&["diff", "--"]).unwrap(),
                unstaged_before
            );
            assert_eq!(
                repo.git_bytes_result(&["status", "--porcelain=v1", "-z"])
                    .unwrap(),
                status_before
            );
            assert_eq!(
                std::fs::read_to_string(repo.root().join(".git/file-commit-hook-order")).unwrap(),
                expected_order
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn successful_hooks_cannot_publish_managed_paths_modes_or_bad_attributes() {
        for (case, pre_commit, expected_error) in [
            (
                "managed path",
                r#"oid="$(printf 'tampered log\n' | git hash-object -w --stdin)"
git update-index --add --cacheinfo 100644 "$oid" LOG
printf 'pre\n' >> .git/file-commit-hook-order"#,
                "managed storage paths",
            ),
            (
                "publication envelope",
                r#"oid="$(printf '{"format_version":2}\n' | git hash-object -w --stdin)"
git update-index --add --cacheinfo 100644 "$oid" privacy/envelope.json
printf 'pre\n' >> .git/file-commit-hook-order"#,
                "managed storage paths",
            ),
            (
                "metadata mode",
                r#"git update-index --chmod=+x -- session/meta.json
printf 'pre\n' >> .git/file-commit-hook-order"#,
                "mode 100755",
            ),
            (
                "attributes",
                r#"printf '# agit:storage-v1 defaults begin\nunclosed hook block\n' > .gitattributes
git add -- .gitattributes
printf 'pre\n' >> .git/file-commit-hook-order"#,
                "has no end marker",
            ),
        ] {
            let (_d, s) = store();
            let (_h, repo) = setup_repo();
            init_main_file_line(&repo);
            std::fs::write(repo.root().join("memory.md"), "shared memory\n").unwrap();

            let head_before = repo.git(&["rev-parse", "HEAD"]).unwrap();
            let status_before = repo
                .git_bytes_result(&["status", "--porcelain=v1", "-z"])
                .unwrap();
            let attrs_before = std::fs::read(repo.root().join(meta::ATTRS_FILE)).unwrap();
            let meta_before = std::fs::read(repo.root().join(meta::FILE)).unwrap();
            let index_before = captured_index_bytes(&FileCommitState::capture(&repo).unwrap());

            install_hook(&repo, "pre-commit", pre_commit);
            install_hook(
                &repo,
                "prepare-commit-msg",
                "printf 'prepare\\n' >> .git/file-commit-hook-order",
            );
            install_hook(
                &repo,
                "commit-msg",
                "printf 'commit-msg\\n' >> .git/file-commit-hook-order",
            );
            install_hook(
                &repo,
                "post-commit",
                "printf 'post\\n' >> .git/file-commit-hook-order",
            );

            let mut options = opts();
            options.message = Some(format!("reject {case}"));
            let error = settle_bytes(
                &s,
                &repo,
                "alice/photo",
                "main",
                link(),
                b"",
                "alice",
                options,
                false,
                false,
            )
            .unwrap_err();
            assert!(
                error.to_string().contains(expected_error),
                "{case}: {error:#}"
            );
            assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap(), head_before);
            assert_eq!(
                captured_index_bytes(&FileCommitState::capture(&repo).unwrap()),
                index_before,
                "{case} changed index bytes"
            );
            assert_eq!(
                std::fs::read(repo.root().join(meta::ATTRS_FILE)).unwrap(),
                attrs_before,
                "{case} changed attributes worktree bytes"
            );
            assert_eq!(
                std::fs::read(repo.root().join(meta::FILE)).unwrap(),
                meta_before,
                "{case} changed metadata worktree bytes"
            );
            assert_eq!(
                repo.git_bytes_result(&["status", "--porcelain=v1", "-z"])
                    .unwrap(),
                status_before
            );
            assert_eq!(
                std::fs::read_to_string(repo.root().join(".git/file-commit-hook-order")).unwrap(),
                "pre\nprepare\ncommit-msg\n",
                "post-commit must not run when the frozen tree is rejected"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn unborn_file_commit_hook_cannot_introduce_agentgit_metadata() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        std::fs::write(repo.root().join("memory.md"), "first shared file\n").unwrap();
        let status_before = repo
            .git_bytes_result(&["status", "--porcelain=v1", "-z"])
            .unwrap();
        let index_before =
            captured_index_bytes_or_missing(&FileCommitState::capture(&repo).unwrap());

        install_hook(
            &repo,
            "pre-commit",
            r#"mkdir -p session
printf 'hook-owned metadata\n' > session/meta.json
git add -- session/meta.json
printf 'pre\n' >> .git/file-commit-hook-order"#,
        );
        install_hook(
            &repo,
            "prepare-commit-msg",
            "printf 'prepare\\n' >> .git/file-commit-hook-order",
        );
        install_hook(
            &repo,
            "commit-msg",
            "printf 'commit-msg\\n' >> .git/file-commit-hook-order",
        );
        install_hook(
            &repo,
            "post-commit",
            "printf 'post\\n' >> .git/file-commit-hook-order",
        );

        let mut options = opts();
        options.message = Some("first shared commit".into());
        let error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            options,
            true,
            false,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("managed storage paths"),
            "{error:#}"
        );
        assert_eq!(
            optional_branch_commit(&repo, "refs/heads/main").unwrap(),
            None
        );
        assert_eq!(
            captured_index_bytes_or_missing(&FileCommitState::capture(&repo).unwrap()),
            index_before
        );
        assert!(!repo.root().join(meta::FILE).exists());
        assert_eq!(
            repo.git_bytes_result(&["status", "--porcelain=v1", "-z"])
                .unwrap(),
            status_before
        );
        assert_eq!(
            std::fs::read_to_string(repo.root().join(".git/file-commit-hook-order")).unwrap(),
            "pre\nprepare\ncommit-msg\n"
        );
    }

    /// A file commit stages through the real index so it must treat all of those mutations as one
    /// transaction. If another writer wins the branch after our tree/commit object was built, the
    /// stale proposal is unreachable and every pre-existing staged, unstaged and untracked layer
    /// is restored byte-for-byte.
    #[test]
    fn stale_file_commit_cas_restores_exact_index_and_worktree_layers() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        init_main_file_line(&repo);
        let old = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let old_tree = repo
            .git(&["rev-parse", &format!("{old}^{{tree}}")])
            .unwrap();
        let winner = crate::commands::plumbing::commit_tree(
            &repo,
            old_tree.trim(),
            &[old.trim()],
            "concurrent winner",
        )
        .unwrap();

        #[cfg(unix)]
        {
            install_hook(
                &repo,
                "pre-commit",
                "printf 'pre\\n' >> .git/file-commit-hook-order",
            );
            install_hook(
                &repo,
                "prepare-commit-msg",
                "printf 'prepare\\n' >> .git/file-commit-hook-order",
            );
            install_hook(
                &repo,
                "commit-msg",
                "printf 'commit-msg\\n' >> .git/file-commit-hook-order",
            );
            install_hook(
                &repo,
                "post-commit",
                "printf 'post\\n' >> .git/file-commit-hook-order",
            );
        }

        std::fs::write(repo.root().join(meta::ATTRS_FILE), "*.staged binary\n").unwrap();
        repo.git(&["add", "--", meta::ATTRS_FILE]).unwrap();
        std::fs::write(repo.root().join(meta::ATTRS_FILE), "*.worktree binary\n").unwrap();

        std::fs::write(repo.root().join("memory.md"), "staged memory\n").unwrap();
        repo.git(&["add", "--", "memory.md"]).unwrap();
        std::fs::write(repo.root().join("memory.md"), "unstaged memory\n").unwrap();
        std::fs::write(repo.root().join("untracked.md"), "keep me untracked\n").unwrap();

        // Ask Git for status before snapshotting the raw index: status may refresh stat fields, and
        // the rollback contract starts after that user-visible state has stabilized.
        let status_before = repo
            .git_bytes_result(&["status", "--porcelain=v1", "-z"])
            .unwrap();
        let attrs_before = std::fs::read(repo.root().join(meta::ATTRS_FILE)).unwrap();
        let meta_before = std::fs::read(repo.root().join(meta::FILE)).unwrap();
        let staged_before = repo
            .git_bytes_result(&["diff", "--cached", old.trim(), "--"])
            .unwrap();
        let unstaged_before = repo.git_bytes_result(&["diff", "--"]).unwrap();
        let state_before = FileCommitState::capture(&repo).unwrap();
        let index_before = match &state_before.index.body {
            FileSnapshotBody::Regular { bytes, .. } => bytes.clone(),
            _ => panic!("initialized repository must have a real index"),
        };

        let old_for_hook = old.clone();
        let winner_for_hook = winner.clone();
        interleave_next_settlement(move |repo, branch| {
            crate::commands::plumbing::update_ref_cas(
                repo,
                &format!("refs/heads/{branch}"),
                winner_for_hook.trim(),
                Some(old_for_hook.trim()),
            )
            .unwrap();
        });

        let mut options = opts();
        options.message = Some("stale shared files".into());
        let error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            options,
            false,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("expected"), "{error:#}");
        assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap(), winner);
        assert_eq!(
            repo.git(&["rev-parse", "HEAD^{tree}"]).unwrap(),
            old_tree,
            "the winning commit must remain untouched"
        );

        // Compare the index before invoking any command that could refresh its stat cache.
        let state_after = FileCommitState::capture(&repo).unwrap();
        let index_after = match state_after.index.body {
            FileSnapshotBody::Regular { bytes, .. } => bytes,
            _ => panic!("rollback must restore the original real index"),
        };
        assert_eq!(index_after, index_before, "real index bytes changed");
        assert_eq!(
            std::fs::read(repo.root().join(meta::ATTRS_FILE)).unwrap(),
            attrs_before,
            "attributes worktree layer changed"
        );
        assert_eq!(
            std::fs::read(repo.root().join(meta::FILE)).unwrap(),
            meta_before,
            "metadata worktree layer changed"
        );
        assert_eq!(
            std::fs::read(repo.root().join("memory.md")).unwrap(),
            b"unstaged memory\n"
        );
        assert_eq!(
            std::fs::read(repo.root().join("untracked.md")).unwrap(),
            b"keep me untracked\n"
        );
        assert_eq!(
            repo.git_bytes_result(&["diff", "--cached", winner.trim(), "--"])
                .unwrap(),
            staged_before
        );
        assert_eq!(
            repo.git_bytes_result(&["diff", "--"]).unwrap(),
            unstaged_before
        );
        assert_eq!(
            repo.git_bytes_result(&["status", "--porcelain=v1", "-z"])
                .unwrap(),
            status_before
        );
        #[cfg(unix)]
        assert_eq!(
            std::fs::read_to_string(repo.root().join(".git/file-commit-hook-order")).unwrap(),
            "pre\nprepare\ncommit-msg\n",
            "post-commit must not run when the settlement CAS loses"
        );
    }

    /// The CAS implementation still follows ordinary `git commit` staging rules: explicit
    /// pathspecs are refreshed from the worktree, already-staged paths outside the pathspec are
    /// included, and their unstaged worktree layer remains after a successful commit.
    #[test]
    fn file_commit_cas_preserves_pathspec_and_partial_staging_semantics() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        init_main_file_line(&repo);

        std::fs::write(repo.root().join("chosen.md"), "chosen staged\n").unwrap();
        repo.git(&["add", "--", "chosen.md"]).unwrap();
        std::fs::write(repo.root().join("chosen.md"), "chosen worktree\n").unwrap();

        std::fs::write(repo.root().join("outside.md"), "outside staged\n").unwrap();
        repo.git(&["add", "--", "outside.md"]).unwrap();
        std::fs::write(repo.root().join("outside.md"), "outside unstaged\n").unwrap();
        std::fs::write(repo.root().join("untracked.md"), "not selected\n").unwrap();

        let mut options = opts();
        options.message = Some("selected shared files".into());
        options.paths = vec!["chosen.md".into()];
        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            options,
            false,
            false,
        )
        .unwrap();
        assert_eq!(code, ExitCode::Ok);
        assert_eq!(
            repo.show_raw("HEAD", "chosen.md").unwrap(),
            "chosen worktree\n"
        );
        assert_eq!(
            repo.show_raw("HEAD", "outside.md").unwrap(),
            "outside staged\n"
        );
        assert!(repo.show_raw("HEAD", "untracked.md").is_none());
        assert_eq!(
            std::fs::read_to_string(repo.root().join("outside.md")).unwrap(),
            "outside unstaged\n"
        );
        assert!(
            repo.git(&["diff", "--cached", "--name-only"])
                .unwrap()
                .is_empty(),
            "the committed index must match the CAS-published tree"
        );
        assert_eq!(
            repo.git(&["diff", "--name-only", "--"]).unwrap(),
            "outside.md"
        );
        assert!(
            repo.git(&["status", "--porcelain", "--", "untracked.md"])
                .unwrap()
                .contains("untracked.md")
        );
    }

    #[test]
    fn settlement_repairs_native_binding_without_changing_conversation_history() {
        let (_home, repo) = setup_repo();
        let (_dir, store) = store();
        let native = "6508bdee-7103-459b-89c2-8245793861ca";
        let mut lk = link();
        let binding = crate::domain::link::NativeBinding {
            source: crate::protocol::NativeSourceRef {
                source_id: "src-7515edda-e15c-4fa8-a822-2468c04c5e19".into(),
                generation: 2,
            },
            thread_id: native.into(),
        };
        lk.session_id = binding.key().unwrap();
        lk.native_binding = Some(binding);
        lk.cwd = Some(repo.root().to_string_lossy().into_owned());
        let text = serde_json::json!({"type":"session_meta", "payload":{
            "id":native,"cwd":repo.root(),"timestamp":"2026-09-18T00:00:00Z"
        }})
        .to_string()
            + "\n"
            + &codex_user("initial turn")
            + &codex_asst("ready");
        let settle = |text: &str| {
            assert_eq!(
                settle_bytes(
                    &store,
                    &repo,
                    "alice/photo",
                    "main",
                    lk.clone(),
                    text.as_bytes(),
                    "alice",
                    opts(),
                    false,
                    true
                )
                .unwrap(),
                ExitCode::Ok
            );
            repo.git(&["rev-parse", "HEAD"]).unwrap()
        };
        let version = settle(&text);
        let metadata = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert!(metadata.runtime_instances.contains(&lk.session_id));
        assert!(metadata.runtime_instances.iter().any(|id| id == native));
        let mut qualified_only = metadata.clone();
        qualified_only.runtime_instances.retain(|id| id != native);
        let tree = super::super::plumbing::tree_apply_owned(
            &repo,
            &version,
            vec![(
                meta::FILE.into(),
                Some(meta::to_text(&qualified_only).unwrap().into_bytes()),
            )],
        )
        .unwrap();
        let qualified_version = super::super::plumbing::commit_tree_as(
            &repo,
            &tree,
            &[&version],
            "qualified identity fixture",
            ("alice", "alice@agit.local"),
        )
        .unwrap();
        super::super::plumbing::update_branch_cas_and_refresh(
            &repo,
            "main",
            &qualified_version,
            &version,
            false,
        )
        .unwrap();
        let repaired = settle(&text);
        assert_ne!(repaired, qualified_version);
        let repaired_meta = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert_eq!(repaired_meta.turn, metadata.turn);
        assert_eq!(repaired_meta.session, metadata.session);
        assert!(
            repaired_meta
                .runtime_instances
                .iter()
                .any(|id| id == native)
        );
        for path in [meta::LOG_FILE, meta::VIEW_FILE] {
            assert_eq!(
                repo.show_raw(&repaired, path),
                repo.show_raw(&version, path)
            );
        }
        assert_eq!(
            settle(&text),
            repaired,
            "identity repair must be idempotent"
        );
    }

    /// A brand-new repo plus `-b exp`: the first turn commit must land on exp, and no session
    /// may claim main. An implementation that leaves HEAD on init's default main records the
    /// conversation on the file line instead.
    #[test]
    fn fresh_repo_settles_onto_named_session_branch_not_main() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let text = format!("{META}\n{}{}", codex_user("turn one"), codex_asst("reply"));
        let r2 = checkout_for_settlement(&repo, "alice/photo", "exp").unwrap();
        assert!(r2.is_ok());
        assert_eq!(
            repo.current_branch().as_deref(),
            Some("exp"),
            "HEAD points at the session branch"
        );
        assert!(
            !repo.has_ref("refs/heads/main") && !repo.has_ref("refs/heads/exp"),
            "nothing is committed yet; main above all must not be born — the file line comes later"
        );

        // Settling onto a branch that does not exist, once the repo has content → refuse (only
        // the four commands give birth to a branch).
        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "exp",
            link(),
            text.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(code, ExitCode::Ok);
        let refused = checkout_for_settlement(&repo, "alice/photo", "ghost").unwrap();
        assert!(matches!(refused, Err(ExitCode::Precondition)));
    }

    /// A trailing turn with only a user prompt and no reply does not settle (a turn is atomic).
    #[test]
    fn trailing_in_progress_turn_is_not_settled() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let text = format!(
            "{META}\n{}{}{}",
            codex_user("turn one"),
            codex_asst("reply one"),
            codex_user("nobody has answered me yet") // in flight: not a word of reply
        );
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            text.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(repo.commit_count(), 1, "the trailing turn is not settled");
        let head_t = repo.show("HEAD", meta::LOG_FILE).unwrap();
        assert!(!head_t.contains("nobody has answered me yet"));
    }

    fn codex_call(id: &str) -> String {
        format!(
            "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"custom_tool_call\",\"call_id\":\"{id}\",\"name\":\"exec_command\",\"input\":\"agit commit\"}}}}\n"
        )
    }

    fn codex_output(id: &str, t: &str) -> String {
        format!(
            "{{\"type\":\"response_item\",\"payload\":{{\"type\":\"custom_tool_call_output\",\"call_id\":\"{id}\",\"output\":\"{t}\"}}}}\n"
        )
    }

    /// The agent runs `agit commit` from inside a turn: the turn already has a reply and a
    /// call, but the call has not returned — it is still half a turn and does not settle. Once
    /// the output and the wrap-up are written back, the whole turn lands as one commit and not a
    /// word of its second half is lost.
    #[test]
    fn a_turn_with_an_open_tool_call_waits_for_the_call_to_return() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let half = format!(
            "{META}\n{}{}{}{}{}",
            codex_user("turn one"),
            codex_asst("reply one"),
            codex_user("push yourself up"),
            codex_asst("ok, settling first"),
            codex_call("c1")
        );
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            half.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(repo.commit_count(), 1, "an open call blocks settlement");
        let t1 = repo.show("HEAD", meta::LOG_FILE).unwrap();
        assert!(!t1.contains("push yourself up"));

        let full = format!(
            "{half}{}{}",
            codex_output("c1", "settled"),
            codex_asst("pushed")
        );
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            full.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap();
        assert_eq!(repo.commit_count(), 2, "a finished turn is one commit");
        let snap = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert_eq!(snap.turn, Some(2));
        let t2 = repo.show("HEAD", meta::LOG_FILE).unwrap();
        assert!(t2.contains("push yourself up"));
        assert!(t2.contains("settled"), "the output is in this turn: {t2}");
        assert!(t2.contains("pushed"), "the wrap-up is in this turn: {t2}");
    }

    /// An open call blocks settlement only in the **trailing** turn: a call that never returned
    /// in an earlier turn (it was interrupted) is already closed by the user prompt that follows,
    /// and that turn settles as usual.
    #[test]
    fn an_open_call_in_an_earlier_turn_does_not_block_settlement() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let text = format!(
            "{META}\n{}{}{}{}{}",
            codex_user("turn one"),
            codex_call("interrupted"),
            codex_user("different question"),
            codex_asst("reply two"),
            codex_output("later", "?")
        );
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            text.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(repo.commit_count(), 2);
    }

    /// Claude Code likewise: a trailing turn whose `tool_use` has no `tool_result` yet does not
    /// settle.
    #[test]
    fn a_claude_turn_with_an_open_tool_use_is_not_settled() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let cc_user = |id: &str, t: &str| {
            format!(
                "{{\"type\":\"user\",\"sessionId\":\"CC\",\"cwd\":\"/repo/one\",\"uuid\":\"{id}\",\"message\":{{\"role\":\"user\",\"content\":\"{t}\"}}}}\n"
            )
        };
        let cc_asst = |id: &str, t: &str| {
            format!(
                "{{\"type\":\"assistant\",\"sessionId\":\"CC\",\"cwd\":\"/repo/one\",\"uuid\":\"{id}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{t}\"}}]}}}}\n"
            )
        };
        let cc_call = "{\"type\":\"assistant\",\"sessionId\":\"CC\",\"cwd\":\"/repo/one\",\"uuid\":\"u4\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"Bash\",\"input\":{\"command\":\"agit commit\"}}]}}\n";
        let cc_result = "{\"type\":\"user\",\"sessionId\":\"CC\",\"cwd\":\"/repo/one\",\"uuid\":\"u5\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"toolu_1\",\"content\":\"ok\"}]}}\n";
        let mut lk = Link::new("claude-code", "CC", Some(Path::new("/repo/one")));
        lk.agent = Some("photo".into());
        lk.branch = Some("main".into());
        let half = format!(
            "{}{}{}{}{cc_call}",
            cc_user("u1", "turn one"),
            cc_asst("u2", "reply one"),
            cc_user("u3", "push it up"),
            cc_asst("u3b", "ok")
        );
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            lk.clone(),
            half.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(repo.commit_count(), 1);

        let full = format!("{half}{cc_result}{}", cc_asst("u6", "pushed"));
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            lk.clone(),
            full.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap();
        assert_eq!(repo.commit_count(), 2);
        let t2 = repo.show("HEAD", meta::LOG_FILE).unwrap();
        assert!(t2.contains("pushed"), "{t2}");

        let interrupted_result = cc_result
            .replace("\"u5\"", "\"cancelled-result\"")
            .replace(
                "\"type\":\"user\"",
                "\"type\":\"user\",\"toolDenialKind\":\"interrupted\"",
            )
            .replace(
                "\"content\":\"ok\"",
                "\"is_error\":true,\"content\":\"interrupted\"",
            );
        let stopped = format!(
            "{full}{}{}{interrupted_result}",
            cc_user("cancelled-prompt", "cancel this write"),
            cc_call.replace("\"u4\"", "\"cancelled-call\"")
        );
        let automatic = || {
            let mut completed_only = opts();
            completed_only.completed_only = true;
            completed_only
        };
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            lk.clone(),
            stopped.as_bytes(),
            "alice",
            automatic(),
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            repo.commit_count(),
            2,
            "a turn the person interrupted waits for a later completed turn"
        );

        let carried = format!(
            "{stopped}{}{{\"type\":\"assistant\",\"sessionId\":\"CC\",\"cwd\":\"/repo/one\",\"uuid\":\"u9\",\"message\":{{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":[{{\"type\":\"text\",\"text\":\"left it\"}}]}}}}\n",
            cc_user("u8", "leave it then"),
        );
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            lk,
            carried.as_bytes(),
            "alice",
            automatic(),
            false,
            false,
        )
        .unwrap();
        assert!(repo.commit_count() > 2);
        assert_eq!(
            meta::read_at_ref(&repo, "HEAD").unwrap().baseline_bytes,
            Some(carried.len() as u64)
        );
        let log = repo.show("HEAD", meta::LOG_FILE).unwrap();
        assert!(
            log.contains("cancel this write") && log.contains("left it"),
            "{log}"
        );
    }

    #[test]
    fn hook_input_only_keeps_a_non_empty_session_id() {
        assert_eq!(
            HookInput::parse(r#"{"session_id":"abc","cwd":"/x","hook_event_name":"Stop"}"#)
                .unwrap()
                .session_id
                .as_deref(),
            Some("abc")
        );
        assert_eq!(
            HookInput::parse(r#"{"session_id":"","cwd":"/x"}"#)
                .unwrap()
                .session_id,
            None
        );
        assert!(HookInput::parse("not json").is_none());
    }

    /// A hook settles only a session whose claim is registered: both a `hooks ingest`
    /// pre-registration and an id that was never registered mean "not adopted yet", and neither
    /// may fall back onto another session's branch.
    #[test]
    fn a_hook_settles_only_links_with_a_claimed_branch() {
        let (_d, s) = store();
        let pending = Link::new("claude-code", "new-session", Some(Path::new("/repo/one")));
        link::write(&s, &pending).unwrap();
        assert!(hook_claim(&pending).is_none());
        assert!(hook_target(&s, "new-session", None).is_none());
        assert!(hook_target(&s, "never-seen", None).is_none());

        let mut claimed = Link::new("claude-code", "old-session", Some(Path::new("/repo/one")));
        claimed.agent = Some("photo".into());
        claimed.branch = Some("s1".into());
        assert_eq!(hook_claim(&claimed), Some(("photo".into(), "s1".into())));
    }

    #[test]
    fn a_hook_requires_the_links_recorded_owner() {
        let mut claim = Link::new("claude-code", "native-session", None);
        assert!(link_slug(&claim, "qa").is_none());
        claim.owner = Some("alice".into());
        assert_eq!(link_slug(&claim, "qa"), Some("alice/qa".into()));
    }

    /// Unchanged content: print the no-op and exit 0.
    #[test]
    fn unchanged_content_is_a_noop() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let text = format!("{META}\n{}{}", codex_user("question"), codex_asst("answer"));
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            text.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            text.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(repo.commit_count(), 1);
    }

    #[test]
    fn a_file_watermark_cannot_bless_concurrently_rewritten_context() {
        let (_dir, store) = store();
        let (_home, repo) = setup_repo();
        let text = format!(
            "{META}\n{}{}",
            codex_user("original context"),
            codex_asst("answer")
        );
        settle_bytes(
            &store,
            &repo,
            "alice/photo",
            "main",
            link(),
            text.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        let base = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let file_child = |parent: &str| {
            let mut snapshot = meta::read_at_ref(&repo, parent).unwrap();
            snapshot.kind = Kind::File;
            snapshot.milestone = None;
            let metadata = meta::to_text(&snapshot).unwrap();
            let tree = super::super::plumbing::tree_apply(
                &repo,
                parent,
                &[
                    (meta::FILE, Some(metadata.as_str())),
                    ("memory/note.md", Some("local memory")),
                ],
            )
            .unwrap();
            super::super::plumbing::commit_tree(&repo, &tree, &[parent], "collect memory").unwrap()
        };
        let file_tip = file_child(&base);
        let mut current = link();
        current.materialized_from = Some(base.clone());
        assert!(advance_materialized_tip(&repo, &mut current, &file_tip).unwrap());
        assert_eq!(
            current.materialized_from.as_deref(),
            Some(file_tip.as_str())
        );

        let mut changed = meta::read_at_ref(&repo, &file_tip).unwrap();
        changed.kind = Kind::View;
        let metadata = meta::to_text(&changed).unwrap();
        let tree = super::super::plumbing::tree_apply(
            &repo,
            &file_tip,
            &[
                (meta::FILE, Some(metadata.as_str())),
                (meta::VIEW_FILE, Some("")),
            ],
        )
        .unwrap();
        let view_tip =
            super::super::plumbing::commit_tree(&repo, &tree, &[&file_tip], "change context")
                .unwrap();
        let concurrent_tip = file_child(&view_tip);
        assert!(!advance_materialized_tip(&repo, &mut current, &concurrent_tip).unwrap());
        assert_eq!(
            current.materialized_from.as_deref(),
            Some(file_tip.as_str())
        );

        let orphan = super::super::plumbing::commit_tree(
            &repo,
            &repo
                .git(&["rev-parse", &format!("{file_tip}^{{tree}}")])
                .unwrap(),
            &[],
            "unrelated root",
        )
        .unwrap();
        assert!(!advance_materialized_tip(&repo, &mut current, &orphan).unwrap());
        let mut legacy = link();
        assert!(!advance_materialized_tip(&repo, &mut legacy, &file_tip).unwrap());
        assert!(legacy.materialized_from.is_none());
    }

    struct MaterializedArchiveFixture {
        _store_dir: tempfile::TempDir,
        _repo_dir: tempfile::TempDir,
        store: Store,
        repo: Repo,
        selected: Link,
        prefix: String,
        source: String,
    }

    impl MaterializedArchiveFixture {
        fn new() -> Self {
            use sha2::Digest as _;

            let (store_dir, store) = store();
            let (repo_dir, repo) = setup_repo();
            let prefix = format!(
                "{META}\n{}{}",
                codex_user("visible work"),
                codex_asst("done")
            );
            let mut metadata = Meta::new(
                format!("agit-{}", "a".repeat(40)),
                "codex".into(),
                "/repo/one".into(),
            );
            metadata.turn = Some(1);
            let evidence = transcript::wrap_lines(&prefix, "codex", &metadata.session);
            meta::write(repo.root(), &metadata).unwrap();
            storage::write_snapshot(repo.root(), &evidence, &evidence).unwrap();
            repo.add_all().unwrap();
            repo.commit("materialized source fixture").unwrap();
            let source = repo.git(&["rev-parse", "HEAD"]).unwrap();
            let mut selected = link();
            selected.owner = Some("alice".into());
            selected.baseline_bytes = Some(prefix.len() as u64);
            selected.baseline_hash = Some(hex::encode(sha2::Sha256::digest(prefix.as_bytes())));
            selected.materialized_from = Some(source.clone());
            link::write(&store, &selected).unwrap();
            Self {
                _store_dir: store_dir,
                _repo_dir: repo_dir,
                store,
                repo,
                selected,
                prefix,
                source,
            }
        }

        fn child(&self, parent: &str, kind: Kind, label: &str) -> String {
            let mut metadata = meta::read_at_ref(&self.repo, parent).unwrap();
            metadata.kind = kind;
            let tree = if kind == Kind::Archive {
                let log =
                    storage::materialize_at(self.repo.root(), parent, meta::LOG_FILE).unwrap();
                let view =
                    storage::materialize_at(self.repo.root(), parent, meta::VIEW_FILE).unwrap();
                let addition =
                    transcript::wrap_lines(&codex_asst(label), "codex", &metadata.session);
                super::super::plumbing::session_snapshot_tree(
                    &self.repo,
                    parent,
                    &format!("{log}{addition}"),
                    &view,
                    &meta::to_text(&metadata).unwrap(),
                )
                .unwrap()
            } else {
                assert_eq!(kind, Kind::File);
                metadata.milestone = None;
                super::super::plumbing::tree_apply(
                    &self.repo,
                    parent,
                    &[
                        (meta::FILE, Some(&meta::to_text(&metadata).unwrap())),
                        ("memory/note.md", Some(label)),
                    ],
                )
                .unwrap()
            };
            super::super::plumbing::commit_tree(&self.repo, &tree, &[parent], "neutral fixture")
                .unwrap()
        }

        fn publish(&self, candidate: &str) {
            let old = self.repo.git(&["rev-parse", "HEAD"]).unwrap();
            super::super::plumbing::update_branch_cas_and_refresh(
                &self.repo, "main", candidate, &old, false,
            )
            .unwrap();
        }

        fn settle(&self, selected: Link, bytes: &[u8]) -> CmdResult {
            settle_bytes(
                &self.store,
                &self.repo,
                "alice/photo",
                "main",
                selected,
                bytes,
                "alice",
                opts(),
                false,
                false,
            )
        }
    }

    #[test]
    fn materialized_archive_interleavings_settle_only_native_suffix_into_view() {
        use sha2::Digest as _;

        for kinds in [
            [Kind::Archive, Kind::File, Kind::Archive],
            [Kind::File, Kind::Archive, Kind::File],
        ] {
            let fixture = MaterializedArchiveFixture::new();
            let mut tip = fixture.source.clone();
            for (index, kind) in kinds.into_iter().enumerate() {
                tip = fixture.child(&tip, kind, &format!("archival or memory record {index}"));
            }
            fixture.publish(&tip);
            let old_log =
                storage::materialize_at(fixture.repo.root(), &tip, meta::LOG_FILE).unwrap();
            let old_view =
                storage::materialize_at(fixture.repo.root(), &tip, meta::VIEW_FILE).unwrap();
            assert_ne!(old_log, old_view);
            assert_eq!(
                fixture
                    .settle(fixture.selected.clone(), fixture.prefix.as_bytes())
                    .unwrap(),
                ExitCode::Ok
            );
            assert_eq!(fixture.repo.git(&["rev-parse", "HEAD"]).unwrap(), tip);
            assert_eq!(
                link::get(&fixture.store, "codex", "AB")
                    .unwrap()
                    .materialized_from,
                fixture.selected.materialized_from
            );
            let suffix = format!("{}{}", codex_user("new work"), codex_asst("new answer"));
            let grown = format!("{}{suffix}", fixture.prefix);
            assert_eq!(
                fixture
                    .settle(fixture.selected.clone(), grown.as_bytes())
                    .unwrap(),
                ExitCode::Ok
            );
            let landed = fixture.repo.git(&["rev-parse", "HEAD"]).unwrap();
            assert_eq!(fixture.repo.git(&["rev-parse", "HEAD^1"]).unwrap(), tip);
            let metadata = meta::read_at_ref(&fixture.repo, &landed).unwrap();
            assert_eq!(metadata.kind, Kind::Turn);
            assert_eq!(metadata.turn, Some(2));
            let addition = transcript::wrap_lines(&suffix, "codex", &metadata.session);
            assert_eq!(
                storage::materialize_at(fixture.repo.root(), &landed, meta::LOG_FILE).unwrap(),
                format!("{old_log}{addition}")
            );
            assert_eq!(
                storage::materialize_at(fixture.repo.root(), &landed, meta::VIEW_FILE).unwrap(),
                format!("{old_view}{addition}")
            );
            let current = link::get(&fixture.store, "codex", "AB").unwrap();
            assert_eq!(current.materialized_from.as_deref(), Some(landed.as_str()));
            assert_eq!(current.baseline_bytes, Some(grown.len() as u64));
            assert_eq!(
                current.baseline_hash.as_deref(),
                Some(hex::encode(sha2::Sha256::digest(grown.as_bytes())).as_str())
            );
            assert_eq!(
                fixture.settle(current.clone(), grown.as_bytes()).unwrap(),
                ExitCode::Ok
            );
            assert_eq!(fixture.repo.git(&["rev-parse", "HEAD"]).unwrap(), landed);

            let file = fixture.child(&landed, Kind::File, "memory after settlement");
            let archived = fixture.child(&file, Kind::Archive, "late exploration response");
            fixture.publish(&archived);
            let mut watermark = current.clone();
            assert!(advance_materialized_tip(&fixture.repo, &mut watermark, &archived).unwrap());
            assert_eq!(watermark.baseline_bytes, current.baseline_bytes);
            assert_eq!(watermark.baseline_hash, current.baseline_hash);
            assert_eq!(
                watermark.materialized_from.as_deref(),
                Some(archived.as_str())
            );
        }
    }

    #[test]
    fn archived_materialized_history_still_requires_the_original_native_prefix() {
        let fixture = MaterializedArchiveFixture::new();
        let tip = fixture.child(&fixture.source, Kind::Archive, "late exploration");
        fixture.publish(&tip);
        let path = link::link_path(&fixture.store, "codex", "AB");
        let before_link = std::fs::read(&path).unwrap();
        let rewritten = fixture.prefix.replace("visible work", "changed work");
        let grown = format!(
            "{rewritten}{}{}",
            codex_user("new work"),
            codex_asst("answer")
        );
        assert_eq!(
            fixture
                .settle(fixture.selected.clone(), grown.as_bytes())
                .unwrap(),
            ExitCode::Policy
        );
        assert_eq!(fixture.repo.git(&["rev-parse", "HEAD"]).unwrap(), tip);
        assert_eq!(std::fs::read(path).unwrap(), before_link);
    }

    #[test]
    fn a_concurrent_archive_after_proof_cannot_change_the_settlement_parent() {
        let fixture = MaterializedArchiveFixture::new();
        let tip = fixture.child(&fixture.source, Kind::Archive, "first late response");
        let competing = fixture.child(&tip, Kind::Archive, "concurrent late response");
        fixture.publish(&tip);
        let expected = competing.clone();
        interleave_next_publication(move |repo, branch| {
            repo.git(&[
                "update-ref",
                &format!("refs/heads/{branch}"),
                &expected,
                &tip,
            ])
            .unwrap();
        });
        let path = link::link_path(&fixture.store, "codex", "AB");
        let before_link = std::fs::read(&path).unwrap();
        let grown = format!(
            "{}{}{}",
            fixture.prefix,
            codex_user("new work"),
            codex_asst("answer")
        );
        assert!(
            fixture
                .settle(fixture.selected.clone(), grown.as_bytes())
                .is_err()
        );
        assert_eq!(fixture.repo.git(&["rev-parse", "HEAD"]).unwrap(), competing);
        assert_eq!(std::fs::read(path).unwrap(), before_link);
        assert_eq!(
            storage::materialize_at(fixture.repo.root(), &competing, meta::VIEW_FILE).unwrap(),
            storage::materialize_at(fixture.repo.root(), &fixture.source, meta::VIEW_FILE).unwrap()
        );
    }

    /// Materialized offsets address raw bytes, so decoding must not move the watermark.
    #[test]
    fn invalid_materialized_utf8_is_rejected_before_branch_publication() {
        use sha2::Digest as _;

        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let prefix = format!("{META}\n{}{}", codex_user("past work"), codex_asst("done"));
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            prefix.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        let head = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let mut lk = link();
        lk.baseline_bytes = Some(prefix.len() as u64);
        lk.baseline_hash = Some(hex::encode(sha2::Sha256::digest(prefix.as_bytes())));
        lk.materialized_from = Some(head.clone());
        let path = link::write(&s, &lk).unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut bytes = prefix.into_bytes();
        bytes.extend_from_slice(&[0xff, b'\n']);
        bytes.extend_from_slice(
            format!("{}{}", codex_user("new work"), codex_asst("done")).as_bytes(),
        );
        let error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            lk,
            &bytes,
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("UTF-8"), "{error:#}");
        assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap(), head);
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    /// A baseline written non-append (materialized mode) → refused (Policy).
    #[test]
    fn tampered_baseline_is_refused() {
        use sha2::Digest;
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let materialized = format!("{META}\n{}{}", codex_user("question"), codex_asst("answer"));
        let mut lk = link();
        lk.baseline_bytes = Some(materialized.len() as u64);
        lk.baseline_hash = Some(hex::encode(sha2::Sha256::digest(materialized.as_bytes())));
        // Tamper with the baseline region by swapping one word.
        let tampered = materialized.replacen("question", "X", 1);
        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            lk,
            tampered.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(code, ExitCode::Policy);
        assert_eq!(repo.commit_count(), 0, "a refusal leaves no commit at all");
    }

    /// Materialized baseline mode: settle only what was appended after the baseline, with turn
    /// ordinals continuing the branch history.
    #[test]
    fn baseline_mode_settles_only_the_appended_region() {
        use sha2::Digest;
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        // Record one ordinary turn first (native mode).
        let text = format!("{META}\n{}{}", codex_user("past turn"), codex_asst("reply"));
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            text.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(meta::read_at_ref(&repo, "HEAD").unwrap().turn, Some(1));

        // Materialize: the baseline is the content as of now, and one new turn grows after it.
        let mut lk = link();
        lk.baseline_bytes = Some(text.len() as u64);
        lk.baseline_hash = Some(hex::encode(sha2::Sha256::digest(text.as_bytes())));
        let grown = format!("{text}{}{}", codex_user("new work"), codex_asst("done"));
        // In the real flow `resume` persists this link with its baseline; settlement's watermark
        // CAS uses it as the expected value, so the disk has to hold it first.
        crate::domain::link::write(&s, &lk).unwrap();
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            lk.clone(),
            grown.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();
        let snap = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert_eq!(snap.turn, Some(2), "turn ordinals continue the history");
        // The link's baseline in the store advances to what settled (the in-memory `lk` is the
        // copy that was passed in, so it is not the one to read).
        let back = crate::domain::link::get(&s, "codex", "AB").unwrap();
        assert_eq!(back.baseline_bytes, Some(grown.len() as u64));
        assert_eq!(
            back.baseline_hash.as_deref(),
            Some(hex::encode(sha2::Sha256::digest(grown.as_bytes())).as_str())
        );
        assert_eq!(
            back.materialized_from.as_deref(),
            Some(repo.git(&["rev-parse", "HEAD"]).unwrap().trim())
        );
    }

    /// A slow-path resume starts from a materialized VIEW, which can be only a small projection of
    /// LOG and can contain envelopes inherited from another session. Settling its next turn must
    /// append to the committed evidence/projection instead of treating the runtime baseline as
    /// authoritative and re-minting all of its provenance.
    #[test]
    fn materialized_settlement_preserves_log_evidence_and_inherited_provenance() {
        use sha2::Digest;

        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let inherited_claim = format!("{}{}", meta::ID_PREFIX, "a".repeat(meta::ID_HEX_LEN));
        let branch_claim = format!("{}{}", meta::ID_PREFIX, "b".repeat(meta::ID_HEX_LEN));

        let inherited_visible = transcript::wrap_lines(
            &codex_user("inherited visible context"),
            "codex",
            &inherited_claim,
        );
        let hidden_log_event = transcript::wrap_lines(
            &codex_asst("hidden from VIEW by an earlier revert"),
            "codex",
            &inherited_claim,
        );
        let old_log = format!("{inherited_visible}{hidden_log_event}");
        let old_view = inherited_visible.clone();
        let inherited_id = storage::event_id(&inherited_visible).unwrap();
        let hidden_id = storage::event_id(&hidden_log_event).unwrap();

        storage::write_snapshot(repo.root(), &old_log, &old_view).unwrap();
        let mut snapshot = Meta::new(branch_claim.clone(), "codex".into(), "/repo/one".into());
        let ownership = crate::domain::session_privacy::SessionPrivacy::new(Some(
            crate::domain::session_privacy::AccountIdentity::new(
                "https://hub.test",
                "original-owner",
            )
            .unwrap(),
        ))
        .unwrap();
        snapshot.session_privacy = Some(ownership.clone());
        let fork_origin = crate::domain::session_privacy::ForkOrigin {
            commit: "f".repeat(40),
            context: crate::domain::session_privacy::ForkContext::Original,
            snapshot: None,
        };
        snapshot.fork_origin = Some(fork_origin.clone());
        snapshot.source_ref = Some("alice/photo@main#3".into());
        snapshot.source_commit = Some("f".repeat(40));
        snapshot.turn = Some(4);
        meta::write(repo.root(), &snapshot).unwrap();
        repo.add_all().unwrap();
        repo.commit("fork with a surgically reduced VIEW").unwrap();

        // This is what a cross-harness slow resume owns: a Claude rendering of HEAD VIEW under a
        // freshly minted runtime id. Its bytes deliberately do not equal the old Codex envelope.
        let runtime_id = "019c8f50-15a2-7e60-a9ce-c993712c9d42";
        let baseline = format!(
            "{{\"type\":\"user\",\"sessionId\":\"{runtime_id}\",\"uuid\":\"u1\",\"message\":{{\"role\":\"user\",\"content\":\"inherited visible context\"}}}}\n{{\"type\":\"assistant\",\"sessionId\":\"{runtime_id}\",\"uuid\":\"u2\",\"parentUuid\":\"u1\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"ready\"}}]}}}}\n"
        );
        let appended = format!(
            "{{\"type\":\"user\",\"sessionId\":\"{runtime_id}\",\"uuid\":\"u3\",\"parentUuid\":\"u2\",\"message\":{{\"role\":\"user\",\"content\":\"new work\"}}}}\n{{\"type\":\"assistant\",\"sessionId\":\"{runtime_id}\",\"uuid\":\"u4\",\"parentUuid\":\"u3\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"done\"}}]}}}}\n"
        );
        let grown = format!("{baseline}{appended}");
        let mut lk = Link::new("claude-code", runtime_id, Some(Path::new("/repo/one")));
        lk.agent = Some("photo".into());
        lk.branch = Some("main".into());
        lk.baseline_bytes = Some(baseline.len() as u64);
        lk.baseline_hash = Some(hex::encode(sha2::Sha256::digest(baseline.as_bytes())));

        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            lk,
            grown.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap();
        assert_eq!(code, ExitCode::Ok);

        let new_log = storage::materialize_at(repo.root(), "HEAD", meta::LOG_FILE).unwrap();
        let new_view = storage::materialize_at(repo.root(), "HEAD", meta::VIEW_FILE).unwrap();
        assert!(
            new_log.starts_with(&old_log),
            "the complete pre-resume LOG must remain the evidence prefix"
        );
        assert!(
            new_view.starts_with(&old_view),
            "the pre-resume VIEW envelopes must retain their original provenance"
        );
        assert!(
            new_log
                .lines()
                .any(|line| storage::event_id(&format!("{line}\n")).unwrap() == hidden_id),
            "an event hidden from VIEW by prior surgery must remain in LOG"
        );

        let first = format!("{}\n", new_log.lines().next().unwrap());
        assert_eq!(storage::event_id(&first).unwrap(), inherited_id);
        let first: transcript::Envelope = serde_json::from_str(first.trim_end()).unwrap();
        assert_eq!(first.session_id, inherited_claim);

        let last: transcript::Envelope =
            serde_json::from_str(new_log.lines().last().unwrap()).unwrap();
        assert_eq!(last.source, "claude-code");
        assert_eq!(last.session_id, branch_claim);
        let settled = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert_eq!(settled.runtime, "claude-code");
        assert_eq!(settled.session_privacy, Some(ownership));
        assert_eq!(settled.fork_origin, Some(fork_origin));
        assert_eq!(settled.source_ref.as_deref(), Some("alice/photo@main#3"));
        assert_eq!(settled.source_commit, Some("f".repeat(40)));
    }

    /// The main that `agit init` creates: its meta says `line: file`, and transcript input is
    /// refused.
    fn init_main_file_line(repo: &Repo) {
        std::fs::write(repo.root().join("AGENTS.md"), "# t\n").unwrap();
        meta::write(repo.root(), &Meta::new_file_line()).unwrap();
        storage::ensure_attributes(repo.root()).unwrap();
        repo.add_all().unwrap();
        repo.commit("agit: init (main file line)").unwrap();
    }

    fn seed_v0_session(repo: &Repo, live: &str) {
        let claim = meta::session_hash("/repo/one", live.as_bytes());
        let log = transcript::wrap_lines(live, "codex", &claim);
        let view = transcript::view_of_live(live, "codex").unwrap();
        let view = transcript::wrap_lines(&view, "codex", &claim);
        let mut snapshot = Meta::new(claim, "codex".into(), "/repo/one".into());
        snapshot.layout = meta::LayoutVersion::V0;
        snapshot.turn = Some(1);
        meta::write(repo.root(), &snapshot).unwrap();
        std::fs::write(repo.root().join(meta::LEGACY_LOG_FILE), log).unwrap();
        std::fs::write(repo.root().join(meta::LEGACY_VIEW_FILE), view).unwrap();
        repo.add_all().unwrap();
        repo.commit("legacy turn").unwrap();
    }

    #[test]
    fn ordinary_v0_settlement_preflights_dirty_user_namespace_before_writing() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let first = format!("{META}\n{}{}", codex_user("first"), codex_asst("answer"));
        seed_v0_session(&repo, &first);
        let head_before = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let legacy_before = std::fs::read(repo.root().join(meta::LEGACY_LOG_FILE)).unwrap();
        std::fs::write(repo.root().join(meta::LOG_FILE), "untracked user LOG\n").unwrap();
        std::fs::write(repo.root().join("memory.md"), "dirty shared bytes\n").unwrap();
        let status_before = repo
            .git(&["status", "--porcelain=v1", "--untracked-files=all"])
            .unwrap();
        let grown = format!("{first}{}{}", codex_user("second"), codex_asst("done"));

        let error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            grown.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("root paths"), "{error:#}");
        assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap(), head_before);
        assert_eq!(
            std::fs::read(repo.root().join(meta::LEGACY_LOG_FILE)).unwrap(),
            legacy_before
        );
        assert_eq!(
            std::fs::read_to_string(repo.root().join(meta::LOG_FILE)).unwrap(),
            "untracked user LOG\n"
        );
        assert_eq!(
            repo.git(&["status", "--porcelain=v1", "--untracked-files=all"])
                .unwrap(),
            status_before
        );
    }

    #[cfg(unix)]
    #[test]
    fn first_v1_turn_rejects_untracked_events_symlink_without_external_write() {
        use std::os::unix::fs::symlink;

        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        meta::write(
            repo.root(),
            &Meta::new_session_line("codex".into(), "/repo/one".into()),
        )
        .unwrap();
        repo.add_all().unwrap();
        repo.commit("newborn v1 session").unwrap();
        let head_before = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), repo.root().join(meta::EVENTS_DIR)).unwrap();
        let live = format!("{META}\n{}{}", codex_user("first"), codex_asst("answer"));

        let error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            live.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("symlink"), "{error:#}");
        assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap(), head_before);
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        assert!(!repo.root().join(meta::LOG_FILE).exists());
    }

    #[cfg(unix)]
    #[test]
    fn metadata_symlink_is_rejected_before_turn_storage_or_file_staging() {
        use std::os::unix::fs::symlink;

        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        meta::write(
            repo.root(),
            &Meta::new_session_line("codex".into(), "/repo/one".into()),
        )
        .unwrap();
        repo.add_all().unwrap();
        repo.commit("newborn v1 session").unwrap();
        let head_before = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(outside.path(), "outside meta bytes\n").unwrap();
        std::fs::remove_file(meta::path_in(repo.root())).unwrap();
        symlink(outside.path(), meta::path_in(repo.root())).unwrap();
        let live = format!("{META}\n{}{}", codex_user("first"), codex_asst("answer"));

        let turn_error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            live.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap_err();
        assert!(
            turn_error.to_string().contains("regular file"),
            "{turn_error:#}"
        );
        assert!(!repo.root().join(meta::LOG_FILE).exists());
        assert!(!repo.root().join(meta::EVENTS_DIR).exists());

        std::fs::write(repo.root().join("memory.md"), "shared\n").unwrap();
        let mut file_options = opts();
        file_options.message = Some("shared file".into());
        let file_error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            file_options,
            false,
            false,
        )
        .unwrap_err();
        assert!(
            file_error.to_string().contains("regular file"),
            "{file_error:#}"
        );
        assert!(
            repo.git(&["diff", "--cached", "--name-only"])
                .unwrap()
                .is_empty()
        );
        assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap(), head_before);
        assert_eq!(
            std::fs::read_to_string(outside.path()).unwrap(),
            "outside meta bytes\n"
        );
    }

    #[test]
    fn corrupt_head_meta_blocks_turn_and_file_commits_without_staging() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        meta::ensure_session_dir(repo.root()).unwrap();
        std::fs::write(
            meta::path_in(repo.root()),
            r#"{"layout":"v1","line":"session","session":"bad","runtime":"codex","cwd":"/repo/one","kind":"turn"}"#,
        )
        .unwrap();
        repo.add_all().unwrap();
        repo.commit("corrupt meta").unwrap();
        let head_before = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let live = format!("{META}\n{}{}", codex_user("first"), codex_asst("answer"));

        let turn_error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            live.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap_err();
        assert!(
            turn_error.to_string().contains("metadata"),
            "{turn_error:#}"
        );

        std::fs::write(repo.root().join("memory.md"), "shared\n").unwrap();
        let mut file_options = opts();
        file_options.message = Some("shared file".into());
        let file_error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            file_options,
            false,
            false,
        )
        .unwrap_err();
        assert!(
            file_error.to_string().contains("metadata"),
            "{file_error:#}"
        );
        assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap(), head_before);
        assert!(
            repo.git(&["diff", "--cached", "--name-only"])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            std::fs::read_to_string(repo.root().join("memory.md")).unwrap(),
            "shared\n"
        );
    }

    #[test]
    fn missing_head_meta_blocks_turn_and_file_commits_without_v0_fallback() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        std::fs::write(repo.root().join("README.md"), "foreign history\n").unwrap();
        repo.add_all().unwrap();
        repo.commit("missing meta").unwrap();
        let head_before = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let live = format!("{META}\n{}{}", codex_user("first"), codex_asst("answer"));

        let turn_error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            live.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap_err();
        assert!(turn_error.to_string().contains("has no"), "{turn_error:#}");

        std::fs::write(repo.root().join(meta::LOG_FILE), "user LOG bytes\n").unwrap();
        let mut file_options = opts();
        file_options.message = Some("must not default to v0".into());
        let file_error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            file_options,
            false,
            false,
        )
        .unwrap_err();
        assert!(file_error.to_string().contains("has no"), "{file_error:#}");
        assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap(), head_before);
        assert!(
            repo.git(&["diff", "--cached", "--name-only"])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            std::fs::read_to_string(repo.root().join(meta::LOG_FILE)).unwrap(),
            "user LOG bytes\n"
        );
    }

    /// While the main checkout sits on a v0 main and the root still holds ignored user files,
    /// the v1 branch being settled gets its own worktree: the main checkout's bytes and both refs
    /// stay unchanged. An implementation that still serves a branch by switching the main
    /// checkout either overwrites the user's files or fails here.
    #[test]
    fn an_existing_v1_branch_never_touches_the_primary_checkout() {
        let (_d, repo) = setup_repo();
        let mut legacy = Meta::new_file_line();
        legacy.layout = meta::LayoutVersion::V0;
        meta::write(repo.root(), &legacy).unwrap();
        std::fs::write(repo.root().join(".gitignore"), "LOG\n").unwrap();
        repo.add_all().unwrap();
        repo.commit("v0 main").unwrap();

        repo.git(&["switch", "-c", "v1"]).unwrap();
        storage::write_snapshot(repo.root(), "", "").unwrap();
        meta::write(repo.root(), &Meta::new_file_line()).unwrap();
        repo.add_all().unwrap();
        repo.commit("v1 target").unwrap();
        let v1_before = repo.git(&["rev-parse", "refs/heads/v1"]).unwrap();
        repo.switch("main").unwrap();
        let main_before = repo.git(&["rev-parse", "refs/heads/main"]).unwrap();
        std::fs::write(repo.root().join(meta::LOG_FILE), "ignored user bytes\n").unwrap();

        let checkout = checkout_for_settlement(&repo, "alice/photo", "v1")
            .unwrap()
            .unwrap();
        assert!(checkout.is_linked_worktree());
        assert_eq!(checkout.current_branch().as_deref(), Some("v1"));
        assert_eq!(repo.current_branch().as_deref(), Some("main"));
        assert_eq!(
            std::fs::read_to_string(repo.root().join(meta::LOG_FILE)).unwrap(),
            "ignored user bytes\n"
        );
        assert_eq!(
            repo.git(&["rev-parse", "refs/heads/main"]).unwrap(),
            main_before
        );
        assert_eq!(
            repo.git(&["rev-parse", "refs/heads/v1"]).unwrap(),
            v1_before
        );
    }

    #[test]
    fn failed_v0_turn_checkout_rolls_back_exactly_and_can_retry() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let mut legacy = Meta::new_session_line("codex".into(), "/repo/one".into());
        legacy.layout = meta::LayoutVersion::V0;
        meta::write(repo.root(), &legacy).unwrap();
        std::fs::write(repo.root().join(meta::LEGACY_LOG_FILE), "").unwrap();
        std::fs::write(repo.root().join(meta::LEGACY_VIEW_FILE), "").unwrap();
        repo.add_all().unwrap();
        repo.commit("legacy newborn session").unwrap();

        let head_before = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let status_before = repo
            .git(&["status", "--porcelain", "--untracked-files=all"])
            .unwrap();
        let live = format!("{META}\n{}{}", codex_user("first"), codex_asst("answer"));

        super::super::plumbing::fail_next_checkout_postflight();
        let error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            live.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("rolled back"), "{error:#}");
        assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap(), head_before);
        assert_eq!(
            repo.git(&["status", "--porcelain", "--untracked-files=all"])
                .unwrap(),
            status_before
        );
        assert!(repo.root().join(meta::LEGACY_LOG_FILE).is_file());
        assert!(repo.root().join(meta::LEGACY_VIEW_FILE).is_file());
        assert!(!repo.root().join(meta::LOG_FILE).exists());
        assert!(!repo.root().join(meta::VIEW_FILE).exists());
        assert!(!repo.root().join(meta::EVENTS_DIR).exists());

        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            live.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap();
        assert_eq!(code, ExitCode::Ok);
        assert_ne!(repo.git(&["rev-parse", "HEAD"]).unwrap(), head_before);
        assert_eq!(
            meta::read_at_ref(&repo, "HEAD").unwrap().layout,
            meta::LayoutVersion::V1
        );
        assert!(repo.git(&["status", "--porcelain"]).unwrap().is_empty());
        assert!(!repo.root().join(meta::LEGACY_LOG_FILE).exists());
        assert!(!repo.root().join(meta::LEGACY_VIEW_FILE).exists());
    }

    /// A file line: the form is written in meta, and transcript input is refused.
    #[test]
    fn file_line_branch_refuses_turn_commits() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        init_main_file_line(&repo);
        assert!(meta::read_at_ref(&repo, "HEAD").unwrap().is_file_line());

        let text = format!("{META}\n{}{}", codex_user("question"), codex_asst("answer"));
        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            text.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap();
        assert_eq!(code, ExitCode::Precondition, "a file line refuses turns");
    }

    /// The regression test for the W1 deadlock.
    ///
    /// `agit import -b <branch>` after `agit init --seed`: the new branch grows off main's head
    /// and inherits that `line: file` meta byte for byte. An implementation that infers the form
    /// from "is there a session file" takes it for a file line and refuses it (exit code 4),
    /// which blocks the whole main flow. The form is declared by the branch itself instead — born
    /// writing `line: session`, with the identity claimed only at the first settled turn.
    #[test]
    fn a_session_branch_born_off_the_file_line_accepts_its_first_turn() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        init_main_file_line(&repo);
        repo.git(&["branch", "e2e"]).unwrap();
        repo.switch("e2e").unwrap();
        // What import does when it creates a branch: declare the form, leave the identity empty.
        meta::write(
            repo.root(),
            &Meta::new_session_line("codex".into(), "/repo/one".into()),
        )
        .unwrap();
        repo.add_all().unwrap();
        repo.commit("agit: claim session line e2e").unwrap();

        let mut lk = link();
        lk.branch = Some("e2e".into());
        let text = format!(
            "{META}\n{}{}",
            codex_user("verify staging"),
            codex_asst("passes")
        );
        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "e2e",
            lk,
            text.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap();

        assert_eq!(code, ExitCode::Ok, "a session line accepts its first turn");
        let head = meta::read_at_ref(&repo, "refs/heads/e2e").unwrap();
        assert!(head.is_session_line());
        assert!(
            meta::is_bare_id(&head.session),
            "the first turn claims the identity on the spot: {}",
            head.session
        );
        assert_eq!(head.turn, Some(1));
        // This settlement leaves main's form untouched.
        assert!(
            meta::read_at_ref(&repo, "refs/heads/main")
                .unwrap()
                .is_file_line()
        );
    }

    /// A v1 session puts the sequences in the root LOG/VIEW and the envelopes in events; meta
    /// stays under session/.
    #[test]
    fn the_session_triplet_lands_under_session_dir() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let text = format!("{META}\n{}{}", codex_user("question"), codex_asst("answer"));
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            text.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();

        let tracked = repo.ls_tree("HEAD");
        assert!(
            tracked.contains(&"session/meta.json".to_string()),
            "{tracked:?}"
        );
        assert!(tracked.contains(&meta::LOG_FILE.to_string()), "{tracked:?}");
        assert!(
            tracked.contains(&meta::VIEW_FILE.to_string()),
            "{tracked:?}"
        );
        assert!(
            tracked.iter().any(|p| p.starts_with("events/")),
            "{tracked:?}"
        );
        assert!(
            tracked.contains(&meta::ATTRS_FILE.to_string()),
            "{tracked:?}"
        );
        assert!(
            !tracked.contains(&meta::LEGACY_LOG_FILE.to_string()),
            "{tracked:?}"
        );
        assert!(
            !tracked.contains(&meta::LEGACY_VIEW_FILE.to_string()),
            "{tracked:?}"
        );
        assert!(
            !tracked.iter().any(|p| matches!(
                p.as_str(),
                "snapshot.json" | "transcript.jsonl" | "view.jsonl"
            )),
            "no file of the legacy layout may appear again: {tracked:?}"
        );
    }

    /// Settling writes the cwd into the link.
    ///
    /// `agit import` prints the line "working dir: filled in when a version is recorded", and
    /// settlement is what makes good on it: claude-code's index yields no cwd, so without this
    /// the link stays empty and every zero-argument command after an import (they resolve their
    /// context from the cwd) breaks.
    #[test]
    fn settling_fills_in_the_links_working_dir() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let mut lk = link();
        lk.cwd = None; // the real shape right after an import
        let text = format!("{META}\n{}{}", codex_user("question"), codex_asst("answer"));
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            lk,
            text.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();

        let back = crate::domain::link::get(&s, "codex", "AB").unwrap();
        let cwd = back.cwd.expect("settling must write the cwd into the link");
        assert!(!cwd.is_empty());
        // The cwd stated in the transcript is more trustworthy than the process's current dir.
        assert_eq!(cwd, "/repo/one");
        // The meta records the same cwd (the authority on "which project this memory belongs
        // to").
        assert_eq!(meta::read_at_ref(&repo, "HEAD").unwrap().cwd, "/repo/one");
    }

    /// A `-m` file commit on the file line does not turn it into a session line (the two forms
    /// never convert).
    #[test]
    fn a_file_commit_never_flips_the_line() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        init_main_file_line(&repo);

        std::fs::write(
            repo.root().join("memory.md"),
            "decision: refunds go async\n",
        )
        .unwrap();
        let mut o = opts();
        o.message = Some("memory: refund conclusion".into());
        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            o,
            false,
            false,
        )
        .unwrap();
        assert_eq!(code, ExitCode::Ok);

        let head = meta::read_at_ref(&repo, "HEAD").unwrap();
        assert!(head.is_file_line(), "a file commit keeps the form");
        assert_eq!(head.kind, Kind::File);
    }

    /// `-m` on the file line needs no session link: `main` never claims a session, and treating
    /// "no link" as an error would leave the merge agent as the only way to change shared files.
    /// The test is **the form the branch tip declares** — a session line with no link is still a
    /// session line with no link, and this path is not a way around that.
    #[test]
    fn a_file_line_takes_a_message_commit_without_a_session_link() {
        let (_h, repo) = setup_repo();
        init_main_file_line(&repo);
        let dir = repo.root().to_path_buf();

        assert!(
            file_line_target(&dir, "alice/photo", "main", false, "t").is_none(),
            "without -m there is no file commit to make"
        );
        assert!(
            file_line_target(&dir, "alice/photo", "ghost", true, "t").is_none(),
            "a branch that does not exist is not a file line"
        );

        // A session line (grown off main, with meta declaring session) does not take this path.
        repo.git(&["branch", "work", "main"]).unwrap();
        let claim = format!("{}{}", meta::ID_PREFIX, "a".repeat(meta::ID_HEX_LEN));
        let session = Meta::new(claim, "codex".into(), "/repo/one".into());
        let head = repo.git(&["rev-parse", "refs/heads/work"]).unwrap();
        let edits = vec![(
            meta::FILE.to_owned(),
            Some(meta::to_text(&session).unwrap().into_bytes()),
        )];
        let tree = super::super::plumbing::tree_apply_owned(&repo, &head, edits).unwrap();
        let commit =
            super::super::plumbing::commit_tree(&repo, &tree, &[&head], "session").unwrap();
        repo.git(&["update-ref", "refs/heads/work", &commit])
            .unwrap();
        assert!(
            file_line_target(&dir, "alice/photo", "work", true, "t").is_none(),
            "a session line with no link is still a session line with no link"
        );

        let target = file_line_target(&dir, "alice/photo", "main", true, "t")
            .expect("a file line plus -m is what takes this path");
        assert!(matches!(target, Target::FileLine { ref branch, .. } if branch == "main"));

        std::fs::write(repo.root().join("README.md"), "# photo\n").unwrap();
        let mut o = opts();
        o.message = Some("docs: add README".into());
        let code = settle_file_line(&dir, "alice/photo", "main", "alice", o).unwrap();
        assert_eq!(code, ExitCode::Ok);
        let head = meta::read_at_ref(&repo, "refs/heads/main").unwrap();
        assert!(head.is_file_line(), "the file line's form is unchanged");
        assert_eq!(
            repo.show_raw("refs/heads/main", "README.md").as_deref(),
            Some("# photo\n")
        );
        assert_eq!(
            repo.git(&["log", "-1", "--format=%s %an", "refs/heads/main"])
                .unwrap()
                .trim(),
            "docs: add README alice"
        );
    }

    #[test]
    fn v1_file_commits_preserve_user_attributes_and_repair_managed_blocks() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        init_main_file_line(&repo);

        for (message, user_rules) in [
            ("add binary rule", "*.bin binary\n"),
            ("replace binary rule", "*.dat binary\n"),
            ("remove binary rule", ""),
        ] {
            std::fs::write(repo.root().join(meta::ATTRS_FILE), user_rules).unwrap();
            let mut options = opts();
            options.message = Some(message.into());
            options.paths = vec![meta::ATTRS_FILE.into()];
            let code = settle_bytes(
                &s,
                &repo,
                "alice/photo",
                "main",
                link(),
                b"",
                "alice",
                options,
                false,
                false,
            )
            .unwrap();
            assert_eq!(code, ExitCode::Ok);
            let committed = repo.show_raw("HEAD", meta::ATTRS_FILE).unwrap();
            assert_eq!(
                committed,
                storage::attributes_text_strict(Some(user_rules)).unwrap()
            );
        }
        let committed = repo.show_raw("HEAD", meta::ATTRS_FILE).unwrap();
        assert!(!committed.contains("*.bin binary"));
        assert!(!committed.contains("*.dat binary"));
        assert!(committed.contains("events/**  -text -merge -diff"));
    }

    #[test]
    fn v1_file_commit_rejects_tampered_attribute_markers_before_staging() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        init_main_file_line(&repo);
        let malformed = "# agit:storage-v1 defaults begin\n*.bin binary\n";
        std::fs::write(repo.root().join(meta::ATTRS_FILE), malformed).unwrap();

        let mut options = opts();
        options.message = Some("must fail".into());
        options.paths = vec![meta::ATTRS_FILE.into()];
        let error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            options,
            false,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("has no end marker"), "{error:#}");
        assert!(
            repo.git(&["diff", "--cached", "--name-only"])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            std::fs::read_to_string(repo.root().join(meta::ATTRS_FILE)).unwrap(),
            malformed
        );
    }

    #[test]
    fn settling_a_turn_preserves_staged_user_attribute_edits() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let first = format!("{META}\n{}{}", codex_user("first"), codex_asst("answer"));
        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            first.as_bytes(),
            "alice",
            opts(),
            true,
            false,
        )
        .unwrap();

        let user_attributes = "*.bin binary\n";
        std::fs::write(repo.root().join(meta::ATTRS_FILE), user_attributes).unwrap();
        repo.git(&["add", "--", meta::ATTRS_FILE]).unwrap();
        let staged_before = repo
            .git(&["diff", "--cached", "--", meta::ATTRS_FILE])
            .unwrap();
        let grown = format!("{first}{}{}", codex_user("second"), codex_asst("done"));

        settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            grown.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap();
        assert_eq!(meta::read_at_ref(&repo, "HEAD").unwrap().turn, Some(2));
        assert_eq!(
            std::fs::read_to_string(repo.root().join(meta::ATTRS_FILE)).unwrap(),
            user_attributes
        );
        assert_eq!(
            repo.git(&["diff", "--cached", "--", meta::ATTRS_FILE])
                .unwrap(),
            staged_before
        );
        assert!(
            !repo
                .show_raw("HEAD", meta::ATTRS_FILE)
                .unwrap()
                .contains("*.bin binary")
        );
    }

    #[test]
    fn first_v1_turn_normalizes_each_dirty_attribute_layer_without_losing_user_diffs() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        let first = format!("{META}\n{}{}", codex_user("first"), codex_asst("answer"));
        let committed = "*.committed binary\n";
        std::fs::write(repo.root().join(meta::ATTRS_FILE), committed).unwrap();
        seed_v0_session(&repo, &first);

        let staged = "*.staged binary\n";
        std::fs::write(repo.root().join(meta::ATTRS_FILE), staged).unwrap();
        repo.git(&["add", "--", meta::ATTRS_FILE]).unwrap();
        let worktree = "*.worktree binary\n";
        std::fs::write(repo.root().join(meta::ATTRS_FILE), worktree).unwrap();
        assert_eq!(
            repo.git(&["status", "--short", "--", meta::ATTRS_FILE])
                .unwrap(),
            "MM .gitattributes"
        );

        let grown = format!("{first}{}{}", codex_user("second"), codex_asst("done"));
        let old_head = repo.git(&["rev-parse", "HEAD"]).unwrap();
        super::super::plumbing::fail_next_checkout_postflight();
        let error = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            grown.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("rolled back"), "{error:#}");
        assert_eq!(repo.git(&["rev-parse", "HEAD"]).unwrap(), old_head);
        assert_eq!(
            repo.git_bytes_result(&["show", &format!(":{}", meta::ATTRS_FILE)])
                .unwrap(),
            staged.as_bytes()
        );
        assert_eq!(
            std::fs::read(repo.root().join(meta::ATTRS_FILE)).unwrap(),
            worktree.as_bytes()
        );

        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            grown.as_bytes(),
            "alice",
            opts(),
            false,
            false,
        )
        .unwrap();
        assert_eq!(code, ExitCode::Ok);
        assert_eq!(
            meta::read_at_ref(&repo, "HEAD").unwrap().layout,
            meta::LayoutVersion::V1
        );
        assert_eq!(
            repo.show_raw("HEAD", meta::ATTRS_FILE).unwrap(),
            storage::attributes_text_strict(Some(committed)).unwrap()
        );
        assert_eq!(
            repo.git_bytes_result(&["show", &format!(":{}", meta::ATTRS_FILE)])
                .unwrap(),
            storage::attributes_text_strict(Some(staged))
                .unwrap()
                .into_bytes()
        );
        assert_eq!(
            std::fs::read_to_string(repo.root().join(meta::ATTRS_FILE)).unwrap(),
            storage::attributes_text_strict(Some(worktree)).unwrap()
        );
        assert_eq!(
            repo.git(&["status", "--short", "--", meta::ATTRS_FILE])
                .unwrap(),
            "MM .gitattributes",
            "the original staged and unstaged user-rule differences must remain"
        );
    }

    #[test]
    fn file_commit_pathspec_ancestors_cannot_stage_managed_storage() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        init_main_file_line(&repo);
        std::fs::write(repo.root().join("memory.md"), "shared\n").unwrap();
        std::fs::write(repo.root().join(meta::LOG_FILE), "tampered\n").unwrap();
        std::fs::create_dir_all(repo.root().join("events/a/b/c/d")).unwrap();
        std::fs::write(
            repo.root()
                .join("events/a/b/c/d/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            "tampered\n",
        )
        .unwrap();

        let mut options = opts();
        options.message = Some("shared only".into());
        options.paths = vec![".".into(), "session".into()];
        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            options,
            false,
            false,
        )
        .unwrap();
        assert_eq!(code, ExitCode::Ok);

        let paths = repo.ls_tree("HEAD");
        assert!(paths.contains(&"memory.md".to_owned()), "{paths:?}");
        assert!(!paths.contains(&meta::LOG_FILE.to_owned()), "{paths:?}");
        assert!(
            !paths.iter().any(|path| path.starts_with("events/")),
            "{paths:?}"
        );
        assert_eq!(meta::read_at_ref(&repo, "HEAD").unwrap().kind, Kind::File);
    }

    #[test]
    fn v0_file_commit_keeps_new_v1_names_as_user_files() {
        let (_d, s) = store();
        let (_h, repo) = setup_repo();
        let mut snapshot = Meta::new_file_line();
        snapshot.layout = meta::LayoutVersion::V0;
        meta::write(repo.root(), &snapshot).unwrap();
        std::fs::write(repo.root().join(meta::LOG_FILE), "user log\n").unwrap();
        std::fs::write(repo.root().join(meta::VIEW_FILE), "user view\n").unwrap();
        std::fs::create_dir_all(repo.root().join(meta::EVENTS_DIR)).unwrap();
        std::fs::write(repo.root().join("events/user.txt"), "user event data\n").unwrap();
        std::fs::write(repo.root().join(meta::ATTRS_FILE), "*.bin binary\n").unwrap();
        repo.add_all().unwrap();
        repo.commit("legacy file line").unwrap();

        std::fs::write(repo.root().join(meta::LOG_FILE), "updated user log\n").unwrap();
        let mut options = opts();
        options.message = Some("update legacy shared names".into());
        options.paths = vec![".".into()];
        let code = settle_bytes(
            &s,
            &repo,
            "alice/photo",
            "main",
            link(),
            b"",
            "alice",
            options,
            false,
            false,
        )
        .unwrap();
        assert_eq!(code, ExitCode::Ok);
        assert_eq!(
            repo.show_raw("HEAD", meta::LOG_FILE).unwrap(),
            "updated user log\n"
        );
        assert_eq!(
            repo.show_raw("HEAD", "events/user.txt").unwrap(),
            "user event data\n"
        );
        assert_eq!(
            meta::read_at_ref(&repo, "HEAD").unwrap().layout,
            meta::LayoutVersion::V0
        );
    }
}
