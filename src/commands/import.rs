//! `agit import` — adopt an existing session and record the version that opens its history.
//!
//! # One command, not two
//!
//! "put this session under version control" is one intent. Split across two commands (`import`
//! writes the link, `commit -n <name>` records the version), the state in between — a link with
//! no version — means nothing to the user; nobody wants to stop there. So the name is given here
//! and the version is recorded here:
//!
//! ```text
//! agit import <session-id> --from <runtime> --into <owner>/photo@<branch>
//! ```
//!
//! The version half calls [`super::commit::record_at`] directly — the same code path as
//! `agit commit`, so the two produce byte-identical snapshots.
//!
//! # By session id only, never a bulk import
//!
//! Of 18858 sessions on this machine, 18745 are the residue of automated batch runs. Importing
//! everything makes an agent's "memory" meaningless — it is the few stretches of work you picked,
//! not whatever happens to be on disk.
//!
//! # Finding candidates still does not open a transcript
//!
//! "an operation that scales with the number of sessions must not parse a transcript" has not
//! loosened (see the module docs of [`crate::domain::meta`]): resolving an id and listing the
//! candidates under this directory both go through the runtime index and the store links. What is
//! loose is only what happens **after the pick** — parsing that one session once is the cost
//! recording a version owes anyway, and it does not scale with how many sessions are on disk.
//!
//! # It still does not copy the session
//!
//! The store holds links only (see [`crate::domain::link`]), so after an import the original
//! session keeps growing and the link keeps pointing at it. The second copy of the content lives
//! in the repo, produced by the version-recording step.
//!
//! # `--link-only`
//!
//! Recording a version needs an account name (the `<owner>/` of the repo path and the commit's
//! user.name/email all come from the credentials), so the default path requires being signed in.
//! `--link-only` writes an unclaimed link offline. Recording its opening version requires another
//! `agit import` with an explicit repository and session branch; an unclaimed link cannot borrow
//! repository ownership from the current account. The shared file line cannot receive session turns.

use super::CmdResult;
use crate::domain::link::{self, Link};
use crate::domain::repo::{self, Repo};
use crate::domain::store::Store;
use crate::infra::config;
#[cfg(windows)]
use crate::ui::quote_powershell_argument as powershell_selection_arg;
use crate::{ExitCode, adapter, ui};
use anyhow::Context as _;
use clap::Args as ClapArgs;
use std::path::{Path, PathBuf};

mod lineage;

/// Whether `git check-ref-format` accepts `name` (as a branch name with `branch`). Git rejects a
/// full ref name with status 1 and a branch name with status 128. The shell that starts Git can
/// exit with one of those statuses when Git itself cannot run, so a rejection counts only when
/// the same Git then answers `--version`; anything else stays an ordinary failure, and a Git that
/// cannot run is never reported as a bad name from the command line.
fn ref_format_accepts(repo: &Repo, name: &str, branch: bool) -> crate::Result<bool> {
    let (args, rejected): (&[&str], i32) = if branch {
        (&["check-ref-format", "--branch", name], 128)
    } else {
        (&["check-ref-format", name], 1)
    };
    match repo.git_status_local(args)?.0 {
        Some(0) => Ok(true),
        Some(code) if code == rejected && repo.git_status_local(&["--version"])?.0 == Some(0) => {
            Ok(false)
        }
        other => {
            anyhow::bail!("git check-ref-format could not check `{name}` (exit status {other:?})")
        }
    }
}

#[derive(ClapArgs)]
pub struct Args {
    /// Session id or prefix; omitted: list candidates for an explicit interactive choice.
    #[arg(value_name = "session")]
    pub session: Option<String>,

    /// Import one validated offline Doubao Work bundle into an explicit destination.
    #[arg(long, value_name = "directory", requires_all = ["from", "repo", "independent"], conflicts_with_all = ["session", "link_only", "privacy", "propose_lineage", "onto", "max_executions"])]
    pub bundle: Option<PathBuf>,

    /// Adopt into this agent — the first version lands under this name
    #[arg(short = 'n', long = "name", value_name = "agent")]
    pub name: Option<String>,

    /// Which runtime to look in (default: all). Pi and OMP (oh-my-pi) support either --from pi or --from omp.
    #[arg(long, value_name = "runtime")]
    pub from: Option<String>,

    /// Link only, no version yet. Works offline; import again with an explicit target to record
    #[arg(long)]
    pub link_only: bool,

    /// Destination target: `owner/repo@branch` (legacy `--repo owner/repo -b branch` accepted).
    #[arg(long = "into", alias = "repo", value_name = "owner/repo@branch")]
    pub repo: Option<String>,

    /// Branch to claim onto (session line). Required for a fresh claim — sessions
    /// must never land on `main` (the file line) by accident.
    #[arg(short = 'b', long, value_name = "branch")]
    pub branch: Option<String>,

    /// Lineage: hang behind an existing commit (when the transcript extends its prefix).
    #[arg(long, value_name = "ref")]
    pub onto: Option<String>,

    /// Inspect verified local lineage candidates without adopting or changing the native session.
    #[arg(long, long_help = "Inspect verified local lineage candidates without adopting or changing the native session. Inspecting an existing repository requires Git with NUL-framed worktree output (normally Git 2.36 or newer); unsupported output is reported as git_worktree_format without falling back to ambiguous paths.", requires_all = ["session", "from", "repo"], conflicts_with_all = ["onto", "link_only", "privacy", "name", "independent"])]
    pub propose_lineage: bool,

    /// Explicitly import without selecting a prior session history as the base.
    #[arg(long, conflicts_with_all = ["onto", "link_only", "propose_lineage"])]
    pub independent: bool,

    /// Save at most this many completed Codex or Claude Code executions. Repeat to continue.
    #[arg(long, requires_all = ["from", "session", "repo"], conflicts_with_all = ["link_only", "propose_lineage", "privacy"])]
    pub max_executions: Option<std::num::NonZeroUsize>,

    /// Adopt a privacy-scrubbed COPY instead of the live transcript: secrets →
    /// [redacted:<rule>], home dir / username / hostname / public IPs get stable
    /// pseudonyms. The copy is a new session id and does not follow the original
    /// as it grows (re-run to refresh). claude-code only; other runtimes:
    /// `agit export <ref> --redact`.
    #[arg(long)]
    pub privacy: bool,

    /// Mark the imported history with a milestone, on its last settled turn unless
    /// `--milestone-turn` names another
    #[arg(long, value_name = "text", conflicts_with_all = ["link_only", "propose_lineage"])]
    pub milestone: Option<String>,

    /// The turn (`#n` on the destination branch) that carries `--milestone`
    #[arg(long, value_name = "n", requires = "milestone", value_parser = clap::value_parser!(u32).range(1..))]
    pub milestone_turn: Option<u32>,

    /// A project opens this branch for its capture of the session; the line records that, so the
    /// project's capture rule applies to it whatever its name and wherever it is read.
    #[arg(long, hide = true, conflicts_with_all = ["link_only", "propose_lineage"])]
    pub project_capture: bool,
}

/// The session that was found. All three fields come from the runtime index; **no transcript is
/// opened**.
struct Found {
    runtime: &'static str,
    session_id: String,
    cwd: Option<String>,
}

/// The result of looking for a session.
enum Pick {
    One(Found),
    /// The reason is already printed; exit with this code.
    Explained(ExitCode),
}

pub fn run(args: Args) -> CmdResult {
    run_with_output(args, false)
}

/// Target selection precedes storage migration and adoption.
pub fn needs_readonly_startup(args: &Args) -> bool {
    args.propose_lineage || args.session.is_none() || !args.link_only
}

/// `--into` with its repository spelled as that repository's checkout spells it, so the lineage
/// check, the permission check, the directory and the session's records all use one spelling.
/// Anything that is not `<owner>/<repo>[@...]` is left for the checks that refuse it.
fn spelled_destination(raw: &str) -> String {
    let (slug, rest) = raw.split_at(raw.find('@').unwrap_or(raw.len()));
    match super::parse_slug(slug) {
        Ok((owner, name)) => format!(
            "{owner}/{}{rest}",
            super::checkout_spelling(&owner, &name).unwrap_or(name)
        ),
        Err(_) => raw.to_owned(),
    }
}

pub fn run_with_output(mut args: Args, json: bool) -> CmdResult {
    let observation = match &args.bundle {
        Some(path) => {
            anyhow::ensure!(
                args.from.as_deref().map(adapter::normalize).transpose()? == Some("doubao-work"),
                "--bundle requires --from doubao-work"
            );
            anyhow::ensure!(
                args.independent
                    && !args.link_only
                    && !args.privacy
                    && !args.propose_lineage
                    && args.onto.is_none()
                    && args.max_executions.is_none()
                    && args.session.is_none(),
                "--bundle requires an independent offline import"
            );
            let destination = crate::commands::target::parse(
                args.repo
                    .as_deref()
                    .context("--bundle requires an explicit --into destination")?,
            )?;
            anyhow::ensure!(
                destination
                    .repo
                    .as_deref()
                    .is_some_and(|repo| super::parse_slug(repo).is_ok())
                    && (destination.base.is_some() || args.branch.is_some()),
                "--bundle requires an explicit owner/repo and branch"
            );
            let observation = crate::adapter::doubao_work::load_bundle(path)?;
            args.session = Some(observation.id.clone());
            Some(observation)
        }
        None => None,
    };
    args.repo = args.repo.as_deref().map(spelled_destination);
    if args.propose_lineage {
        return lineage::preview(&args, json);
    }
    let deferred_startup = needs_readonly_startup(&args);
    if args.privacy && !args.link_only && args.onto.is_none() && !args.independent {
        ui::error(
            "--privacy requires an explicit --onto or --independent choice before creating a copy",
        );
        return Ok(ExitCode::Usage);
    }
    let mut args = args;
    let mut selected = observation.as_ref().map(|observation| Found {
        runtime: "doubao-work",
        session_id: observation.id.clone(),
        cwd: None,
    });
    // A bare import is a request to choose, not a request to guess. The TUI fills in the same
    // explicit session and destination arguments the command accepts, then leaves the alternate
    // screen before this function reaches any precondition or write below. Explicit lineage
    // decisions bypass this picker.
    if wants_tui(&args) {
        match crate::tui::should_enter() {
            crate::tui::Verdict::Enter => {
                let cwd = std::env::current_dir()?;
                let Some(picked) = crate::tui::screens::adopt::pick(&cwd)? else {
                    return Ok(ExitCode::Ok);
                };
                selected = Some(Found {
                    runtime: adapter::normalize(&picked.runtime)?,
                    session_id: picked.session_id.clone(),
                    cwd: picked.cwd,
                });
                args.session = Some(picked.session_id);
                args.from = Some(picked.runtime);
                args.link_only = picked.link_only;
                if let Some((slug, branch)) = picked.destination {
                    args.repo = Some(format!("{slug}@{branch}"));
                }
            }
            crate::tui::Verdict::Explain(note) => crate::tui::warn_skipped(&note),
            crate::tui::Verdict::NoTerminal => return Ok(ExitCode::Interactive),
            crate::tui::Verdict::Skip => {}
        }
    }

    if args.session.is_none() {
        let store = Store::at(std::env::current_dir()?.join(config::store_root()?));
        match pick_here_with_preview(&store, &args, false)? {
            Pick::One(found) => {
                args.session = Some(found.session_id);
                args.from = Some(found.runtime.into());
            }
            Pick::Explained(code) => return Ok(code),
        }
    }

    let mut accepted = None;
    let mut same_claim = None;
    if !args.link_only && args.onto.is_none() && !args.independent {
        match lineage::choose(&mut args, json)? {
            lineage::Decision::Stop(code) => return Ok(code),
            lineage::Decision::SameClaim(selected) => same_claim = Some(*selected),
            lineage::Decision::Apply(selected) => accepted = Some(*selected),
        }
    }
    if !args.link_only && accepted.is_none() {
        lineage::verify_git_routing()?;
    }

    // ── 1. Ask the preconditions first, then touch the disk ──
    //
    // Recording a version needs an account name, and import records one by default. Finding out
    // that sign-in fails only after the link is written leaves the user with a half-made thing —
    // adopted but with no version — which is exactly the state this command must never leave
    // behind.
    let owner = if args.link_only {
        None
    } else {
        match super::commit::owner_for_recording(false)? {
            Some(o) => Some(o),
            None => {
                ui::hint(
                    "adopt without versioning (works offline): agit import <session-id> --link-only",
                );
                return Ok(ExitCode::Usage);
            }
        }
    };

    if let Some(n) = &args.name {
        crate::input_argument(repo::valid_name(n))?;
    }

    let store = match &accepted {
        Some(selected) => selected.store(),
        None => Store::at(config::store_root()?),
    };

    // ── 2. Find that session ──
    let picked = if let Some(selected) = &accepted {
        Pick::One(selected.found())
    } else if let Some(found) = selected {
        Pick::One(found)
    } else {
        match &args.session {
            Some(sel) if sel == "@" => {
                ui::error(
                    "import requires a native session id; `@` does not infer the current runtime session.",
                );
                ui::hint(
                    "use `agit import <session-id> --from <runtime> --into <owner>/<repo>@<branch>`, or choose a session in the interactive import picker",
                );
                return Ok(ExitCode::Usage);
            }
            Some(sel) => by_selector(sel, args.from.as_deref())?,
            None => pick_here(&store, &args)?,
        }
    };
    let found = match picked {
        Pick::One(f) => f,
        Pick::Explained(code) => return Ok(code),
    };
    let other_conversation = warn_other_conversation(found.runtime, &found.session_id);
    if args.max_executions.is_some() && !matches!(found.runtime, "codex" | "claude-code") {
        ui::error("--max-executions requires a Codex or Claude Code transcript");
        return Ok(ExitCode::Usage);
    }

    // ── 3. The name ──
    //
    // An already-adopted session reuses the agent it is managed under; otherwise the name must be
    // given explicitly. **Never guess**: a name chosen automatically silently decides which
    // lineage this memory lands on, and that kind of mistake is not noticed right away.
    let mut existing = if args.privacy {
        None
    } else if let Some(selected) = &accepted {
        selected.initial_link()
    } else {
        same_claim
            .clone()
            .or_else(|| link::get(&store, found.runtime, &found.session_id))
    };
    let destination = args
        .repo
        .as_deref()
        .map(crate::commands::target::parse)
        .transpose()?;
    let mut creation_notice = None;
    if let Some(dest) = &destination {
        let Some(repo) = dest.repo.as_deref() else {
            ui::error("import destination must name a repository: `<owner>/<repo>@<branch>`.");
            return Ok(ExitCode::Usage);
        };
        if !repo.contains('/') {
            ui::error(
                "import destination must use `<owner>/<repo>` (a bare repo name is not a destination).",
            );
            return Ok(ExitCode::Usage);
        }
        if dest.tail != crate::domain::refs::Tail::None {
            ui::error("import target accepts a branch, not a historic selector.");
            return Ok(ExitCode::Usage);
        }
        if dest.base.as_deref() == Some("@") {
            ui::error("import target must name a branch explicitly, or omit `@` and use `-b`.");
            return Ok(ExitCode::Usage);
        }
        if dest.base.is_some() && args.branch.is_some() {
            ui::error("a branch in `--into <owner/repo@branch>` cannot be combined with `-b`.");
            return Ok(ExitCode::Usage);
        }
        let (dest_owner, dest_name) = crate::input_argument(super::parse_slug(repo))?;
        let me = owner.as_deref().unwrap_or_default();
        // When the destination is not your own name, ask the hub's write-permission gate; being
        // unable to ask is an error, not "no permission". A destination this computer already
        // holds, pinned to a repository on this Hub, was let in when it arrived here: a version
        // saved into it stays on this computer, and a push asks the gate again before it sends
        // anything. So saving into it never waits for the Hub to answer, signed out included.
        // With automatic upload off, a background save doesn't ask at all, its first save into a
        // repository with no checkout here included: a push still asks before it sends anything.
        let asked = if super::auto_push::background_with_upload_off(repo)? {
            Ok(super::Writability::Granted)
        } else {
            super::writability(me, &dest_owner, &dest_name)
        };
        let writability = match asked {
            Ok(writability) => writability,
            Err(_) if held_here(&dest_owner, &dest_name)? => {
                ui::hint(&format!(
                    "the Hub couldn't be asked whether you may push to {repo}; this saves on this computer, and `agit push` asks again"
                ));
                super::Writability::Granted
            }
            Err(error) => return Err(error),
        };
        match writability {
            super::Writability::Mine | super::Writability::Granted => {}
            super::Writability::Creatable => {
                creation_notice = Some(format!(
                    "  {repo} isn’t on the hub yet — the first push creates it under the {dest_owner} organization"
                ));
            }
            super::Writability::ReadOnly => {
                ui::error(&format!(
                    "cannot import into `{repo}`: the hub does not let you push to it."
                ));
                ui::hint(
                    "organization repos take pushes from org owners, from members while the organization's base permission is write, and from people granted write on that repo — ask an org owner, or import into your own namespace",
                );
                return Ok(ExitCode::Policy);
            }
            super::Writability::Missing => {
                ui::error(&format!(
                    "cannot import into `{repo}`: the hub has no such repo that you can see, and only an owner of `{dest_owner}` could create one there."
                ));
                ui::hint(
                    "check the name with `agit repo list --remote`, or ask an org owner to create it",
                );
                return Ok(ExitCode::Ref);
            }
        }
    }
    if !args.link_only
        && existing
            .as_ref()
            .is_some_and(|link| link.branch.is_some() && recorded_owner(link).is_none())
        && destination
            .as_ref()
            .is_none_or(|target| target.base.is_none() && args.branch.is_none())
    {
        ui::error("this session claim has no recorded owner; its namespace cannot be inferred.");
        ui::hint(
            "re-adopt with an explicit `--into <owner>/<repo>@<branch>` and confirm that destination",
        );
        return Ok(ExitCode::Usage);
    }
    let agent = destination
        .as_ref()
        .and_then(|t| t.repo.as_deref())
        .and_then(|r| super::parse_slug(r).ok().map(|(_, n)| n))
        .or_else(|| args.name.clone())
        .or_else(|| existing.as_ref().and_then(|l| l.agent.clone()));

    if agent.is_none() && !args.link_only {
        ui::error("versioning needs a destination agent named first.");
        ui::hint(&format!(
            "agit import {} --from {} --into <owner>/{}@<branch>",
            ui::session::shell_arg(&found.session_id),
            found.runtime,
            suggested_name(found.cwd.as_deref())
        ));
        ui::hint("adopt without versioning (works offline): add --link-only");
        return Ok(ExitCode::Usage);
    }

    let prepared = if args.link_only {
        None
    } else {
        let author = owner.as_deref().unwrap();
        let namespace = destination
            .as_ref()
            .and_then(|target| target.repo.as_deref())
            .and_then(|slug| super::parse_slug(slug).ok().map(|(owner, _)| owner))
            .unwrap_or_else(|| author.to_owned());
        let selected_link = existing
            .clone()
            .unwrap_or_else(|| Link::new(found.runtime, &found.session_id, None));
        match prepare_target(
            &selected_link,
            agent.as_deref().unwrap(),
            &namespace,
            &args,
            destination.as_ref(),
            accepted.as_ref(),
        )? {
            TargetSelection::Ready(target) => Some(target),
            TargetSelection::Refused(code) => return Ok(code),
        }
    };

    if deferred_startup && accepted.is_none() {
        if let Err(error) = super::migration::migrate_startup() {
            ui::error(&format!("local storage preparation failed: {error:#}"));
            return Ok(ExitCode::Precondition);
        }
        if let Some(before) = same_claim.as_ref() {
            let store = Store::at(std::env::current_dir()?.join(config::store_root()?));
            let current = link::get(&store, &before.source, &before.session_id);
            if !current.as_ref().is_some_and(|current| {
                current.is_active()
                    && current.owner == before.owner
                    && current.agent == before.agent
                    && current.branch == before.branch
            }) {
                ui::error("the session claim changed before its existing import could continue");
                return Ok(ExitCode::Policy);
            }
            existing = current;
        }
    }

    if let Some(target) = &prepared
        && accepted.is_none()
    {
        target.verify()?;
    }

    if args.privacy && args.link_only {
        anyhow::bail!(
            "--privacy requires a destination Agent repository for reversible protection"
        );
    }
    // The local copy is protected after its destination exists, before opening a Git version.
    let found = if args.privacy {
        match privacy_copy(&found)? {
            Some(f) => f,
            None => return Ok(ExitCode::Usage),
        }
    } else {
        found
    };

    if let Some(target) = &prepared
        && accepted.is_none()
    {
        target.verify()?;
    }

    if let Some(notice) = creation_notice {
        println!("{}", ui::dim(&notice));
    }

    if let Some(observation) = &observation {
        observation.materialize()?;
    }

    // ── 4. Adoption: write the link ──
    let destination_label = prepared
        .as_ref()
        .zip(agent.as_deref())
        .map(|(target, agent)| format!("{}/{agent}@{}", target.namespace, target.branch));
    let (lk, attached) = match &accepted {
        Some(selected) => (selected.link(), None),
        None => {
            let (lk, attached) = attach(&store, &found, existing, destination_label.as_deref())?;
            (lk, Some(attached))
        }
    };
    // A failed import leaves the session link as it found it, including absent.
    let restore_attached = || {
        if let Some(attached) = &attached {
            attached.restore(&store);
        }
    };

    if args.link_only {
        println!(
            "\n{}",
            ui::dim(&format!(
                "  `agit import {} --from {} --into <owner/repo>@<branch>` chooses lineage and records the first version after sign-in",
                ui::session::shell_arg(&lk.session_id),
                ui::session::shell_arg(&lk.source)
            ))
        );
        super::setup::presence::when_ready();
        return Ok(ExitCode::Ok);
    }

    // ── 5. Record the opening version (turn-by-turn settlement, the `agit commit` path) ──
    let agent = agent.unwrap();
    let owner = owner.unwrap();
    let prepared = prepared.unwrap();
    let namespace = prepared.namespace.clone();
    let mut lk = lk;
    let landing = match place_on_branch(
        &mut lk,
        &store,
        &agent,
        &owner,
        &prepared,
        accepted.as_ref(),
    ) {
        Ok(Placed::Ready(l)) => *l,
        Ok(Placed::Refused(code)) => {
            restore_attached();
            return Ok(code);
        }
        Err(error) => {
            restore_attached();
            return Err(error);
        }
    };
    println!();
    // Settlement that did not succeed = this import did not happen: put the ref that was created
    // and the checkout that was switched back the way they were.
    let outcome = (|| {
        if args.privacy {
            protect_privacy_copy(&found, landing.repo_dir())?;
        }
        super::commit::record_at(
            &store,
            lk,
            &agent,
            &namespace,
            &owner,
            landing.repo_dir(),
            !other_conversation && observation.is_none(),
            args.milestone
                .clone()
                .map(|text| (text, args.milestone_turn)),
            args.project_capture,
            super::commit::CodexImport {
                explicit_base: args.onto.is_some() && accepted.is_none(),
                max_executions: args.max_executions.map(|limit| limit.get()),
            },
        )
    })();
    if !matches!(outcome, Ok(ExitCode::Ok))
        && !outcome
            .as_ref()
            .is_err_and(|error| error.is::<super::commit::CheckpointedImport>())
    {
        landing.rollback();
        restore_attached();
    }
    if matches!(outcome, Ok(ExitCode::Ok))
        && let Some(observation) = &observation
    {
        if json {
            println!(
                "{}",
                serde_json::json!({"source":"doubao-work", "observation_id":observation.id, "coverage":observation.coverage})
            );
        } else {
            println!("Doubao observation: {}", observation.id);
            println!("Coverage: {}", observation.coverage);
        }
    }
    super::setup::presence::after(outcome)
}

/// Warn when an import resolves to a session other than the conversation the environment names,
/// and report whether it did.
///
/// Importing another session is legitimate — a nested runtime, or saving an earlier conversation —
/// so this never refuses. It names both identities, and the caller then leaves that import out of
/// automatic pushing: a wrong pick stays local until someone publishes it on purpose. Only
/// sessions of the imported runtime are compared, by resolved native id: a cross-runtime import
/// says nothing about which conversation this is, and a selector spelled another way (a prefix, a
/// thread link) still names the same session.
fn warn_other_conversation(runtime: &str, session_id: &str) -> bool {
    let sessions: Vec<_> = super::context::runtime_sessions()
        .into_iter()
        .filter(|session| session.runtime == runtime)
        .collect();
    if sessions.is_empty()
        || sessions
            .iter()
            .any(|session| session.session_id == session_id)
    {
        return false;
    }
    for session in &sessions {
        ui::warning(&format!(
            "this conversation is {runtime} session {} ({}), but this import names {runtime} session {session_id}; continuing with {session_id}",
            session.session_id, session.variable
        ));
    }
    if let Some(note) = super::context::runtime_session_note(&sessions) {
        ui::hint(&note);
    }
    true
}

/// Only the actual zero-argument form opens the picker. A flag changes the operation and must not
/// disappear into a screen that cannot represent it.
fn wants_tui(args: &Args) -> bool {
    args.session.is_none()
        && args.bundle.is_none()
        && args.name.is_none()
        && args.from.is_none()
        && !args.link_only
        && args.repo.is_none()
        && args.branch.is_none()
        && args.onto.is_none()
        && !args.propose_lineage
        && !args.independent
        && !args.privacy
}

/// Where this import lands, and how to put it back on failure.
pub(super) struct Landing {
    repo_dir: PathBuf,
    /// `owner/repo`, the route of the branch lock settlement takes.
    slug: String,
    branch: String,
    /// This import created the branch (a failure deletes it).
    created: bool,
    /// The commit it pointed at when created: deleting the ref uses it as the expected OID, and a
    /// branch someone else advanced is left alone.
    created_oid: Option<String>,
    /// Where HEAD pointed before the branch was created (a failure switches back).
    prev_checkout: Option<String>,
    /// The link as it sat on disk before the claim was rerouted (a failure writes it back —
    /// restoring the ref without the link lets one refused import lose the previous destination
    /// and the materialization baseline for good). None when there was no previous link: the new
    /// link then points at a rolled-back branch, and the next command's context resolution
    /// refuses it on its own.
    store: Store,
    prev_link: Option<Link>,
    /// The bytes of the link file after this claim was persisted. Restoring is a CAS: `prev_link`
    /// goes back only while the disk still equals them byte for byte — between the snapshot and
    /// the rollback a concurrent settlement (the Stop hook) may have advanced the watermark, and
    /// an unconditional write back would rewind it to the old snapshot.
    claim_source: String,
    claim_session: String,
    claimed_path: PathBuf,
    claimed_bytes: Vec<u8>,
    /// A selected application restores the complete original image, including its absence.
    previous_image: Option<Option<Vec<u8>>>,
}

impl Landing {
    pub(super) fn repo_dir(&self) -> &Path {
        &self.repo_dir
    }

    pub(super) fn branch(&self) -> &str {
        &self.branch
    }

    /// Put the ref and the checkout back the way they were before the import.
    ///
    /// Without this, an import refused by "already claimed" leaves a branch ref pointing at
    /// **someone else's commit** and moves the repo checkout onto it; the `agit push` that
    /// follows (which only knows `current_branch`) then publishes that ghost branch to the hub.
    /// So "did not succeed" must mean "nothing happened" — switch back first, then delete the
    /// ref; in the other order git refuses to delete the current branch.
    pub(super) fn rollback(&self) {
        let Some(repo) = Repo::open(&self.repo_dir) else {
            return;
        };
        if let Some(prev) = &self.prev_checkout
            && repo.current_branch().as_deref() != Some(prev.as_str())
        {
            let target = format!("refs/heads/{prev}");
            if let Err(error) = super::plumbing::ensure_safe_checkout(&repo, &target)
                .and_then(|()| repo.switch(prev))
            {
                ui::warning(&format!(
                    "could not restore the previous checkout `{prev}` safely: {error:#}"
                ));
                return;
            }
        }
        if let Some(previous) = &self.previous_image {
            match link::lock(&self.store, &self.claim_source, &self.claim_session) {
                Ok(_guard) => {
                    if std::fs::read(&self.claimed_path)
                        .is_ok_and(|current| current == self.claimed_bytes)
                    {
                        let restored = (|| -> crate::Result<()> {
                            crate::domain::stop_requests::invalidate_authority(
                                &self.store,
                                &self.claim_source,
                                &self.claim_session,
                            )?;
                            match previous {
                                Some(bytes) => std::fs::write(&self.claimed_path, bytes)?,
                                None => std::fs::remove_file(&self.claimed_path)?,
                            }
                            Ok(())
                        })();
                        if let Err(error) = restored {
                            ui::warning(&format!(
                                "could not restore the previous import claim: {error}"
                            ));
                        }
                    } else {
                        ui::warning(
                            "the session claim advanced after this import; preserving its current state",
                        );
                    }
                }
                Err(error) => ui::warning(&format!(
                    "could not lock the import claim for rollback: {error}"
                )),
            }
        } else if let Some(prev) = &self.prev_link {
            // The same lock as the claim: no other write may slip in between the comparison
            // and the restore. When the lock cannot be taken, warn and restore nothing — a link
            // left pointing at the new destination is better than a blind write.
            match link::lock(&self.store, &prev.source, &prev.session_id) {
                Err(_) => ui::warning(
                    "could not lock the session link for rollback — leaving it in place",
                ),
                Ok(_guard) => {
                    let untouched = std::fs::read(&self.claimed_path)
                        .is_ok_and(|now| now == self.claimed_bytes);
                    if !untouched {
                        ui::warning(
                            "the session link moved while this import was rolling back — leaving it in place",
                        );
                    } else if let Err(error) = link::write(&self.store, prev) {
                        ui::warning(&format!(
                            "could not restore the session link to its previous claim: {error:#}"
                        ));
                    }
                }
            }
        }
        if self.created {
            let head_ref = format!("refs/heads/{}", self.branch);
            // Deleting the ref carries an expected OID: a branch someone else advanced is not
            // deleted; that history is theirs now. The OID is produced together with `created`
            // (a resolve failure after the branch is created fails the import before it lands),
            // so a missing one here can only be a construction error, and it is not deleted
            // either.
            let Some(oid) = &self.created_oid else {
                ui::warning(&format!(
                    "no expected OID for branch `{}` — leaving it in place",
                    self.branch
                ));
                return;
            };
            // The session worktree this import opened for the branch goes with it. Left behind,
            // it holds the claim's index for a branch that no longer exists, and the next import
            // onto the same name refuses to refresh that checkout. Both are removed only while the
            // branch lock settlement takes is held and the branch still points where this import
            // left it: a branch another settlement advanced keeps its worktree, uncommitted
            // files included.
            let guard = link::lock_branch(&self.store, &self.slug, &self.branch);
            let unchanged = guard.is_ok()
                && repo
                    .git(&["rev-parse", "--verify", "--quiet", &head_ref])
                    .is_ok_and(|tip| tip.trim() == oid);
            if !unchanged {
                ui::warning(&format!(
                    "branch `{}` moved since this import created it — leaving it and its worktree in place",
                    self.branch
                ));
                return;
            }
            if let Err(error) = super::worktree::release(&repo, &self.branch, true) {
                ui::warning(&format!(
                    "could not remove the worktree of `{}`: {error:#}",
                    self.branch
                ));
            }
            match repo.git(&["update-ref", "-d", &head_ref, oid]) {
                Ok(_) => println!(
                    "{}",
                    ui::dim(&format!(
                        "  rolled back: branch `{}` was not created after all",
                        self.branch
                    ))
                ),
                Err(_) => ui::warning(&format!(
                    "branch `{}` moved since this import created it — leaving it in place",
                    self.branch
                )),
            }
        }
    }
}

/// The result of [`place_on_branch`].
pub(super) enum Placed {
    Ready(Box<Landing>),
    /// The reason is already printed; exit with this code.
    Refused(ExitCode),
}

/// A legacy destination is selected without creating a link, a privacy copy or a repository.
struct PreparedTarget {
    namespace: String,
    repo_dir: PathBuf,
    branch: String,
    onto_commit: Option<String>,
    repository: Option<(lineage::PathIdentity, lineage::PathIdentity)>,
}

impl PreparedTarget {
    fn verify(&self) -> crate::Result<()> {
        lineage::verify_git_routing()?;
        if let Some((root, common)) = &self.repository {
            root.verify()?;
            common.verify()?;
            let repo = Repo::open(&self.repo_dir)
                .ok_or_else(|| anyhow::anyhow!("the selected import repository disappeared"))?
                .local_objects_only();
            let common_dir = repo.common_dir_with_policy(repo::ReadPolicy::LocalOnly)?;
            common.verify_at(&common_dir)?;
            match std::fs::metadata(common_dir.join("info/grafts")) {
                Ok(metadata) => anyhow::ensure!(
                    metadata.len() == 0,
                    "remove Git graft overlays before applying an import target"
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            let (status, toplevel, _) = repo.git_status_local(&["rev-parse", "--show-toplevel"])?;
            anyhow::ensure!(
                status == Some(0),
                "the selected import checkout is unreadable"
            );
            root.verify_at(Path::new(&toplevel))?;
            if let Some(oid) = &self.onto_commit {
                let (status, current, _) = repo.git_status_local(&[
                    "rev-parse",
                    "--verify",
                    &format!("{oid}^{{commit}}"),
                ])?;
                anyhow::ensure!(
                    status == Some(0) && current == *oid,
                    "the selected import base is no longer a readable commit"
                );
            }
        } else {
            anyhow::ensure!(
                std::fs::symlink_metadata(&self.repo_dir)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
                "the import destination appeared after it was selected"
            );
        }
        Ok(())
    }
}

enum TargetSelection {
    Ready(Box<PreparedTarget>),
    Refused(ExitCode),
}

/// Why no session is placed on `main`, stated wherever a session targets it.
pub(super) const MAIN_BRANCH_REASON: &str =
    "`main` holds the repository's shared files, and each session lives on its own branch";

/// Refuse a session on `main`. `example` is a working replacement in the caller's own syntax.
pub(super) fn refuse_main_branch(action: &str, example: &str) {
    ui::error(&format!("cannot {action} `main`: {MAIN_BRANCH_REASON}."));
    ui::hint(&format!(
        "choose a session branch instead, e.g. `{example}`"
    ));
}

fn prepare_target(
    lk: &Link,
    agent: &str,
    owner: &str,
    args: &Args,
    destination: Option<&crate::commands::target::Target>,
    accepted: Option<&lineage::Accepted>,
) -> crate::Result<TargetSelection> {
    let (repo_dir, namespace) = if let Some(selected) = accepted {
        (selected.repo_dir().to_owned(), owner.to_owned())
    } else if destination.is_some() {
        (config::repo_dir(owner, agent)?, owner.to_owned())
    } else {
        match super::clone::checkouts_named(owner, agent)?.as_slice() {
            [] => (config::repo_dir(owner, agent)?, owner.to_owned()),
            [only] => (only.path.clone(), only.owner.clone()),
            many => {
                let candidates = many
                    .iter()
                    .map(|checkout| format!("  {}", checkout.slug()))
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(crate::domain::refs::Ambiguous(format!(
                    "`{agent}` names multiple local repos — choose --into <owner/repo@branch>:\n{candidates}"
                )).into());
            }
        }
    };
    let repo = Repo::at(&repo_dir).local_objects_only();
    let repository = if accepted.is_some() {
        None
    } else {
        if Repo::open(&repo_dir).is_some() {
            Some((
                lineage::PathIdentity::capture(&repo_dir, true)?,
                lineage::PathIdentity::capture(
                    &repo.common_dir_with_policy(repo::ReadPolicy::LocalOnly)?,
                    true,
                )?,
            ))
        } else {
            anyhow::ensure!(
                std::fs::symlink_metadata(&repo_dir)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
                "the destination is not an absent or readable repository"
            );
            None
        }
    };
    let target_branch = destination.and_then(|target| match target.base.as_deref() {
        Some("@") | None => None,
        Some(branch) => Some(branch.to_owned()),
    });
    let onto_commit = if accepted.is_some() {
        args.onto.clone()
    } else if let Some(onto) = &args.onto {
        use crate::domain::refs::{Base, RepoSel, Tail};
        let mut spec = crate::input_argument(crate::domain::refs::parse(onto))?;
        if matches!(
            spec.tail,
            Tail::Event { .. } | Tail::Range { .. } | Tail::Path(_)
        ) {
            ui::error("--onto requires a whole commit, not an event, turn range, or file path");
            return Ok(TargetSelection::Refused(ExitCode::Usage));
        }
        let slug = format!("{namespace}/{agent}");
        let same_repo = match &spec.repo {
            RepoSel::Context => true,
            RepoSel::Slug(owner, name) => owner == &namespace && name == agent,
            RepoSel::Local(name) if name == agent => {
                match super::clone::checkouts_named(&namespace, name)?.as_slice() {
                    [only] => only.owner == namespace && only.path == repo_dir,
                    [] => false,
                    many => {
                        let candidates = many
                            .iter()
                            .map(|checkout| format!("  {}", checkout.slug()))
                            .collect::<Vec<_>>()
                            .join("\n");
                        return Err(crate::domain::refs::Ambiguous(format!(
                            "--onto `{onto}` names multiple local repos — qualify it as {slug}@<ref>:\n{candidates}"
                        )).into());
                    }
                }
            }
            RepoSel::Local(_) => false,
        };
        if !same_repo {
            ui::error(&format!(
                "--onto `{onto}` must refer to the selected destination repository `{slug}`"
            ));
            return Ok(TargetSelection::Refused(ExitCode::Usage));
        }
        if spec.base == Base::At {
            let context = match super::context::at_context() {
                Ok(context) => context,
                Err(error) => {
                    ui::error(&format!("--onto `{onto}` failed to resolve: {error:#}"));
                    return Ok(TargetSelection::Refused(ExitCode::Ref));
                }
            };
            if context.repo != slug {
                ui::error(&format!(
                    "--onto `{onto}` selects session repository `{}`, not the destination `{slug}`",
                    context.repo
                ));
                return Ok(TargetSelection::Refused(ExitCode::Usage));
            }
            spec.base = Base::SessionBranch(context.branch);
        }
        if repository.is_none() {
            ui::error(&format!(
                "--onto `{onto}` requires an existing destination repository"
            ));
            return Ok(TargetSelection::Refused(ExitCode::Ref));
        }
        let resolution = crate::domain::refs::resolve(&repo, &spec);
        if spec.tail == Tail::None
            && let Base::Name(name) = &spec.base
            && let public = crate::domain::meta::sha_from_id(name).unwrap_or(name)
            && public.len() == crate::domain::meta::ID_HEX_LEN
            && public.bytes().all(|byte| byte.is_ascii_hexdigit())
            && (resolution
                .as_ref()
                .is_ok_and(|resolved| resolved.sha == public)
                || resolution
                    .as_ref()
                    .is_err_and(|error| error.is::<crate::domain::refs::NotFound>()))
            && let Some(branch) = target_branch.as_ref().or(args.branch.as_ref())
            && let Some(local) =
                crate::domain::privacy_git::Projections::open(&repo).source(branch, public)
            && repo.has_ref(&format!("refs/heads/{branch}"))
            && existing_onto_is_lineage(&repo, branch, &local)?
        {
            Some(local)
        } else {
            match resolution {
                Ok(resolved) => Some(resolved.sha),
                Err(error) if error.is::<crate::domain::refs::Ambiguous>() => {
                    return Err(error.context(format!("cannot select --onto `{onto}`")));
                }
                Err(error) => {
                    ui::error(&format!("--onto `{onto}` failed to resolve: {error:#}"));
                    return Ok(TargetSelection::Refused(ExitCode::Ref));
                }
            }
        }
    } else {
        None
    };
    let cur = if accepted.is_some() {
        None
    } else {
        repo.current_branch()
    };
    let cur_is_session = cur
        .as_deref()
        .and_then(|branch| crate::domain::meta::read_at_ref(&repo, &format!("refs/heads/{branch}")))
        .is_some_and(|meta| meta.is_session_line());
    let branch = match target_branch.as_ref().or(args.branch.as_ref()) {
        Some(branch) if branch == "main" => {
            let suggested = format!("{}-{}", agent, link::short(&lk.session_id));
            let example = if target_branch.is_some() {
                format!("--into {namespace}/{agent}@{suggested}")
            } else {
                format!("-b {suggested}")
            };
            refuse_main_branch("import a session onto", &example);
            return Ok(TargetSelection::Refused(ExitCode::Usage));
        }
        Some(branch) => branch.clone(),
        None if onto_commit.is_none() && cur_is_session => cur.unwrap(),
        None => {
            let suggested = format!("{}-{}", agent, link::short(&lk.session_id));
            ui::error("claiming a fresh session line needs -b <branch>.");
            ui::hint(&format!(
                "e.g. `agit import {} --from {} --into {namespace}/{agent}@{suggested}`",
                ui::session::shell_arg(&lk.session_id),
                ui::session::shell_arg(&lk.source)
            ));
            return Ok(TargetSelection::Refused(ExitCode::Usage));
        }
    };
    // Raw ref syntax and branch-only rules must pass before any local writes; raw validation
    // also prevents branch shorthand from being expanded against the caller's checkout.
    let validator = Repo::at(std::env::current_dir()?);
    if !ref_format_accepts(&validator, &format!("refs/heads/{branch}"), false)? {
        ui::error("the destination session branch is not a valid Git ref");
        return Ok(TargetSelection::Refused(ExitCode::Usage));
    }
    if !ref_format_accepts(&validator, &branch, true)? {
        ui::error("the destination session branch is not a valid Git ref for a branch");
        return Ok(TargetSelection::Refused(ExitCode::Usage));
    }
    if (accepted.is_some() || !repo.has_ref(&format!("refs/heads/{branch}")))
        && let Err(error) = repo::valid_branch_name(&branch)
    {
        ui::error(&format!("{error:#}"));
        return Ok(TargetSelection::Refused(ExitCode::Usage));
    }
    let selected = PreparedTarget {
        namespace,
        repo_dir,
        branch,
        onto_commit,
        repository,
    };
    if accepted.is_none() {
        selected.verify()?;
    }
    Ok(TargetSelection::Ready(Box::new(selected)))
}

/// Placement consumes the selected identity; mutable names are not resolved again after adoption.
fn place_on_branch(
    lk: &mut Link,
    store: &Store,
    agent: &str,
    author: &str,
    selected: &PreparedTarget,
    accepted: Option<&lineage::Accepted>,
) -> crate::Result<Placed> {
    place_resolved_branch(
        lk,
        store,
        agent,
        &selected.namespace,
        author,
        selected.repo_dir.clone(),
        Repo::at(&selected.repo_dir),
        selected.branch.clone(),
        selected.onto_commit.clone(),
        accepted,
        Some(selected),
    )
}

/// Prepare the branch selected by the legacy `commit <session-id> -n <name> -b <branch>` form.
///
/// The repo path is already resolved by `commit`, preserving its legacy checkout-selection and
/// namespace rules. Branch creation and link claiming then use the same path as normal import.
pub(super) fn place_legacy_commit_branch(
    lk: &mut Link,
    store: &Store,
    agent: &str,
    owner: &str,
    author: &str,
    repo_dir: &Path,
    branch: String,
) -> crate::Result<Placed> {
    if branch == "main" {
        refuse_main_branch("settle session turns onto", "-b <session-branch>");
        return Ok(Placed::Refused(ExitCode::Precondition));
    }
    let preference = if !repo_dir.join(".git").exists() {
        Some(super::config::choose_repo_auto_push()?)
    } else {
        None
    };
    let repo = Repo::open_or_init(repo_dir)?;
    if let Some(preference) = &preference {
        preference.apply(&repo, &format!("{owner}/{agent}"))?;
    }
    place_resolved_branch(
        lk,
        store,
        agent,
        owner,
        author,
        repo_dir.to_path_buf(),
        repo,
        branch,
        None,
        None,
        None,
    )
}

/// Validate, claim, and create a selected session branch.
#[allow(clippy::too_many_arguments)]
fn place_resolved_branch(
    lk: &mut Link,
    store: &Store,
    agent: &str,
    owner: &str,
    author: &str,
    repo_dir: PathBuf,
    repo: Repo,
    branch: String,
    onto_commit: Option<String>,
    accepted: Option<&lineage::Accepted>,
    prepared: Option<&PreparedTarget>,
) -> crate::Result<Placed> {
    // Only the name of a branch about to be **created** goes through the prefix check: an
    // existing branch is a fact on the ground, and stopping it only leaves a line that already
    // exists unable to settle from then on.
    if (accepted.is_some() || !repo.has_ref(&format!("refs/heads/{branch}")))
        && let Err(e) = repo::valid_branch_name(&branch)
    {
        ui::error(&format!("{e:#}"));
        return Ok(Placed::Refused(ExitCode::Usage));
    }

    // The same session already hangs on another branch: changing the branch reroutes every
    // settlement from here on, which is not something a re-run of import does silently. Ask; when
    // asking is impossible (no tty and no `-y`), refuse.
    if let Some(prev) = claimed_elsewhere(lk, owner, agent, &branch) {
        let next = format!("{owner}/{agent}@{branch}");
        ui::warning(&format!(
            "session {} is already claimed on {prev}; importing into {next} would re-route its future settlements",
            link::short(&lk.session_id)
        ));
        if std::env::var_os("AGIT_YES").is_none() {
            let answer = if ui::prompt::may_prompt() {
                ui::prompt::confirm(&format!("re-claim it from `{prev}` onto `{next}`?"), false)?
            } else {
                None
            };
            match answer {
                Some(true) => {}
                Some(false) => {
                    println!("cancelled.");
                    return Ok(Placed::Refused(ExitCode::Policy));
                }
                None => {
                    ui::error("refusing to move the claim without confirmation");
                    ui::hint(&format!(
                        "inspect the recorded identity, then run it at a terminal to confirm moving the claim to `{next}`"
                    ));
                    return Ok(Placed::Refused(ExitCode::Interactive));
                }
            }
        }
    }

    birth_session_branch(
        lk,
        store,
        agent,
        owner,
        author,
        repo_dir,
        repo,
        branch,
        onto_commit,
        accepted,
        prepared,
        None,
    )
}

/// Create and claim a session branch after the destination and reroute checks have passed.
///
/// Every entry point uses this path so a fresh repository always gets its `main` file line before
/// the session branch is born from it.
#[allow(clippy::too_many_arguments)]
fn birth_session_branch(
    lk: &mut Link,
    store: &Store,
    agent: &str,
    owner: &str,
    author: &str,
    repo_dir: PathBuf,
    repo: Repo,
    branch: String,
    onto_commit: Option<String>,
    accepted: Option<&lineage::Accepted>,
    prepared: Option<&PreparedTarget>,
    mut project_stop: Option<&mut dyn ProjectStopAdoption>,
) -> crate::Result<Placed> {
    let creates_repo =
        (accepted.is_some() || prepared.is_some()) && !repo_dir.join(".git").exists();
    let preference = if creates_repo {
        Some(super::config::choose_repo_auto_push()?)
    } else {
        None
    };
    // Import and materialization both create active branch claims. Serialize their branch/ref and
    // link updates under the same key so a concurrent `run --no-launch` cannot observe an empty
    // destination and install a second writer while this claim is being placed.
    let _branch_guard = link::lock_branch(store, &format!("{owner}/{agent}"), &branch)?;
    let _claim_guard = link::lock(store, &lk.source, &lk.session_id)?;
    if let Some(selected) = accepted
        && let Err(error) =
            selected.verify(store, &repo, owner, agent, &branch, onto_commit.as_deref())
    {
        ui::error(&format!(
            "the import choice is stale: {error:#}; inspect and choose again"
        ));
        return Ok(Placed::Refused(ExitCode::Policy));
    }
    if accepted.is_none()
        && let Some(selected) = prepared
        && let Err(error) = selected.verify()
    {
        ui::error(&format!(
            "the import target changed before placement: {error:#}"
        ));
        return Ok(Placed::Refused(ExitCode::Policy));
    }
    let prev_link = if let Some(selected) = accepted {
        selected.initial_link()
    } else if project_stop.is_some() {
        link::get_checked(store, &lk.source, &lk.session_id)?
    } else {
        link::get(store, &lk.source, &lk.session_id)
    };
    if accepted.is_none() && project_stop.is_none() {
        let Some(current) = prev_link.as_ref() else {
            ui::error(
                "the attached session link is missing or unreadable; inspect its metadata before retrying the import",
            );
            return Ok(Placed::Refused(ExitCode::Policy));
        };
        if current.owner != lk.owner || current.agent != lk.agent || current.branch != lk.branch {
            ui::error("the session claim changed while import was waiting for its branch lock");
            ui::hint("inspect the current destination with `agit status`, then retry the import");
            return Ok(Placed::Refused(ExitCode::Policy));
        }
        let discovered_cwd = lk.cwd.clone();
        *lk = current.clone();
        if lk.cwd.is_none() {
            lk.cwd = discovered_cwd;
        }
    }
    let repo = if accepted.is_some() || prepared.is_some() {
        let fresh = !repo_dir.join(".git").exists();
        let created = Repo::open_or_init(&repo_dir)?;
        if fresh && let Some(preference) = &preference {
            preference.apply(&created, &format!("{owner}/{agent}"))?;
        }
        created
    } else {
        repo
    };

    if !lk.is_active() && repo.has_ref(&format!("refs/heads/{branch}")) {
        ui::error(&format!(
            "session {} was superseded by {} and cannot reclaim existing branch {owner}/{agent}@{branch}.",
            link::short(&lk.session_id),
            lk.superseded_by
                .as_deref()
                .unwrap_or("a newer runtime session")
        ));
        ui::hint(&format!(
            "preserve its later work with `agit import {} --from {} --into {owner}/{agent}@<new-branch>`",
            ui::session::shell_arg(&lk.session_id),
            ui::session::shell_arg(&lk.source)
        ));
        return Ok(Placed::Refused(ExitCode::Policy));
    }

    if let Some(base) = onto_commit.as_deref()
        && repo.has_ref(&format!("refs/heads/{branch}"))
        && !existing_onto_is_lineage(&repo, &branch, base)?
    {
        ui::error(&format!(
            "--onto {base} is not on the first-parent history of existing branch {owner}/{agent}@{branch}."
        ));
        ui::hint(
            "choose a new destination branch to attach at that commit; the existing branch is unchanged",
        );
        return Ok(Placed::Refused(ExitCode::Policy));
    }

    if let Some(adoption) = project_stop.as_mut() {
        anyhow::ensure!(
            !repo.has_ref(&format!("refs/heads/{branch}"))
                && link::active_for_branch(store, owner, agent, &branch).is_empty(),
            "the planned project Stop branch is already claimed"
        );
        let mut intended = lk.clone();
        intended.clear_native_evidence();
        intended.owner = Some(owner.to_owned());
        intended.agent = Some(agent.to_owned());
        intended.branch = Some(branch.clone());
        adoption.begin(store, prev_link.as_ref(), &intended)?;
    }

    // A repo with no `main` collapses the whole chain, at every link: a server-side bare repo's
    // HEAD dangles at a non-existent `refs/heads/main` → `clone` checks out no local branch and
    // warns that the remote HEAD points at a ref that does not exist → `resume` reports no branch
    // and `run` mistakes a writable branch head for a historic commit and forks by force →
    // `push` cannot read the workspace meta. `main` is also where shared memory/skills live, and
    // only a session branch grown off its head can snapshot those shared files into its tree at
    // creation.
    if repo.commit_count() == 0 && !start_from_hub_main(&repo, owner, agent, author)? {
        create_main_file_line(&repo, author, lk)?;
    }

    let prev_checkout = repo.current_branch();
    let head_ref = format!("refs/heads/{branch}");
    let mut created = false;
    let mut created_oid: Option<String> = None;
    if !repo.has_ref(&head_ref) {
        let frozen = |base: &str| -> crate::Result<String> {
            let oid = repo
                .git(&["rev-parse", "--verify", &format!("{base}^{{commit}}")])?
                .trim()
                .to_string();
            super::migration::migrate_frozen_tip(&repo, &oid)
        };
        match &onto_commit {
            Some(base) => {
                let oid = frozen(base)?;
                repo.git(&["branch", &branch, &oid])?;
                println!(
                    "{}",
                    ui::dim(&format!(
                        "  lineage: {branch} hangs after {}",
                        &oid[..9.min(oid.len())]
                    ))
                );
                created_oid = Some(oid);
            }
            None => {
                if let Some(base) = birth_base(&repo) {
                    let oid = frozen(&base)?;
                    repo.git(&["branch", &branch, &oid])?;
                    created_oid = Some(oid);
                }
            }
        }
        created = repo.has_ref(&head_ref);
        match declare_session_line(&repo, &branch, lk) {
            Ok(Some(published)) => created_oid = Some(published),
            Ok(None) => {}
            Err(error) => {
                if !created {
                    return Err(
                        error.context("session line declaration failed before branch creation")
                    );
                }
                let Some(expected) = created_oid.as_deref() else {
                    return Err(error.context(format!(
                        "session line declaration failed; branch `{branch}` has no expected tip and was left in place"
                    )));
                };
                if let Err(cleanup) = repo.git(&["update-ref", "-d", &head_ref, expected]) {
                    return Err(error.context(format!(
                        "session line declaration failed and branch `{branch}` could not be removed with its expected tip: {cleanup:#}"
                    )));
                }
                return Err(error.context(format!(
                    "session line declaration failed; branch `{branch}` was removed before retry"
                )));
            }
        }
    }
    if !created {
        created_oid = None;
    }
    // The rerouted claim is about to be persisted; the failure path must be able to put the link
    // back (a rollback that restores only the ref and the checkout loses the baseline and the
    // destination for good). Snapshot, claim, and read-back of the expected bytes all happen
    // under one link lock (see `link::lock`): a watermark advance from the Stop hook cannot slip
    // in between, so the bytes read back are necessarily the ones this claim wrote.
    // The materialization baseline asserts "this prefix is already history **on the line it was
    // materialized onto**". Only two cases keep it: a re-run onto the same destination (with the
    // first turn unsettled, settlement is legitimately a no-op, and clearing it falls back to the
    // native continuity comparison, whose materialized content carries recast ids that are never
    // a prefix of the LOG); and a branch this import creates with an explicit `--onto` (it really
    // does carry the history the baseline covers). Every other reroute drops it: rerouted onto a
    // branch with no history, keeping it makes the settlement region the empty string forever and
    // the whole history silently settles as zero turns; rerouted onto a non-empty branch someone
    // else has claimed, keeping it makes materialized settlement look only at the tail after the
    // baseline and bypass the native continuity check, so later turns are written into someone
    // else's history. Once dropped, the continuity / claim checks refuse the combinations that
    // cannot be written.
    //
    // A materialization baseline belongs to a recorded namespace. Missing ownership cannot
    // prove that the destination carries its history, even when the repo and branch names match.
    let rerouted = lk.branch.as_deref() != Some(branch.as_str())
        || lk.agent.as_deref() != Some(agent)
        || recorded_owner(lk) != Some(owner);
    if rerouted && !(created && onto_commit.is_some()) {
        lk.clear_native_evidence();
    }
    if rerouted {
        // A superseded transcript can be recovered only onto another line. The new claim is
        // active there; retaining its old successor would make the recovery impossible to settle.
        lk.superseded_by = None;
    }
    persist_branch_claim(store, lk, owner, agent, &branch)?;
    if let Some(adoption) = project_stop.as_mut() {
        adoption.completed(store, lk)?;
    }
    let claimed_path = link::link_path(store, &lk.source, &lk.session_id);
    let claimed_bytes = std::fs::read(&claimed_path).unwrap_or_default();
    Ok(Placed::Ready(Box::new(Landing {
        repo_dir,
        slug: format!("{owner}/{agent}"),
        branch,
        created,
        created_oid,
        prev_checkout,
        store: store.clone(),
        prev_link,
        claim_source: lk.source.clone(),
        claim_session: lk.session_id.clone(),
        claimed_path,
        claimed_bytes,
        previous_image: accepted.map(|selected| selected.previous_image()),
    })))
}

/// A project Stop binds the ordinary claim writer to its durable planned adoption.
pub(super) trait ProjectStopAdoption {
    fn begin(&mut self, store: &Store, before: Option<&Link>, after: &Link) -> crate::Result<()>;
    fn completed(&mut self, store: &Store, claim: &Link) -> crate::Result<()>;
}

/// First adoption uses the branch transaction without persisting an intermediate registration.
pub(super) fn adopt_project_stop(
    store: &Store,
    mut claim: Link,
    repository: &str,
    branch: &str,
    author: &str,
    adoption: &mut dyn ProjectStopAdoption,
) -> crate::Result<Link> {
    let (owner, agent) = super::parse_slug(repository)?;
    anyhow::ensure!(branch != "main", MAIN_BRANCH_REASON);
    repo::valid_branch_name(branch)?;
    anyhow::ensure!(
        claim.native_binding.is_none()
            && claim.branch.is_none()
            && claim.merge_archive.is_none()
            && claim.is_active()
            && claim.cwd.as_deref().is_some_and(|cwd| !cwd.is_empty()),
        "project Stop first adoption requires a verified unclaimed native session"
    );
    let repo_dir = config::repo_dir(&owner, &agent)?;
    let repo = Repo::open(&repo_dir).context("project Stop repository is unavailable")?;
    let target = PreparedTarget {
        namespace: owner.clone(),
        repo_dir: repo_dir.clone(),
        branch: branch.to_owned(),
        onto_commit: None,
        repository: Some((
            lineage::PathIdentity::capture(&repo_dir, true)?,
            lineage::PathIdentity::capture(
                &repo.common_dir_with_policy(repo::ReadPolicy::LocalOnly)?,
                true,
            )?,
        )),
    };
    target.verify()?;
    let placed = birth_session_branch(
        &mut claim,
        store,
        &agent,
        &owner,
        author,
        repo_dir,
        repo,
        branch.to_owned(),
        None,
        None,
        Some(&target),
        Some(adoption),
    )?;
    anyhow::ensure!(
        matches!(placed, Placed::Ready(_)),
        "project Stop first adoption was refused"
    );
    Ok(claim)
}

/// Repeating an attachment may reuse its descendant, but a merged side branch is not its base.
fn existing_onto_is_lineage(repo: &Repo, branch: &str, base: &str) -> crate::Result<bool> {
    let mut found = false;
    let base = base.trim().as_bytes();
    repo.git_stream_split(
        &[
            "rev-list",
            "--first-parent",
            &format!("refs/heads/{branch}"),
            "--",
        ],
        b'\n',
        |oid| {
            found |= oid == base;
            Ok(())
        },
    )?;
    Ok(found)
}

fn recorded_owner(lk: &Link) -> Option<&str> {
    lk.owner.as_deref().filter(|owner| !owner.is_empty())
}

/// `<owner>/<repo>@<branch>` of a link that claims a branch. Unknown ownership is displayed as
/// unknown rather than borrowed from the current account.
fn claim_label(lk: &Link) -> Option<String> {
    let branch = lk.branch.as_deref()?;
    Some(format!(
        "{}/{}@{branch}",
        recorded_owner(lk).unwrap_or("<unknown-owner>"),
        lk.agent.as_deref().unwrap_or("<unknown-repo>")
    ))
}

/// A recorded branch claim may be reused without confirmation only at its complete identity.
fn claimed_elsewhere(lk: &Link, owner: &str, agent: &str, branch: &str) -> Option<String> {
    let same = recorded_owner(lk) == Some(owner)
        && lk.agent.as_deref() == Some(agent)
        && lk.branch.as_deref() == Some(branch);
    if same { None } else { claim_label(lk) }
}

/// Persist the routing fields as soon as import claims a branch.
///
/// The first turn may still be in flight, so settlement can legitimately be a
/// no-op. The next `agit commit` must still be able to find this link by agent
/// and branch after that turn finishes.
fn persist_branch_claim(
    store: &Store,
    lk: &mut Link,
    owner: &str,
    agent: &str,
    branch: &str,
) -> crate::Result<()> {
    lk.agent = Some(agent.to_string());
    lk.owner = Some(owner.to_string());
    lk.branch = Some(branch.to_string());
    link::write(store, lk)?;
    Ok(())
}

/// Where a new session branch grows from.
///
/// **The `main` file line wins.** Growing off "the repo's current checkout" is the back half of
/// the A2 chain: the checkout may be parked on someone else's session branch, so the new branch
/// inherits that other session's transcript byte for byte and the first settlement hits "already
/// claimed by another session" — that sentence compares against the repo's current branch instead
/// of the target branch, and a repo then holds one session and no more.
///
/// A legacy repo with no `main` can only grow off the current head: shared files are still
/// inherited, and [`declare_session_line`] clears the session body that came along with them.
pub(super) fn birth_base(repo: &Repo) -> Option<String> {
    if repo.has_ref("refs/heads/main") {
        return Some("main".into());
    }
    (repo.commit_count() > 0).then(|| "HEAD".to_string())
}

/// Starts an empty checkout's `main` at the Hub's `main` of the same repository, so a second
/// member's first save shares the history every other member has. A `main` made here instead is a
/// root of its own: the two never meet, and the repository's `main` reads as diverged on this
/// computer from then on. Only `main` is fetched, only with the person's own sign-in, into agit's
/// checkout. Whether the Hub answers that the repository is missing or that this account can't read
/// it, the result is the same new `main`, and its line never tells the two apart. In the account's
/// own namespace a missing repository is only one its first push creates, so nothing is said there.
/// False when a new `main` is to be made here.
fn start_from_hub_main(repo: &Repo, owner: &str, name: &str, author: &str) -> crate::Result<bool> {
    let slug = format!("{owner}/{name}");
    // A first save waits on every read here, and holds its branch and session locks meanwhile, so
    // each read gives up as resume's look at the Hub does.
    let look = std::time::Duration::from_secs(20);
    let client = crate::hub::Client::from_env_with_timeout(look);
    // The read goes out only with the person's own sign-in; signed out, nothing is asked.
    let Some(account) = client.credential_username() else {
        return Ok(false);
    };
    // A save made in the background, as a folder's capture is, makes no Hub request for a
    // destination whose automatic upload is off: only the person's own commands read it then.
    if std::env::var_os(super::auto_push::AUTOMATIC_ENV).is_some()
        && !super::auto_push::publication_allowed(repo, &slug)?
    {
        return Ok(false);
    }
    let unreachable = || {
        ui::warning(&format!(
            "couldn't reach the Hub to start from {slug}'s main; started one here. If {slug} already has a main on the Hub, `agit pull {slug}@main` brings it in before `agit push`."
        ));
        Ok(false)
    };
    let remote = match client.get_agent(owner, name) {
        Ok(remote) => remote,
        Err(error)
            if error.chain().any(|cause| {
                cause
                    .downcast_ref::<crate::hub::client::ApiError>()
                    .is_some_and(|api| matches!(api.status, 401 | 403 | 404))
            }) =>
        {
            if account != owner {
                ui::warning(&format!(
                    "couldn't start from {slug}'s main on the Hub: it isn't there or you can't read it, so a new main was started here. If you should have access, ask the repository's owner, then run `agit pull {slug}@main`."
                ));
            }
            return Ok(false);
        }
        Err(_) => return unreachable(),
    };
    let identity = crate::hub::identity::RemoteIdentity::new(client.base(), &remote.agent_id)?;
    // The reads name the address itself: the checkout is bound to the repository only once its main
    // is taken, since one left with an origin it didn't start from is read from on every later
    // resume.
    let read = |args: &[&str]| crate::hub::git::capture_for_remote(repo, args, &identity, look);
    let Ok(listed) = read(&["ls-remote", &remote.clone_url, "refs/heads/main"]) else {
        return unreachable();
    };
    // A repository `agit on` created holds no `main` until its first push.
    if listed.trim().is_empty() {
        return Ok(false);
    }
    if read(&[
        "fetch",
        "--no-tags",
        "--quiet",
        &remote.clone_url,
        "+refs/heads/main:refs/remotes/origin/main",
    ])
    .is_err()
    {
        return unreachable();
    }
    let main = repo.git(&["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"])?;
    if !crate::domain::meta::is_file_line_at(repo, &main) {
        repo.git(&["update-ref", "-d", "refs/remotes/origin/main"])?;
        return Ok(false);
    }
    crate::hub::identity::pin(repo, &identity)?;
    repo.set_remote(&remote.clone_url)?;
    repo.git(&["update-ref", "refs/heads/main", &main])?;
    if repo.current_branch().as_deref() != Some("main") {
        repo.git(&["symbolic-ref", "HEAD", "refs/heads/main"])?;
    }
    repo.git(&["reset", "--hard", "-q", "refs/heads/main"])?;
    // Commits made here carry the same author fields as on a `main` made here.
    let (author_name, author_email) = super::commit::commit_author(repo, author)?;
    repo.git(&["config", "user.name", &author_name])?;
    repo.git(&["config", "user.email", &author_email])?;
    println!(
        "{}",
        ui::dim(&format!("  started from {slug}'s main on the Hub"))
    );
    Ok(true)
}

/// The `main` file line of a repo created here: the scaffold plus the memory / skills assets of
/// the session's own folder ([`session_cwd`]), wherever the command runs; taking them from the
/// command's folder would put another folder's personal memory on a line that is published.
///
/// Asset discovery and the confirmation discipline both reuse what `init --seed` does (confirm
/// item by item, take nothing when non-interactive) — personal memory can hold private things,
/// and import is not a back route around that gate.
pub(super) fn create_main_file_line(repo: &Repo, owner: &str, lk: &Link) -> crate::Result<()> {
    // An old git's init fallback can leave HEAD under another name; the file line is only ever
    // called `main`.
    if repo.current_branch().as_deref() != Some("main") {
        repo.git(&["symbolic-ref", "HEAD", "refs/heads/main"])?;
    }
    println!(
        "{}",
        ui::dim("  creating the main file line (shared memory / skills live there)")
    );
    super::init::scaffold(repo.root())?;
    let project = session_cwd(lk);
    if !project.is_empty() {
        super::init::seed_into(repo.root(), Path::new(&project))?;
    }
    // The author fields come from `commit_author`, the same as on every other commit path: the
    // repository's own identity where it has one, otherwise the account's.
    let (name, email) = super::commit::commit_author(repo, owner)?;
    repo.git(&["config", "user.name", &name])?;
    repo.git(&["config", "user.email", &email])?;
    repo.add_all()?;
    repo.commit("agit: init (main file line)")?;
    Ok(())
}

/// Make a freshly created branch **declare** that it is a session line.
///
/// A new branch usually grows off the head of `main` (the file line), so it inherits that
/// `session/meta.json` byte for byte — the one that says `line: file`. Left as is, the first
/// settlement is refused as "stuffing a conversation onto the file line" with exit code 4: the W1
/// deadlock.
///
/// When the starting point is already a session line, **do nothing**: that is the lineage
/// inheritance `--onto` means (identity is inherited, not claimed again).
///
/// A fresh logical identity and first-import owner bind the birth before settlement. Returns the
/// published tip (None when no ref moved); rollback must use that exact OID rather than resample.
pub(super) fn declare_session_line(
    repo: &Repo,
    branch: &str,
    lk: &Link,
) -> crate::Result<Option<String>> {
    use crate::domain::meta::{self, Meta};
    let head_ref = format!("refs/heads/{branch}");
    let Some(head) = repo
        .git_opt(&["rev-parse", &head_ref])
        .map(|s| s.trim().to_string())
    else {
        // Empty repo: no commit to hang on yet, and the first turn commit writes the meta itself.
        return Ok(None);
    };
    if meta::read_at_ref(repo, &head).is_some_and(|m| m.is_session_line()) {
        return Ok(None);
    }
    let mut born = Meta::new(
        super::fork::mint_claim(&head, branch),
        lk.source.clone(),
        session_cwd(lk),
    );
    born.kind = meta::Kind::File;
    born.committer_account = crate::infra::credentials::current_account()?;
    // Encrypted publication is retired: a new line records plain, whatever the link inherited.
    born.session_privacy = Some(match &lk.session_privacy {
        Some(privacy) => crate::domain::session_privacy::SessionPrivacy {
            scheme: crate::domain::session_privacy::SessionScheme::Plain,
            ..privacy.clone()
        },
        None => {
            crate::domain::session_privacy::SessionPrivacy::new(born.committer_account.clone())?
        }
    });
    // The birth metadata is already part of publishable history, so it must use the same
    // reversible projection as later settlement metadata. Leaving `cwd` in this commit gives the
    // publication scan an older cleartext object to inspect even when the first turn is protected.
    crate::domain::privacy::service::protect_metadata(repo.root(), &mut born)?;
    let born_text = meta::to_text(&born)?;
    let tree = super::new::fresh_session_tree(repo, &head, &born_text)?;
    let commit = super::plumbing::commit_tree(
        repo,
        &tree,
        &[&head],
        &format!("agit: claim session line {branch}"),
    )?;
    super::plumbing::update_ref_cas(repo, &head_ref, &commit, Some(&head))?;
    Ok(Some(commit))
}

/// The session's working directory: `known` (what the link or discovery recorded), else the
/// transcript's own cwd, then the process directory, the order settlement uses to fill the link.
/// Discovery leaves the cwd of a session found outside the current folder empty, so the
/// transcript decides before the process directory: a new repository's main line adopts this
/// folder's memory and skills, and the command's folder may be another one with personal files.
fn session_folder(known: Option<&str>, runtime: &str, session_id: &str) -> String {
    known
        .filter(|cwd| !cwd.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let adapter = adapter::get(runtime).ok()?;
            let path = adapter.resolve(session_id, None)?;
            if runtime == "codex" {
                return crate::adapter::codex::rollout_cwd(&path, session_id);
            }
            adapter
                .parse_at(&path)
                .ok()?
                .cwd
                .filter(|cwd| !cwd.is_empty())
        })
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|path| path.to_string_lossy().into_owned())
        })
        .unwrap_or_default()
}

/// The working directory of the session `lk` names ([`session_folder`]). A claim records it: a
/// claimed session line is published history, and the Hub refuses any session line whose cwd is
/// empty, so leaving it blank makes the whole branch unpublishable.
fn session_cwd(lk: &Link) -> String {
    session_folder(lk.cwd.as_deref(), &lk.source, &lk.session_id)
}

/// Find a session by id, prefix or Codex deep link. Pi and OMP use the session header as their index.
fn by_selector(selector: &str, from: Option<&str>) -> crate::Result<Pick> {
    let (selector, from) = match crate::adapter::codex::thread_link_id(selector) {
        Some(id) => {
            if from.is_some_and(|runtime| adapter::normalize(runtime).ok() != Some("codex")) {
                ui::error("a codex://threads/ link names a Codex thread; `--from` disagrees.");
                ui::hint("drop `--from`, or pass the bare session id with the runtime you mean");
                return Ok(Pick::Explained(ExitCode::Usage));
            }
            (id, Some("codex"))
        }
        None => (selector, from),
    };
    let runtimes: Vec<&'static str> = match from {
        Some(r) => vec![crate::input_argument(adapter::normalize(r))?],
        None => adapter::RUNTIMES.to_vec(),
    };

    let mut found: Vec<Found> = vec![];
    // A runtime that lists the session by its full id but can't open it.
    let mut unreadable_session = None;
    for rt in &runtimes {
        let ad = adapter::get(rt)?;
        // Resolve by full id first (Codex queries the `threads` table, Claude Code globs one
        // directory level; neither opens a transcript).
        if ad.id() == "pi" {
            let mut matches = adapter::pi::exact_matches(selector)?;
            if matches.len() > 1 {
                ui::error(&format!(
                    "`{selector}` matches {} sessions with the same Pi or OMP id.",
                    matches.len()
                ));
                ui::hint("set PI_CODING_AGENT_DIR to select a single agent directory");
                return Ok(Pick::Explained(ExitCode::Interactive));
            }
            if let Some(session) = matches.pop() {
                found.push(Found {
                    runtime: ad.id(),
                    session_id: session.id,
                    cwd: session.cwd,
                });
                continue;
            }
        } else if let Some(path) = ad.resolve(selector, None) {
            let cwd = cwd_of(ad.id(), selector, &path);
            found.push(Found {
                runtime: ad.id(),
                session_id: selector.to_string(),
                cwd,
            });
            continue;
        }
        // No hit: look through the list by prefix. This one costs more, and runs only when the
        // user gave a prefix.
        for sr in ad.all_sessions().unwrap_or_default() {
            if sr.id == selector {
                unreadable_session = Some(ad.id());
                continue;
            }
            if sr.id.starts_with(selector) {
                found.push(Found {
                    runtime: ad.id(),
                    session_id: sr.id,
                    cwd: sr.cwd,
                });
            }
        }
    }

    if found.is_empty()
        && let Some(runtime) = unreadable_session
    {
        ui::error(&unreadable_session_line(runtime, selector));
        return Ok(Pick::Explained(ExitCode::Ref));
    }
    match found.len() {
        0 => {
            // A store agit cannot read hides its sessions; with the runtime named, that is the
            // whole explanation.
            let unreadable = unreadable_stores(&runtimes);
            if from.is_some()
                && let Some(reason) = unreadable.first()
            {
                ui::error(reason);
                return Ok(Pick::Explained(ExitCode::Ref));
            }
            ui::error(&format!("no session named `{selector}`."));
            if runtimes == ["pi"] {
                ui::hint(
                    "Pi and OMP (oh-my-pi) share a v3 JSONL reader. Check ~/.pi/agent/sessions or ~/.omp/agent/sessions; PI_CODING_AGENT_DIR selects a single agent directory.",
                );
            }
            for reason in &unreadable {
                ui::hint(reason);
            }
            ui::hint(
                "`agit import -n <name>` without a session argument lists this repo’s candidates",
            );
            Ok(Pick::Explained(ExitCode::Ref))
        }
        1 => Ok(Pick::One(found.into_iter().next().unwrap())),
        n => {
            // An ambiguous prefix must error — importing the wrong session mixes unrelated
            // things into the agent's memory.
            ui::error(&format!("`{selector}` matches {n} sessions:"));
            for f in found.iter().take(8) {
                eprintln!("  {:12} {}", f.runtime, f.session_id);
            }
            ui::hint("give a longer prefix or select its runtime with `--from <runtime>`");
            Ok(Pick::Explained(ExitCode::Interactive))
        }
    }
}

/// Whether this computer holds `owner/name`'s checkout, pinned to a repository on the Hub it
/// talks to now.
fn held_here(owner: &str, name: &str) -> crate::Result<bool> {
    let Some(repo) = Repo::open(config::repo_dir(owner, name)?) else {
        return Ok(false);
    };
    let hub = crate::hub::identity::normalize_hub(&config::hub_url())?;
    Ok(crate::hub::identity::read(&repo)?.is_some_and(|pinned| pinned.hub == hub))
}

/// Said of a conversation `runtime` lists under the full id `id` that agit can't open. Any later
/// step would only fail opening a file that was never written, with no path to act on. A record
/// agit can't read and a copy it couldn't write are told apart: the second is fixed on this
/// computer, not by a later agit.
fn unreadable_session_line(runtime: &str, id: &str) -> String {
    // A copy agit couldn't write is fixed on this computer; anything else is the record itself.
    if runtime == "opencode"
        && let Err(adapter::opencode::Unresolved::Cache(path, error)) =
            adapter::opencode::cached_transcript(id)
    {
        return format!(
            "agit can't save OpenCode conversation {id}: it couldn't write its copy to {}: {error}.",
            path.display()
        );
    }
    let shown = if runtime == "opencode" {
        "OpenCode"
    } else {
        runtime
    };
    format!(
        "agit can't read {shown} conversation {id}: it's listed, but its record can't be opened."
    )
}

/// Why the stores of these runtimes exist but cannot be read.
pub(super) fn unreadable_stores(runtimes: &[&'static str]) -> Vec<String> {
    runtimes
        .iter()
        .filter_map(|rt| adapter::get(rt).ok()?.unreadable_store())
        .collect()
}

/// Create an independent native session; the import flow projects it with the selected repository
/// dictionary before settlement. The original remains the runtime's local source.
///
/// # Why only claude-code
///
/// Claude Code indexes sessions as "`<uuid>.jsonl` in the project directory", so dropping one
/// file there is enough to be found; Codex indexes from the SQLite `threads` table, and injecting
/// a fake thread row lies to the runtime's own index (compaction and account accounting both take
/// it as true). Other runtimes take a file from `agit export <ref> --redact` first.
///
/// # The copy does not follow the original
///
/// The original session keeps growing; the copy stops at the moment of redaction — following the
/// original would append records outside the selected copy. Run `import --privacy` again to update it.
fn privacy_copy(found: &Found) -> crate::Result<Option<Found>> {
    if found.runtime != "claude-code" {
        ui::error(&format!(
            "--privacy currently supports claude-code sessions (this one is {}).",
            found.runtime
        ));
        ui::hint("for other runtimes: `agit export <ref> --format jsonl --redact -o <file>`");
        return Ok(None);
    }
    let ad = adapter::get("claude-code")?;
    let Some(path) = ad.resolve(&found.session_id, None) else {
        ui::error(&format!(
            "can't locate the transcript file for {}.",
            link::short(&found.session_id)
        ));
        return Ok(None);
    };
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;

    // A new identity. The old id inside the copy is replaced along with it — a copy that claims
    // to be another session fools both resume and dedupe.
    let new_id = uuid::Uuid::new_v4().to_string();
    let mut text = String::new();
    for line in raw.split_inclusive('\n') {
        let mut value: serde_json::Value = serde_json::from_str(line)
            .context("privacy import requires complete native JSON records")?;
        if value["sessionId"] == found.session_id {
            value["sessionId"] = new_id.clone().into();
        }
        text.push_str(&serde_json::to_string(&value)?);
        text.push('\n');
    }

    // The copy's cwd becomes its link's, which decides the folder a new repository adopts assets
    // from.
    let cwd = session_folder(found.cwd.as_deref(), found.runtime, &found.session_id);
    if cwd.is_empty() {
        anyhow::bail!("can't determine a working directory for the scrubbed copy");
    }
    let cwd = std::path::PathBuf::from(cwd);
    let home = config::user_home().ok_or_else(|| {
        anyhow::anyhow!("the user home is not set — can't place the scrubbed copy")
    })?;
    let dir = home
        .join(".claude")
        .join("projects")
        .join(crate::adapter::claude_code::slug_for(&cwd));
    std::fs::create_dir_all(&dir)?;
    let out = dir.join(format!("{new_id}.jsonl"));
    std::fs::write(&out, &text)?;

    Ok(Some(Found {
        runtime: "claude-code",
        session_id: new_id,
        cwd: Some(cwd.to_string_lossy().into_owned()),
    }))
}

fn protect_privacy_copy(found: &Found, root: &Path) -> crate::Result<()> {
    let path = adapter::get(found.runtime)?
        .resolve(&found.session_id, None)
        .context("the local privacy copy is unavailable")?;
    let raw = std::fs::read_to_string(&path)?;
    let protected = crate::domain::privacy::service::transform(
        Some(root),
        &raw,
        crate::domain::privacy::projector::Mode::ProtectJsonl,
    );
    let redactor =
        crate::domain::redact::Redactor::new(crate::domain::redact::Persona::this_machine());
    let report = redactor.scrub_persona(&protected.content);
    std::fs::write(&path, report.text)?;
    ui::success(&format!(
        "protected local copy: {}",
        link::short(&found.session_id)
    ));
    Ok(())
}

/// With no session argument: pick one of the sessions that ran in this repo and are not adopted
/// yet.
///
/// Candidates come from the runtime index (Codex queries the `threads` table, Claude Code reads
/// the directory), with **no transcript opened**. Only human-facing choices are offered: an
/// approval or subagent thread is still importable by its explicit id.
fn pick_here(store: &Store, args: &Args) -> crate::Result<Pick> {
    pick_here_with_preview(store, args, true)
}

fn pick_here_with_preview(store: &Store, args: &Args, legacy_preview: bool) -> crate::Result<Pick> {
    let Some(repo) = config::repo_root().or_else(|| std::env::current_dir().ok()) else {
        ui::error("can’t determine the current directory.");
        ui::hint(
            "be explicit: agit import <session-id> --from <runtime> --into <owner/repo>@<branch>",
        );
        return Ok(Pick::Explained(ExitCode::Usage));
    };

    let links = link::list(store);
    let known: std::collections::HashSet<_> = links
        .iter()
        .map(|link| (link.source.as_str(), link.session_id.as_str()))
        .collect();

    let sp = ui::spinner("looking for sessions under this directory…");
    let mut cands = Vec::new();
    let selected_runtime = args
        .from
        .as_deref()
        .map(|runtime| crate::input_argument(adapter::normalize(runtime)))
        .transpose()?;
    for rt in adapter::RUNTIMES {
        if selected_runtime.is_some_and(|selected| selected != *rt) {
            continue;
        }
        let Ok(ad) = adapter::get(rt) else { continue };
        for sr in ad.session_choices_for(&repo).unwrap_or_default() {
            if !known.contains(&(ad.id(), sr.id.as_str())) {
                cands.push((ad.id(), sr.path, sr.id, sr.gist, sr.mtime, sr.title));
            }
        }
    }
    sp.finish_and_clear();
    cands.sort_by_key(|candidate| std::cmp::Reverse(candidate.4));

    let here = repo.to_string_lossy().to_string();
    // Sessions that already have a link are left out of the list, the current conversation
    // included; name it so the remaining candidates are not read as "mine".
    let current_note = super::context::runtime_session_note(&super::context::runtime_sessions());

    if cands.is_empty() {
        println!(
            "{}",
            ui::dim(&format!(
                "no unadopted sessions under {}.",
                ui::tilde(&repo)
            ))
        );
        if let Some(note) = &current_note {
            ui::hint(note);
        }
        let considered = match selected_runtime {
            Some(runtime) => vec![runtime],
            None => adapter::RUNTIMES.to_vec(),
        };
        for reason in unreadable_stores(&considered) {
            ui::hint(&reason);
        }
        ui::hint(
            "session ran in another directory? give the id directly: agit import <session-id> --from <runtime> --into <owner/repo>@<branch>",
        );
        return Ok(Pick::Explained(ExitCode::Ok));
    }

    // Before identity selection, an indexed gist is advisory; absent previews do not open native caches.
    let interactive = ui::prompt::may_prompt()
        && (legacy_preview || crate::tui::Signals::from_process().off.is_none());
    let labels: Vec<String> = cands
        .iter()
        .map(|(rt, p, id, indexed_gist, _, title)| {
            let gist = indexed_gist
                .clone()
                .or_else(|| {
                    legacy_preview
                        .then(|| crate::tui::screens::selector::preview(rt, p).gist)
                        .flatten()
                })
                .as_deref()
                .map(|gist| ui::truncate(gist, 60))
                .unwrap_or_else(|| "preview deferred until selection".into());
            let identity = if interactive {
                link::short(id)
            } else {
                id.clone()
            };
            match title {
                Some(title) => format!("{rt:12} {identity}  {title}  \"{gist}\""),
                None => format!("{rt:12} {identity}  \"{gist}\""),
            }
        })
        .collect();

    if !interactive {
        ui::error(
            "a session must be selected explicitly; agit asks only a person at a terminal, never inside an agent session, with --json, -y, -q or --no-tui, or in CI.",
        );
        if let Some(note) = &current_note {
            ui::hint(note);
        }
        for label in &labels {
            eprintln!("  {label}");
        }
        ui::hint(&format!("be explicit: {}", selection_command(args)));
        return Ok(Pick::Explained(ExitCode::Interactive));
    }

    let refs: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();

    match ui::prompt::select("which session to adopt?", &refs)? {
        Some(i) => {
            let (rt, _, id, _, _, _) = &cands[i];
            Ok(Pick::One(Found {
                runtime: rt,
                session_id: id.clone(),
                cwd: Some(here),
            }))
        }
        None => {
            // A dismissed picker selects nothing — list them and let the user be explicit;
            // never guess.
            ui::error("a session must be selected explicitly; the picker was dismissed.");
            for l in labels.iter().take(12) {
                println!("  {l}");
            }
            ui::hint(
                "be explicit: agit import <session-id> --from <runtime> --into <owner/repo>@<branch>",
            );
            Ok(Pick::Explained(ExitCode::Usage))
        }
    }
}

fn selection_command(args: &Args) -> String {
    let mut command = String::from("agit import <session-id>");
    for (flag, value) in [
        ("--into", args.repo.as_deref()),
        ("-n", args.name.as_deref()),
        ("-b", args.branch.as_deref()),
        ("--from", args.from.as_deref()),
        ("--onto", args.onto.as_deref()),
    ] {
        if let Some(value) = value {
            command.push_str(&format!(" {flag} {}", selection_arg(value)));
        }
    }
    if args.from.is_none() {
        command.push_str(" --from <runtime>");
    }
    if args.link_only {
        command.push_str(" --link-only");
    } else if args.repo.is_none()
        && (args.name.is_none() || (args.onto.is_none() && !args.independent))
    {
        command.push_str(if args.branch.is_some() {
            " --into <owner/repo>"
        } else {
            " --into <owner/repo>@<branch>"
        });
    } else if args.branch.is_none() && args.repo.as_deref().is_none_or(|repo| !repo.contains('@')) {
        command.push_str(" -b <branch>");
    }
    if args.privacy {
        command.push_str(" --privacy");
    }
    if args.independent {
        command.push_str(" --independent");
    }
    command
}

pub(super) fn selection_arg(value: &str) -> String {
    #[cfg(windows)]
    {
        powershell_selection_arg(value)
    }
    #[cfg(not(windows))]
    {
        if value.is_empty() || (value.starts_with('<') && value.ends_with('>')) {
            format!("'{}'", value.replace('\'', "'\\''"))
        } else {
            ui::session::shell_arg(value)
        }
    }
}

/// Adopt a session: write the link, nothing else.
///
/// **Does not read the transcript.** The version-recording step reads it; this does not repeat
/// that work.
///
/// cwd comes from the index (Codex queries the `threads` table) or from the result of
/// `sessions_for`, neither of which opens a file. When it is missing it stays empty, and
/// recording a version fills it in from the transcript.
///
/// # A repeated import keeps the agent it is already managed under
///
/// A bare `Link::new` overwrites the `agent` on an already-adopted link back to None. Once
/// written, that agent may already have been used by several commits, and erasing it makes the
/// next commit ask for the name again.
///
/// # What an existing link means
///
/// A link that exists is either a registration without a saved destination (written by a
/// SessionStart hook or `--link-only`) or a claim on a saved branch. The status line says which,
/// and what happens next: a registration is saved by this import, a claim on `destination` gets
/// its new turns recorded, and a claim elsewhere is moved only with confirmation. The link file
/// itself is never offered as something to act on; deleting it loses the claim.
fn attach(
    store: &Store,
    found: &Found,
    existing: Option<Link>,
    destination: Option<&str>,
) -> crate::Result<(Link, AttachedLink)> {
    let _guard = link::lock(store, found.runtime, &found.session_id)?;
    let path = link::link_path(store, found.runtime, &found.session_id);
    let (current, previous) = match std::fs::symlink_metadata(&path) {
        Ok(_) => {
            let bytes = std::fs::read(&path).with_context(|| {
                format!(
                    "cannot read the existing session link at {}",
                    path.display()
                )
            })?;
            let current = link::read(&path).ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot read the existing session link at {}",
                    path.display()
                )
            })?;
            (Some(current), Some(bytes))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, None),
        Err(error) => return Err(error.into()),
    };
    // Destination selection can wait on remote permissions. Its link snapshot cannot replace a
    // claim, supersession marker or watermark another writer publishes while that request waits.
    // What a settlement records about itself (its checkpoint, prefixes and time) is not a change
    // of claim, and the link written below starts from the current one, so it keeps them.
    let claim_json = |link: &Link| {
        let mut claim = link.clone();
        claim.native_checkpoint = None;
        claim.native_continuation = None;
        claim.settled_prefixes.clear();
        claim.settled_at = None;
        claim.to_json()
    };
    if current.as_ref().map(claim_json).transpose()?
        != existing.as_ref().map(claim_json).transpose()?
    {
        anyhow::bail!(
            "the session link changed during destination selection; inspect its current claim with `agit status`, then retry the import"
        );
    }
    let s = ui::theme::symbols();
    // A claim is keyed on its branch, the same way placement decides whether moving it needs
    // confirmation; a claim with unknown parts is described with them marked unknown.
    let saved_at = current.as_ref().and_then(claim_label);
    let complete = current.as_ref().and_then(saved_destination);
    let was_tracked = current.is_some();

    let mut lk = current.unwrap_or_else(|| Link::new(found.runtime, &found.session_id, None));
    if lk.session_privacy.is_none() && lk.branch.is_none() && lk.materialized_from.is_none() {
        lk.session_privacy = Some(crate::domain::session_privacy::SessionPrivacy::new(
            crate::infra::credentials::current_account()?,
        )?);
    }
    if lk.cwd.is_none() {
        lk.cwd = found.cwd.clone();
    }
    // An explicit import is the user's answer to the naming prompt, including `--link-only`.
    // Leaving the dismissal set would make the same session disappear again if its claim is
    // temporarily incomplete.
    lk.naming_ignored = false;
    link::write(store, &lk)?;
    let attached = AttachedLink {
        source: lk.source.clone(),
        session_id: lk.session_id.clone(),
        written: std::fs::read(&path).unwrap_or_default(),
        path,
        previous,
    };

    let session = format!(
        "{} {}",
        found.runtime,
        ui::bold(&link::short(&found.session_id))
    );
    match (&saved_at, destination) {
        (None, _) if !was_tracked => {
            println!("{} adopted {session}", ui::ok(s.check));
        }
        (None, Some(destination)) => println!(
            "{} {session} was registered but not saved yet; this import saves it to {destination}",
            ui::dim(s.idle)
        ),
        (None, None) => println!(
            "{} {session} was already registered and is not saved to a repository yet",
            ui::dim(s.idle)
        ),
        (Some(saved), Some(destination)) if saved == destination => {
            println!(
                "{} {session} is already saved at {saved}; this import records its new turns there",
                ui::dim(s.idle)
            );
            ui::hint(&format!("later turns: `agit commit {saved}`"));
        }
        (Some(saved), Some(destination)) => {
            println!("{} {session} is already saved at {saved}", ui::dim(s.idle));
            ui::hint(&format!(
                "importing into {destination} moves its future turns there; confirm it when asked, at a terminal"
            ));
        }
        (Some(saved), None) => {
            println!("{} {session} is already saved at {saved}", ui::dim(s.idle));
            match &complete {
                Some(saved) => ui::hint(&format!("later turns: `agit commit {saved}`")),
                None => ui::hint(&format!(
                    "its claim does not name its repository completely; import it again with `agit import {} --from {} --into <owner>/<repo>@<branch>`",
                    ui::session::shell_arg(&found.session_id),
                    ui::session::shell_arg(found.runtime)
                )),
            }
        }
    }

    let working_dir = match &lk.cwd {
        Some(c) => ui::tilde(Path::new(c)),
        None => ui::dim("unknown (filled in when a version is recorded)").to_string(),
    };
    print!("{}", ui::table::key_values(&[("working dir", working_dir)]));
    Ok((lk, attached))
}

/// `<owner>/<repo>@<branch>` for a link whose claim names all three.
fn saved_destination(lk: &Link) -> Option<String> {
    Some(format!(
        "{}/{}@{}",
        recorded_owner(lk)?,
        lk.agent.as_deref()?,
        lk.branch.as_deref()?
    ))
}

/// The session link as [`attach`] found it and as it left it.
#[derive(Debug)]
struct AttachedLink {
    source: String,
    session_id: String,
    path: PathBuf,
    /// The file's bytes before the import; `None` when there was no link.
    previous: Option<Vec<u8>>,
    written: Vec<u8>,
}

impl AttachedLink {
    /// Put the link back as it was before the import, including absent. A link that changed
    /// since this import wrote it belongs to a later writer (a settlement advancing its
    /// watermark, a concurrent import) and is left in place.
    fn restore(&self, store: &Store) {
        let _guard = match link::lock(store, &self.source, &self.session_id) {
            Ok(guard) => guard,
            Err(error) => {
                ui::warning(&format!(
                    "could not lock the session link to undo this import: {error:#}"
                ));
                return;
            }
        };
        if !std::fs::read(&self.path).is_ok_and(|current| current == self.written) {
            return;
        }
        let restored = (|| -> crate::Result<()> {
            crate::domain::stop_requests::invalidate_authority(
                store,
                &self.source,
                &self.session_id,
            )?;
            match &self.previous {
                Some(bytes) => std::fs::write(&self.path, bytes)?,
                None => std::fs::remove_file(&self.path)?,
            }
            Ok(())
        })();
        if let Err(error) = restored {
            ui::warning(&format!(
                "could not restore the session link this import changed: {error}"
            ));
        }
    }
}

/// The suggested agent name for the hint.
///
/// **It goes into the hint only; it is never used.** The difference is who decides: a name chosen
/// automatically silently decides which lineage this memory lands on, while a name in a hint
/// takes effect only once the user types it out.
fn suggested_name(cwd: Option<&str>) -> String {
    cwd.and_then(|c| {
        Path::new(c)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
    })
    .map(|n| {
        n.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect::<String>()
    })
    .filter(|n| repo::valid_name(n).is_ok())
    .unwrap_or_else(|| "<agent-name>".into())
}

/// The session's cwd.
///
/// Codex takes it from the `threads` table, with no file opened. Claude Code returns None — it
/// has no equivalent index, and recording a version fills it in from the transcript anyway.
///
/// **Cursor must get it here.** Its transcript carries no cwd field at all, so the "fill it in by
/// parsing the transcript" route does not exist, and a cwd not recorded at import time is lost
/// for good. The cost is opening one file ([`adapter::Adapter::parse_at`] infers it from the slug
/// in the path plus the absolute paths in the body), and this is the **one** session the user
/// picked deliberately — affordable.
fn cwd_of(runtime: &str, session_id: &str, path: &Path) -> Option<String> {
    match runtime {
        "codex" => adapter::codex_index::thread_by_id(session_id).and_then(|t| t.cwd),
        "cursor" => adapter::get(runtime).ok()?.parse_at(path).ok()?.cwd,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::meta::{self, Meta};
    use clap::Parser;

    /// `--into` takes its checkout's spelling before anything reads it, owner and repository
    /// alike, and keeps the branch and selector it was given. An import that normalized only its
    /// permission check would still land in, and record links for, a second checkout of the typed
    /// spelling on a disk that keeps case; one that rewrote what is not a slug would change the
    /// refusal a malformed target gets.
    #[test]
    fn the_destination_takes_its_checkouts_spelling() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("repos/alice/Notes")).unwrap();
        let _env = crate::infra::config::env_lock();
        let old_home = std::env::var_os("AGIT_HOME");
        unsafe {
            std::env::set_var("AGIT_HOME", home.path());
        }
        let spelled = [
            spelled_destination("Alice/notes@work#1"),
            spelled_destination("alice/NOTES"),
            spelled_destination("notes@work"),
        ];
        unsafe {
            match old_home {
                Some(value) => std::env::set_var("AGIT_HOME", value),
                None => std::env::remove_var("AGIT_HOME"),
            }
        }
        assert_eq!(spelled, ["alice/Notes@work#1", "alice/Notes", "notes@work"]);
    }

    #[derive(Parser)]
    struct W {
        #[command(flatten)]
        a: super::Args,
    }

    /// Bundle imports require explicit placement and survive the ordinary recording path.
    #[test]
    fn doubao_bundle_import_records_private_carrier_and_public_history() {
        if crate::rc::in_isolated_test(
            "commands::import::tests::doubao_bundle_import_records_private_carrier_and_public_history",
        ) {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let workspace = home.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        // SAFETY: this test runs alone in its child process.
        unsafe {
            for variable in [
                "AGIT_SESSION",
                "AGIT_LOCAL_AGENT_ID",
                "AGIT_AUTH_TOKEN",
                "AGIT_TOKEN",
                "CLAUDE_SESSION_ID",
                "CODEX_THREAD_ID",
            ] {
                std::env::remove_var(variable);
            }
            std::env::set_var("AGIT_HOME", home.path().join("agit"));
            std::env::set_var("HOME", home.path());
            std::env::set_var("USERPROFILE", home.path());
            std::env::set_var("AGIT_HUB_URL", "http://127.0.0.1:1");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            std::env::set_var(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            );
            std::env::set_var("GIT_AUTHOR_NAME", "Synthetic Author");
            std::env::set_var("GIT_AUTHOR_EMAIL", "synthetic@example.invalid");
            std::env::set_var("GIT_COMMITTER_NAME", "Synthetic Author");
            std::env::set_var("GIT_COMMITTER_EMAIL", "synthetic@example.invalid");
        }
        std::env::set_current_dir(&workspace).unwrap();
        crate::domain::privacy::worker::check_in_process();
        use crate::infra::credentials::{self, HubCredential};
        credentials::save_at(
            &config::credentials_path("http://127.0.0.1:1").unwrap(),
            &HubCredential {
                account_id: None,
                username: "alice".into(),
                email: None,
                hub: Some("http://127.0.0.1:1".into()),
                access_token: "synthetic-test-access".into(),
                access_expires_at: "2099-01-01T00:00:00Z".into(),
                refresh_token: "synthetic-test-refresh".into(),
                refresh_expires_at: "2099-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
        let repo_dir = config::repo_dir("alice", "doubao").unwrap();
        let repo = Repo::init(&repo_dir).unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        crate::domain::meta::write(repo.root(), &crate::domain::meta::Meta::new_file_line())
            .unwrap();
        repo.add_all().unwrap();
        repo.commit("Synthetic file line").unwrap();
        let source = home.path().join("bundle");
        std::fs::create_dir(&source).unwrap();
        crate::adapter::doubao_work::tests::fixture(&source);
        let observation = crate::adapter::doubao_work::load_bundle(&source).unwrap();
        let source_arg = source.to_str().unwrap();
        let argv = [
            "x",
            "--bundle",
            source_arg,
            "--from",
            "doubao-work",
            "--into",
            "alice/doubao@work",
            "--independent",
        ];
        assert!(!wants_tui(&W::try_parse_from(argv).unwrap().a));
        assert!(W::try_parse_from(["x", "--bundle", source_arg]).is_err());
        assert!(
            W::try_parse_from([
                "x",
                "--bundle",
                source_arg,
                "--from",
                "doubao-work",
                "--into",
                "alice/doubao@work",
                "--independent",
                "--link-only"
            ])
            .is_err()
        );
        let original = std::fs::read(source.join("artifact.txt")).unwrap();
        std::fs::write(source.join("artifact.txt"), b"corrupt").unwrap();
        assert!(run_with_output(W::try_parse_from(argv).unwrap().a, false).is_err());
        assert!(
            !config::agit_home()
                .unwrap()
                .join("sources/doubao-work")
                .exists()
        );
        std::fs::write(source.join("artifact.txt"), &original).unwrap();
        assert_eq!(
            run_with_output(W::try_parse_from(argv).unwrap().a, false).unwrap(),
            ExitCode::Ok
        );
        let store = Store::at(config::store_root().unwrap());
        let link = link::get(&store, "doubao-work", &observation.id).unwrap();
        assert_eq!(link.branch.as_deref(), Some("work"));
        assert_eq!(link.read().unwrap(), observation.raw);
        let parsed = link.parse().unwrap();
        assert_eq!(parsed.counts().prompts, 1);
        assert_eq!(parsed.counts().tools, 1);
        let log = crate::domain::storage::materialize_at(
            &repo_dir,
            "refs/heads/work",
            crate::domain::meta::LOG_FILE,
        )
        .unwrap();
        assert!(log.contains("Read the synthetic artifact."));
        assert!(log.contains("PRIVATE-NATIVE-EXT"));
        let commit = repo.git(&["rev-parse", "refs/heads/work"]).unwrap();
        let (metadata, frozen_log, view) =
            crate::domain::privacy_publication::read_snapshot(&repo, commit.trim()).unwrap();
        let projection = crate::domain::privacy_publication::project_session(
            &crate::domain::privacy::PrivacyPolicy::default(),
            &mut crate::domain::privacy_paths::PathAliasStore::default(),
            Some("work"),
            &frozen_log,
            &view,
            &metadata,
            &crate::domain::redact::Redactor::new(Default::default()),
        )
        .unwrap();
        let public_log = projection.log();
        assert!(public_log.contains("Read the synthetic artifact."));
        assert!(!public_log.contains("PRIVATE-NATIVE-EXT"));
        assert!(!public_log.contains("PRIVATE-TOOL-CONTEXT"));
        assert!(!public_log.contains("AKIA4X7QZ2M5RT6VW3JH"));
        assert_eq!(
            std::fs::read(source.join("artifact.txt")).unwrap(),
            original
        );
        let api_source = home.path().join("api-bundle");
        std::fs::create_dir(&api_source).unwrap();
        crate::adapter::doubao_work::tests::api_fixture(&api_source);
        let api_observation = crate::adapter::doubao_work::load_bundle(&api_source).unwrap();
        assert_eq!(
            run_with_output(
                W::try_parse_from([
                    "x",
                    "--bundle",
                    api_source.to_str().unwrap(),
                    "--from",
                    "doubao-work",
                    "--into",
                    "alice/doubao@api-work",
                    "--independent"
                ])
                .unwrap()
                .a,
                false
            )
            .unwrap(),
            ExitCode::Ok
        );
        let api_link = link::get(&store, "doubao-work", &api_observation.id).unwrap();
        assert_eq!(api_link.parse().unwrap().counts().prompts, 2);
        let settled = crate::domain::storage::materialize_at(
            &repo_dir,
            "refs/heads/api-work",
            crate::domain::meta::LOG_FILE,
        )
        .unwrap();
        let settled_native = crate::domain::transcript::unwrap_strict(&settled).unwrap();
        let settled_session = crate::adapter::get("doubao-work")
            .unwrap()
            .parse(&settled_native)
            .unwrap();
        assert_eq!(settled_session.counts().prompts, 1);
        assert_eq!(settled_session.counts().tools, 0);
        assert!(
            !settled_session
                .events
                .iter()
                .any(|event| event.text.as_deref() == Some("Pending synthetic request."))
        );
    }

    /// The interface represents the bare command exactly. An option-bearing invocation stays on
    /// the command path so no requested operation is hidden or dropped by the picker.
    #[test]
    fn only_the_zero_argument_form_enters_the_import_picker() {
        assert!(wants_tui(&W::try_parse_from(["x"]).unwrap().a));
        for argv in [
            vec!["x", "SESSION"],
            vec!["x", "--from", "codex"],
            vec!["x", "--link-only"],
            vec!["x", "--privacy"],
            vec!["x", "--into", "nana/payments@work"],
        ] {
            let args = W::try_parse_from(argv).unwrap().a;
            assert!(!wants_tui(&args));
        }
    }

    #[cfg(unix)]
    #[test]
    fn selection_arguments_round_trip_literal_values_through_the_shell() {
        let values = [
            "",
            "<work>",
            "<work'literal>",
            "@branch",
            "work;literal'branch",
        ];
        let arguments = values.map(selection_arg).join(" ");
        let output = std::process::Command::new("sh")
            .args(["-c", &format!("printf '%s\\0' {arguments}")])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let expected: Vec<u8> = values
            .iter()
            .flat_map(|value| value.bytes().chain(std::iter::once(0)))
            .collect();
        assert_eq!(output.stdout, expected);
        assert!(output.stderr.is_empty(), "{output:?}");
    }

    /// `main` (the file line) plus someone else's session branch, HEAD parked on the latter —
    /// the situation where "the repo's current checkout" is not the target branch.
    fn repo_with_a_foreign_session() -> (tempfile::TempDir, Repo) {
        let d = tempfile::tempdir().unwrap();
        let r = Repo::init(&d.path().join("alice/photo")).unwrap();
        super::super::init::scaffold(r.root()).unwrap();
        r.add_all().unwrap();
        r.commit("agit: init (main file line)").unwrap();

        r.git(&["branch", "theirs"]).unwrap();
        r.switch("theirs").unwrap();
        meta::ensure_session_dir(r.root()).unwrap();
        std::fs::write(r.root().join(meta::LOG_FILE), "{\"_raw\":\"theirs\"}\n").unwrap();
        meta::write(
            r.root(),
            &Meta::new_session_line("codex".into(), "/other".into()),
        )
        .unwrap();
        r.add_all().unwrap();
        r.commit("agit: claim session line theirs").unwrap();
        (d, r)
    }

    /// A new session branch is born off the **`main` file line**, not off the repo's current
    /// checkout.
    ///
    /// Growing off the current checkout carries another session's transcript along, and the first
    /// settlement hits "already claimed by another session" — a repo then holds one session and
    /// no more.
    #[test]
    fn a_new_session_branch_is_born_off_the_file_line_not_the_current_checkout() {
        let (_d, r) = repo_with_a_foreign_session();
        assert_eq!(r.current_branch().as_deref(), Some("theirs"));
        assert_eq!(birth_base(&r).as_deref(), Some("main"));

        r.git(&["branch", "mine", &birth_base(&r).unwrap()])
            .unwrap();
        // A branch grown off main carries the shared files and not one byte of the other
        // transcript.
        assert!(r.show("refs/heads/mine", "AGENTS.md").is_some());
        assert!(r.show("refs/heads/mine", meta::LOG_FILE).is_none());
        assert!(
            meta::is_file_line_at(&r, "refs/heads/mine"),
            "the base is the file line"
        );
    }

    /// A legacy repo with no `main` still yields a base (the current head) instead of failing.
    #[test]
    fn a_legacy_repo_without_main_still_has_a_base() {
        let d = tempfile::tempdir().unwrap();
        let r = Repo::init(&d.path().join("legacy")).unwrap();
        assert_eq!(birth_base(&r), None, "an empty repo has no base");
        std::fs::write(r.root().join("x"), "1").unwrap();
        r.add_all().unwrap();
        r.commit("one").unwrap();
        r.git(&["branch", "-m", "main", "solo"]).unwrap();
        assert_eq!(birth_base(&r).as_deref(), Some("HEAD"));
    }

    /// A failed import leaves no ghost branch and no moved checkout.
    ///
    /// The shape this pins: a refused import leaves a branch ref pointing at someone else's
    /// commit and the repo checkout moved onto it, and the `agit push` that follows (which only
    /// knows `current_branch`) publishes that ghost branch to the hub.
    #[test]
    fn a_refused_import_leaves_no_ghost_branch_and_no_moved_checkout() {
        let (_d, r) = repo_with_a_foreign_session();
        // Import half-done: the branch is created and the checkout has moved onto it.
        r.git(&["branch", "ghost", "main"]).unwrap();
        r.switch("ghost").unwrap();
        let oid = r
            .git(&["rev-parse", "refs/heads/ghost"])
            .unwrap()
            .trim()
            .to_string();
        let landing = Landing {
            slug: "owner/project".into(),
            claim_source: "codex".into(),
            claim_session: "AB".into(),
            previous_image: None,
            repo_dir: r.root().to_path_buf(),
            branch: "ghost".into(),
            created: true,
            created_oid: Some(oid),
            prev_checkout: Some("theirs".into()),
            store: Store::at(r.root().join("store")),
            prev_link: None,
            claimed_path: PathBuf::new(),
            claimed_bytes: vec![],
        };

        landing.rollback();

        assert!(!r.has_ref("refs/heads/ghost"), "the ghost ref must be gone");
        assert_eq!(
            r.current_branch().as_deref(),
            Some("theirs"),
            "the checkout must be restored"
        );
        assert!(r.has_ref("refs/heads/main"), "no other branch is touched");
    }

    /// Deleting the branch this import created carries an expected OID: a branch someone else
    /// advanced is left in place.
    #[test]
    fn rollback_leaves_a_branch_someone_else_advanced() {
        let (_d, r) = repo_with_a_foreign_session();
        r.git(&["branch", "line", "main"]).unwrap();
        let oid = r
            .git(&["rev-parse", "refs/heads/line"])
            .unwrap()
            .trim()
            .to_string();
        let landing = Landing {
            slug: "owner/project".into(),
            claim_source: "codex".into(),
            claim_session: "AB".into(),
            previous_image: None,
            repo_dir: r.root().to_path_buf(),
            branch: "line".into(),
            created: true,
            created_oid: Some(oid),
            prev_checkout: None,
            store: Store::at(r.root().join("store")),
            prev_link: None,
            claimed_path: PathBuf::new(),
            claimed_bytes: vec![],
        };
        // Someone else lands a new commit on this branch.
        r.git(&["switch", "line"]).unwrap();
        std::fs::write(r.root().join("f"), "x").unwrap();
        r.git(&["add", "."]).unwrap();
        r.git(&["commit", "-m", "advanced"]).unwrap();
        r.git(&["switch", "main"]).unwrap();

        landing.rollback();
        assert!(r.has_ref("refs/heads/line"), "an advanced branch is kept");
    }

    /// The rollback's link restore is a CAS: when the link was advanced between the snapshot and
    /// the rollback, the old snapshot must not go back.
    #[test]
    fn rollback_leaves_a_link_someone_else_advanced() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::at(d.path().join("store"));
        let mut prev = Link::new("codex", "AB", None);
        prev.branch = Some("old".into());
        let mut claimed = prev.clone();
        claimed.branch = Some("new".into());
        let claimed_path = link::write(&store, &claimed).unwrap();
        let claimed_bytes = std::fs::read(&claimed_path).unwrap();
        // A concurrent settlement advanced the link: the disk no longer holds what this claim
        // wrote.
        let mut advanced = claimed.clone();
        advanced.baseline_bytes = Some(999);
        link::write(&store, &advanced).unwrap();
        let (_rd, r) = repo_with_a_foreign_session();
        let landing = Landing {
            slug: "owner/project".into(),
            claim_source: "codex".into(),
            claim_session: "AB".into(),
            previous_image: None,
            repo_dir: r.root().to_path_buf(),
            branch: "x".into(),
            created: false,
            created_oid: None,
            prev_checkout: None,
            store: store.clone(),
            prev_link: Some(prev),
            claimed_path,
            claimed_bytes,
        };
        landing.rollback();
        let now = link::get(&store, "codex", "AB").unwrap();
        assert_eq!(now.baseline_bytes, Some(999), "watermark is not rewound");
        assert_eq!(now.branch.as_deref(), Some("new"));
    }

    /// A failed selected import removes only its own claim, or restores the exact prior image.
    #[test]
    fn selected_rollback_retains_raw_unknown_fields_and_preserves_concurrent_claims() {
        for prior in [
            None,
            Some(b"{\"extension\":true,\"agent\":\"prior\"}\n".to_vec()),
        ] {
            for advanced in [false, true] {
                let (directory, repo) = repo_with_a_foreign_session();
                let store = Store::at(directory.path().join("store"));
                let claimed = Link::new("codex", "AB", None);
                let claimed_path = link::write(&store, &claimed).unwrap();
                let claimed_bytes = std::fs::read(&claimed_path).unwrap();
                let landing = Landing {
                    repo_dir: repo.root().to_owned(),
                    slug: "owner/project".into(),
                    branch: "unused".into(),
                    created: false,
                    created_oid: None,
                    prev_checkout: None,
                    store: store.clone(),
                    prev_link: None,
                    claim_source: "codex".into(),
                    claim_session: "AB".into(),
                    claimed_path: claimed_path.clone(),
                    claimed_bytes,
                    previous_image: Some(prior.clone()),
                };
                if advanced {
                    std::fs::write(&claimed_path, b"concurrent image").unwrap();
                }
                landing.rollback();
                if advanced {
                    assert_eq!(std::fs::read(&claimed_path).unwrap(), b"concurrent image");
                } else if let Some(prior) = &prior {
                    assert_eq!(std::fs::read(&claimed_path).unwrap(), *prior);
                } else {
                    assert!(!claimed_path.exists());
                }
            }
        }
    }

    /// An in-flight first turn makes settlement a no-op. The claim must already
    /// be durable so the next argument-free commit can recover the live transcript.
    #[test]
    fn an_in_flight_import_persists_its_branch_claim() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::at(d.path().join("store"));
        let mut lk = Link::new("codex", "AB", Some(Path::new("/repo/one")));

        persist_branch_claim(&store, &mut lk, "alice", "photo", "work").unwrap();

        let saved = link::get(&store, "codex", "AB").unwrap();
        assert_eq!(saved.agent.as_deref(), Some("photo"));
        assert_eq!(saved.branch.as_deref(), Some("work"));
    }

    /// Only a complete matching identity can reuse its claim without confirmation.
    #[test]
    fn a_claim_is_elsewhere_when_any_identity_component_differs() {
        let mut lk = Link::new("codex", "AB", Some(Path::new("/repo/one")));
        assert_eq!(claimed_elsewhere(&lk, "alice", "photo", "work"), None);
        lk.branch = Some("work".into());
        assert_eq!(
            claimed_elsewhere(&lk, "alice", "photo", "work").as_deref(),
            Some("<unknown-owner>/<unknown-repo>@work")
        );
        lk.agent = Some("photo".into());
        assert_eq!(
            claimed_elsewhere(&lk, "alice", "photo", "work").as_deref(),
            Some("<unknown-owner>/photo@work")
        );
        lk.owner = Some(String::new());
        assert_eq!(
            claimed_elsewhere(&lk, "alice", "photo", "work").as_deref(),
            Some("<unknown-owner>/photo@work")
        );
        lk.owner = Some("alice".into());
        assert_eq!(claimed_elsewhere(&lk, "alice", "photo", "work"), None);
        for (owner, agent, branch) in [
            ("bob", "photo", "work"),
            ("alice", "notes", "work"),
            ("alice", "photo", "other"),
        ] {
            assert_eq!(
                claimed_elsewhere(&lk, owner, agent, branch).as_deref(),
                Some("alice/photo@work")
            );
        }
    }

    #[test]
    fn explicit_import_clears_a_naming_dismissal() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("store"));
        let mut existing = Link::new("codex", "AB", Some(Path::new("/repo/one")));
        existing.naming_ignored = true;
        link::write(&store, &existing).unwrap();
        let found = Found {
            runtime: "codex",
            session_id: "AB".into(),
            cwd: Some("/repo/one".into()),
        };

        let (attached, _) = attach(&store, &found, Some(existing), None).unwrap();

        assert!(!attached.naming_ignored);
        assert!(!link::get(&store, "codex", "AB").unwrap().naming_ignored);
    }

    /// Destination selection must not rewind a claim or its settlement state after a delayed lookup.
    #[test]
    fn attach_preserves_a_link_changed_during_destination_selection() {
        for previously_present in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::at(dir.path().join("store"));
            let mut old = Link::new("codex", "AB", Some(Path::new("/repo/one")));
            old.owner = Some("alice".into());
            old.agent = Some("photo".into());
            old.branch = Some("work".into());
            let expected = previously_present.then(|| old.clone());
            let mut current = old;
            current.owner = Some("organization".into());
            current.branch = Some("continued".into());
            current.superseded_by = Some("replacement".into());
            current.baseline_bytes = Some(17);
            current.baseline_hash = Some("new-baseline".into());
            let path = link::write(&store, &current).unwrap();
            let before = std::fs::read(&path).unwrap();
            let found = Found {
                runtime: "codex",
                session_id: "AB".into(),
                cwd: Some("/repo/one".into()),
            };
            let error = attach(&store, &found, expected, None).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("changed during destination selection")
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    /// Unreadable existing metadata is evidence to preserve, never a fresh adoption slot.
    #[test]
    fn attach_preserves_an_unreadable_existing_link() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("store"));
        let path = link::write(&store, &Link::new("codex", "AB", None)).unwrap();
        std::fs::write(&path, "{incomplete").unwrap();
        let found = Found {
            runtime: "codex",
            session_id: "AB".into(),
            cwd: None,
        };
        assert!(attach(&store, &found, None, None).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{incomplete");
    }

    /// Placement cannot recreate a lost attachment or overwrite unreadable supersession evidence.
    #[test]
    fn branch_placement_preserves_a_missing_or_unreadable_attached_link() {
        const CHILD: &str = "AGIT_TEST_PLACEMENT_FINAL_LINK_CHILD";
        const COMPLETE: &str = "placement final-link controls completed";
        if std::env::var_os(CHILD).is_none() {
            let isolated = tempfile::tempdir().unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "commands::import::tests::branch_placement_preserves_a_missing_or_unreadable_attached_link",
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
            let (directory, repo) = repo_with_a_foreign_session();
            let store = Store::at(directory.path().join("store"));
            let found = Found {
                runtime: "codex",
                session_id: "AB".into(),
                cwd: None,
            };
            let (mut lk, _) = attach(&store, &found, None, None).unwrap();
            let path = link::link_path(&store, found.runtime, &found.session_id);
            let evidence = b"{\"superseded_by\":\"replacement\",";
            if malformed {
                std::fs::write(&path, evidence).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
            let before_refs = repo.git(&["show-ref"]).unwrap();
            let before_checkout = repo.current_branch();
            let repo_dir = repo.root().to_path_buf();
            let result = birth_session_branch(
                &mut lk,
                &store,
                "photo",
                "alice",
                "alice",
                repo_dir.clone(),
                repo,
                "recovery".into(),
                None,
                None,
                None,
                None,
            );
            assert!(matches!(result.unwrap(), Placed::Refused(ExitCode::Policy)));
            if malformed {
                assert_eq!(std::fs::read(&path).unwrap(), evidence);
            } else {
                assert!(!path.exists());
            }
            let repo = Repo::open(&repo_dir).unwrap();
            assert_eq!(repo.git(&["show-ref"]).unwrap(), before_refs);
            assert_eq!(repo.current_branch(), before_checkout);
            assert_eq!(lk.owner, None);
            assert_eq!(lk.agent, None);
            assert_eq!(lk.branch, None);
        }
        println!("{COMPLETE}");
    }

    /// A selected checkout and commit survive name drift; locked placement still rejects lost evidence.
    #[test]
    fn prepared_target_is_consumed_and_revalidated_under_the_claim_lock() {
        const CHILD: &str = "AGIT_TEST_IMPORT_TARGET_CHILD";
        const COMPLETE: &str = "prepared target controls completed";
        if std::env::var_os(CHILD).is_none() {
            let isolated = tempfile::tempdir().unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args([
                "--exact", "commands::import::tests::prepared_target_is_consumed_and_revalidated_under_the_claim_lock", "--nocapture",
            ]).env_clear();
            for key in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "ComSpec"] {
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
                .env("GIT_CONFIG_GLOBAL", isolated.path().join("absent-config"))
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains(COMPLETE));
            return;
        }
        fn repository(owner: &str, name: &str) -> Repo {
            let repo = Repo::init(&config::repo_dir(owner, name).unwrap()).unwrap();
            repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
            meta::write(repo.root(), &Meta::new_file_line()).unwrap();
            repo.add_all().unwrap();
            repo.commit("synthetic file line").unwrap();
            repo
        }
        let store = Store::open_or_init().unwrap();
        for shape in ["stable", "object", "claim", "repository", "grafts"] {
            let repo = repository("alice", shape);
            let oid = repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned();
            repo.git(&["branch", "base", &oid]).unwrap();
            let found = Found {
                runtime: "codex",
                session_id: shape.into(),
                cwd: None,
            };
            let mut lk = Link::new(found.runtime, &found.session_id, None);
            let args = W::parse_from([
                "x", shape, "--from", "codex", "-n", shape, "-b", "selected", "--onto", "base",
            ])
            .a;
            let TargetSelection::Ready(selected) =
                prepare_target(&lk, shape, "alice", &args, None, None).unwrap()
            else {
                panic!("the explicit base must be selectable");
            };
            let repo_dir = selected.repo_dir.clone();
            assert_eq!(selected.onto_commit.as_deref(), Some(oid.as_str()));
            if shape == "stable" {
                let other = repository("bob", shape);
                let other_refs = other.git(&["show-ref"]).unwrap();
                let tree = repo.git(&["rev-parse", "HEAD^{tree}"]).unwrap();
                let advanced = repo
                    .git(&["commit-tree", &tree, "-p", &oid, "-m", "advanced name"])
                    .unwrap();
                repo.git(&["update-ref", "refs/heads/base", &advanced])
                    .unwrap();
                selected.verify().unwrap();
                lk = attach(&store, &found, None, None).unwrap().0;
                let placed =
                    place_on_branch(&mut lk, &store, shape, "alice", &selected, None).unwrap();
                assert!(matches!(placed, Placed::Ready(_)));
                assert_eq!(repo.git(&["rev-parse", "selected^"]).unwrap().trim(), oid);
                assert_eq!(other.git(&["show-ref"]).unwrap(), other_refs);
                assert_eq!(
                    (lk.owner.as_deref(), lk.agent.as_deref()),
                    (Some("alice"), Some(shape))
                );
                continue;
            }
            lk = attach(&store, &found, None, None).unwrap().0;
            let guard = link::lock(&store, found.runtime, &found.session_id).unwrap();
            let worker_store = store.clone();
            let worker = std::thread::spawn(move || {
                place_on_branch(&mut lk, &worker_store, shape, "alice", &selected, None)
            });
            use fs2::FileExt as _;
            use sha2::Digest as _;
            let mut digest = sha2::Sha256::new();
            digest.update(format!("alice/{shape}").as_bytes());
            digest.update([0]);
            digest.update(b"selected");
            let lock_path = store
                .root()
                .join(".locks/branches")
                .join(format!("{}.lock", hex::encode(digest.finalize())));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                if let Ok(file) = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&lock_path)
                {
                    match file.try_lock_exclusive() {
                        Ok(()) => fs2::FileExt::unlock(&file).unwrap(),
                        Err(error)
                            if error.raw_os_error()
                                == fs2::lock_contended_error().raw_os_error() =>
                        {
                            break;
                        }
                        Err(error) => panic!("{error}"),
                    }
                }
                assert!(
                    !worker.is_finished(),
                    "placement completed without the held claim lock"
                );
                assert!(
                    std::time::Instant::now() < deadline,
                    "placement did not reach its branch lock"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let path = link::link_path(&store, found.runtime, &found.session_id);
            match shape {
                "object" => {
                    std::fs::remove_file(
                        repo_dir
                            .join(".git/objects")
                            .join(&oid[..2])
                            .join(&oid[2..]),
                    )
                    .unwrap();
                }
                "claim" => {
                    let mut current = link::get(&store, found.runtime, &found.session_id).unwrap();
                    current.owner = Some("bob".into());
                    current.agent = Some("other".into());
                    current.branch = Some("continued".into());
                    link::write(&store, &current).unwrap();
                }
                "repository" => {
                    match std::fs::rename(&repo_dir, repo_dir.with_extension("retained")) {
                        Ok(()) => {}
                        #[cfg(windows)]
                        Err(error) if error.raw_os_error() == Some(5) => {
                            // Open child handles can fence a Windows directory rename. Replacing
                            // its leaf Git directory still changes the selected repository identity.
                            assert!(repo_dir.is_dir());
                            assert!(!repo_dir.with_extension("retained").exists());
                            std::fs::rename(
                                repo_dir.join(".git"),
                                repo_dir.with_extension("retained-git"),
                            )
                            .unwrap();
                        }
                        Err(error) => panic!("cannot replace the selected repository: {error}"),
                    }
                    repository("alice", shape);
                }
                "grafts" => {
                    std::fs::write(repo_dir.join(".git/info/grafts"), format!("{oid}\n")).unwrap();
                }
                _ => unreachable!(),
            }
            let before_link = std::fs::read(&path).unwrap();
            let current_repo = Repo::at(&repo_dir);
            let git_image = || {
                walkdir::WalkDir::new(repo_dir.join(".git"))
                    .into_iter()
                    .map(|entry| entry.unwrap())
                    .filter(|entry| entry.file_type().is_file())
                    .map(|entry| {
                        (
                            entry.path().to_owned(),
                            std::fs::read(entry.path()).unwrap(),
                        )
                    })
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            let before_git = git_image();
            drop(guard);
            let outcome = worker.join().unwrap().unwrap();
            assert!(matches!(outcome, Placed::Refused(ExitCode::Policy)));
            assert_eq!(std::fs::read(path).unwrap(), before_link);
            assert_eq!(git_image(), before_git);
            assert!(!current_repo.has_ref("refs/heads/selected"));
        }
        println!("{COMPLETE}");
    }

    #[test]
    fn no_all_flag_exists() {
        // "by session id only, never import everything" is a deliberate product decision: of
        // 18858 sessions on this machine, 18745 are the residue of automated batch runs, and
        // importing all of them makes an agent's memory meaningless.
        for flag in ["--all", "-a"] {
            assert!(
                W::try_parse_from(["x", flag]).is_err(),
                "`{flag}` must not exist"
            );
        }
    }

    /// The name is the point of this command, yet it stays an optional argument — an
    /// already-adopted session reuses the agent it is already managed under.
    #[test]
    fn the_name_is_a_flag_not_a_second_positional() {
        // A second positional argument fights the session id: which does `agit import photo` mean?
        assert!(W::try_parse_from(["x", "AB", "photo"]).is_err());
        assert_eq!(
            W::parse_from(["x", "AB", "-n", "photo"]).a.name.as_deref(),
            Some("photo")
        );
        assert!(W::parse_from(["x", "AB"]).a.name.is_none());
    }

    /// The offline route stays, and it is opt-in.
    #[test]
    fn link_only_is_opt_in() {
        assert!(
            !W::parse_from(["x", "AB"]).a.link_only,
            "the default records a version"
        );
        assert!(W::parse_from(["x", "AB", "--link-only"]).a.link_only);
    }

    /// An explicit base must describe the destination's attachment line, not merely a merged input.
    #[test]
    fn an_existing_destination_checks_the_explicit_onto_base() {
        let d = tempfile::tempdir().unwrap();
        let repo = Repo::init(&d.path().join("repo")).unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        super::super::init::scaffold(repo.root()).unwrap();
        repo.add_all().unwrap();
        repo.commit("main file line").unwrap();
        let base = repo.git(&["rev-parse", "HEAD"]).unwrap();
        repo.git(&["branch", "work", &base]).unwrap();
        repo.git(&["branch", "side", &base]).unwrap();
        let tree = repo.git(&["rev-parse", "HEAD^{tree}"]).unwrap();
        let first = repo
            .git(&["commit-tree", &tree, "-p", &base, "-m", "work"])
            .unwrap();
        let side = repo
            .git(&["commit-tree", &tree, "-p", &base, "-m", "side"])
            .unwrap();
        let merged = repo
            .git(&[
                "commit-tree",
                &tree,
                "-p",
                &first,
                "-p",
                &side,
                "-m",
                "merged",
            ])
            .unwrap();
        repo.git(&["update-ref", "refs/heads/work", &merged])
            .unwrap();
        repo.git(&["update-ref", "refs/heads/side", &side]).unwrap();

        assert!(existing_onto_is_lineage(&repo, "work", &merged).unwrap());
        assert!(existing_onto_is_lineage(&repo, "work", &first).unwrap());
        assert!(existing_onto_is_lineage(&repo, "work", &base).unwrap());
        assert!(!existing_onto_is_lineage(&repo, "work", &side).unwrap());
        let unrelated = repo
            .git(&["commit-tree", &tree, "-m", "independent"])
            .unwrap();
        assert!(!existing_onto_is_lineage(&repo, "work", &unrelated).unwrap());

        let store = Store::at(d.path().join("store"));
        let mut lk = Link::new("codex", "synthetic-session", None);
        lk.owner = Some("alice".into());
        lk.agent = Some("repo".into());
        lk.branch = Some("work".into());
        let link_path = link::write(&store, &lk).unwrap();
        let link_before = std::fs::read(&link_path).unwrap();
        let refs_before = repo.git(&["show-ref"]).unwrap();
        let checkout_before = repo.current_branch();
        let placed = birth_session_branch(
            &mut lk,
            &store,
            "repo",
            "alice",
            "alice",
            repo.root().to_path_buf(),
            Repo::at(repo.root()),
            "work".into(),
            Some(side),
            None,
            None,
            None,
        )
        .unwrap();
        assert!(matches!(placed, Placed::Refused(ExitCode::Policy)));
        assert_eq!(std::fs::read(link_path).unwrap(), link_before);
        assert_eq!(repo.git(&["show-ref"]).unwrap(), refs_before);
        assert_eq!(repo.current_branch(), checkout_before);
    }

    /// A matching tip cannot hide a later failure to read its first-parent ancestry.
    #[test]
    fn existing_onto_requires_a_successful_walk_after_a_matching_tip() {
        let directory = tempfile::tempdir().unwrap();
        let repo = Repo::init(&directory.path().join("repo")).unwrap();
        super::super::init::scaffold(repo.root()).unwrap();
        repo.add_all().unwrap();
        repo.commit("root").unwrap();
        let root = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let tree = repo.git(&["rev-parse", "HEAD^{tree}"]).unwrap();
        let middle = repo
            .git(&["commit-tree", &tree, "-p", &root, "-m", "middle"])
            .unwrap();
        let tip = repo
            .git(&["commit-tree", &tree, "-p", &middle, "-m", "tip"])
            .unwrap();
        repo.git(&["update-ref", "refs/heads/work", &tip]).unwrap();
        std::fs::remove_file(
            repo.root()
                .join(".git/objects")
                .join(&root[..2])
                .join(&root[2..]),
        )
        .unwrap();

        let mut saw_tip = false;
        let walk = repo.git_stream_split(
            &["rev-list", "--first-parent", "refs/heads/work", "--"],
            b'\n',
            |oid| {
                saw_tip |= oid == tip.as_bytes();
                Ok(())
            },
        );
        assert!(saw_tip);
        assert!(walk.is_err());
        assert!(existing_onto_is_lineage(&repo, "work", &tip).is_err());
    }

    #[test]
    fn importing_onto_legacy_history_publishes_a_migrated_tip_with_exact_rollback() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::at(directory.path().join("store"));
        let repo_dir = directory.path().join("repos/alice/history");
        let repo = Repo::init(&repo_dir).unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        super::super::init::scaffold(repo.root()).unwrap();
        repo.add_all().unwrap();
        repo.commit("main file line").unwrap();
        let main = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let mut legacy = Meta::new(
            "agit-1111111111111111111111111111111111111111".into(),
            "codex".into(),
            "/project".into(),
        );
        legacy.layout = meta::LayoutVersion::V0;
        meta::write(repo.root(), &legacy).unwrap();
        std::fs::write(repo.root().join(meta::LEGACY_LOG_FILE), []).unwrap();
        std::fs::write(repo.root().join(meta::LEGACY_VIEW_FILE), []).unwrap();
        repo.add_all().unwrap();
        repo.commit("legacy session").unwrap();
        let frozen = repo.git(&["rev-parse", "HEAD"]).unwrap();
        repo.git(&["reset", "--hard", &main]).unwrap();
        let mut lk = Link::new("codex", "inflight", None);
        link::write(&store, &lk).unwrap();
        let placed = birth_session_branch(
            &mut lk,
            &store,
            "history",
            "alice",
            "alice",
            repo_dir.clone(),
            repo,
            "replay".into(),
            Some(frozen.clone()),
            None,
            None,
            None,
        )
        .unwrap();
        let Placed::Ready(landing) = placed else {
            panic!("the unclaimed legacy lineage must be importable");
        };
        let repo = Repo::open(&repo_dir).unwrap();
        let published = repo.git(&["rev-parse", "refs/heads/replay"]).unwrap();
        assert_eq!(landing.created_oid.as_deref(), Some(published.as_str()));
        assert_eq!(
            meta::read_at_ref(&repo, &published).unwrap().layout,
            meta::LayoutVersion::V1
        );
        assert_eq!(repo.git(&["rev-parse", "replay^1"]).unwrap(), frozen);
        assert_eq!(
            meta::read_at_ref(&repo, &frozen).unwrap().layout,
            meta::LayoutVersion::V0
        );
        landing.rollback();
        assert!(!repo.has_ref("refs/heads/replay"));
        assert_eq!(repo.git(&["rev-parse", "main"]).unwrap(), main);
    }

    /// Explicit placement of an unclaimed link creates the shared file line before its session branch.
    #[test]
    fn link_only_followup_births_main_before_the_session_branch() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::at(d.path().join("store"));
        let repo_dir = d.path().join("agents/alice/photo");
        let mut lk = Link::new("codex", "AB", None);
        link::write(&store, &lk).unwrap();

        let placed = place_legacy_commit_branch(
            &mut lk,
            &store,
            "photo",
            "alice",
            "alice",
            &repo_dir,
            "fix-auth".into(),
        )
        .unwrap();
        assert!(matches!(placed, Placed::Ready(_)));

        let repo = Repo::open(&repo_dir).unwrap();
        assert!(meta::is_file_line_at(&repo, "refs/heads/main"));
        assert!(
            meta::read_at_ref(&repo, "refs/heads/fix-auth")
                .is_some_and(|snapshot| snapshot.is_session_line())
        );
        repo.git(&["merge-base", "--is-ancestor", "main", "fix-auth"])
            .unwrap();
        assert!(repo.show("refs/heads/fix-auth", "AGENTS.md").is_some());

        let saved = link::get(&store, "codex", "AB").unwrap();
        assert_eq!(saved.owner.as_deref(), Some("alice"));
        assert_eq!(saved.agent.as_deref(), Some("photo"));
        assert_eq!(saved.branch.as_deref(), Some("fix-auth"));
    }

    #[test]
    fn at_selects_the_current_runtime_session() {
        assert_eq!(W::parse_from(["x", "@"]).a.session.as_deref(), Some("@"));
    }

    /// The suggested name only reaches a hint, so it must always be something typeable as is.
    #[test]
    fn the_suggested_name_is_always_pasteable() {
        use super::suggested_name;
        assert_eq!(
            suggested_name(Some("/Users/nana/Projects/OpenPad")),
            "OpenPad"
        );
        // Illegal characters become hyphens.
        assert_eq!(suggested_name(Some("/tmp/my project!")), "my-project-");
        // An `agit-` prefix is unambiguous in a repo name, so the directory name is used as is.
        assert_eq!(suggested_name(Some("/tmp/agit-photo")), "agit-photo");
        // Unavailable, or still invalid after cleaning: fall back to the placeholder.
        assert_eq!(suggested_name(None), "<agent-name>");
        assert_eq!(suggested_name(Some("/")), "<agent-name>");
    }
}
