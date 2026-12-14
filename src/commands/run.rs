//! `agit run` — start from a saved source.
//!
//! One command covers the whole path: fetch (the owner-qualified form = explicitly networked) →
//! locate → branch arbitration → materialize → launch. Arbitration has a single rule (the PRD's
//! `agit run` section):
//!
//! * the ref is a **branch head** of a session line you can **write**, with no live instance →
//!   equivalent to resume (continue). "Writable" is answered by the hub's write-permission gate:
//!   your own namespace, or an org repo you are granted;
//! * everything else — a tag, a historic commit, someone else's branch, the file line — **forks
//!   by necessity**; `-b` gives the new branch name, and on a tty it suggests one to confirm.
//!
//! Running someone else's ref leaves the work local by default and does not touch your hub
//! namespace; `--mine` moves "publish under your own name" up front (equivalent to `clone --mine`
//! first).

use super::CmdResult;
use crate::domain::meta;
use crate::domain::refs::{self};
use crate::domain::repo::Repo;
use crate::hub::reuse::{self, ReuseMode, SessionReuse};
use crate::infra::config;
use crate::{ExitCode, ui};
use clap::Args as ClapArgs;
use std::path::{Path, PathBuf};

#[derive(ClapArgs)]
pub struct Args {
    /// Any ref: `owner/repo@ref` (explicitly networked) or a local `<ref>`.
    pub source: String,
    /// Copy their repo into your namespace first, then fork (requires sign-in).
    #[arg(long)]
    pub mine: bool,
    /// Launch under another runtime.
    #[arg(long = "as", value_name = "runtime")]
    pub as_runtime: Option<String>,
    /// Launch in this directory.
    #[arg(long, value_name = "dir")]
    pub cwd: Option<PathBuf>,
    /// Name for the forked branch (required when forking; on a TTY you confirm the suggestion).
    #[arg(short = 'b', long, value_name = "branch")]
    pub branch: Option<String>,
    /// Prepare only (fork included) and print the command — don’t launch.
    #[arg(long)]
    pub no_launch: bool,
}

pub fn run(args: Args) -> CmdResult {
    let cwd = std::env::current_dir()?;
    let spec = match refs::parse(&args.source) {
        Ok(s) => s,
        Err(e) => {
            ui::error(&format!("{e:#}"));
            return Ok(ExitCode::Usage);
        }
    };
    let source = super::echo::Source::for_spec(&spec);
    let legacy_output = super::echo::legacy_output("run");
    let mut startup_notes = RunNotes {
        defer: !legacy_output,
        notes: Vec::new(),
    };

    // The repository `--mine` copied from, when it belongs to someone else: its sessions are
    // the ones this run takes up, though the run works in the copy.
    let mut copied_from: Option<(String, String)> = None;

    // ── 1. Fetch. owner-qualified = explicitly networked ──
    let (slug, networked) = match &spec.repo {
        refs::RepoSel::Slug(o, n) => {
            let n = &super::checkout_spelling(o, n).unwrap_or_else(|| n.clone());
            let slug = format!("{o}/{n}");
            if args.mine {
                // Ensure it is under your own name first (equivalent to `clone --mine`;
                // `clone` is idempotent: an existing read-only checkout is promoted in place;
                // one already under your name is only updated).
                if let Err(e) = ensure_mine(&slug) {
                    super::fix::register_terminal_api_error(&e);
                    ui::error(&format!("promotion into your namespace failed: {e:#}"));
                    return Ok(super::terminal_error_code(&e, ExitCode::Network));
                }
                let me = crate::infra::credentials::current_user().unwrap_or_default();
                if *o != me {
                    copied_from = Some((o.clone(), n.clone()));
                }
                // The copy goes by the spelling the Hub gave it, which its checkout has.
                let mine = super::checkout_spelling(&me, n).unwrap_or_else(|| n.clone());
                (format!("{me}/{mine}"), true)
            } else if let Some(local) = Repo::open(config::repo_dir(o, n).unwrap_or_default()) {
                if !fetch_quiet(o, n) {
                    // Damaged objects fail the fetch too, and local history then fails every
                    // later step with Git's own words; the repair is named instead.
                    if let Ok(Some(damage)) = crate::domain::repo::integrity::assess(&local)
                        && !damage.branches.is_empty()
                    {
                        ui::error(&crate::domain::repo::integrity::damaged_store_message(
                            &local,
                        ));
                        return Ok(ExitCode::Precondition);
                    }
                    ui::warning(
                        "fetch failed — continuing with local history (a network path was asked for but unavailable)",
                    );
                }
                (slug, true)
            } else {
                // Automatic read-only clone: **does not bind the current directory**.
                match super::clone::readonly_clone(o, n) {
                    Ok((_, stored)) => (format!("{o}/{stored}"), true),
                    Err(e) => {
                        super::fix::register_terminal_api_error(&e);
                        ui::error(&format!("fetch failed: {e:#}"));
                        return Ok(super::clone::readonly_clone_error_code(&e));
                    }
                }
            }
        }
        refs::RepoSel::Local(name) => match super::clone::unique_checkout(name)? {
            Some(checkout) => (checkout.slug(), false),
            None => {
                ui::error(&format!("no local repo named `{name}` — write owner/repo."));
                return Ok(ExitCode::Ref);
            }
        },
        refs::RepoSel::Context => match super::context::resolve(&cwd) {
            Ok(c) => (c.repo, false),
            Err(e) => {
                ui::error(&format!("{e:#}"));
                ui::hint("or fetch explicitly: agit run <owner/repo>@<ref>");
                return Ok(ExitCode::Ref);
            }
        },
    };
    let (owner, name) = match super::parse_slug(&slug) {
        Ok(v) => v,
        Err(e) => {
            ui::error(&format!("{e:#}"));
            return Ok(ExitCode::Usage);
        }
    };
    let repo = match Repo::open(config::repo_dir(&owner, &name).unwrap_or_default()) {
        Some(r) => r,
        None => {
            ui::error(&format!("{slug} does not exist locally."));
            return Ok(ExitCode::Precondition);
        }
    };
    if networked && !ui::quiet() {
        startup_notes.push(format!("  fetched the latest history of {slug}"));
    }

    // ── 2. Locate ──
    let base_name = match &spec.base {
        refs::Base::Name(b) | refs::Base::SessionBranch(b) => b.clone(),
        refs::Base::Default => {
            ui::error("run needs a ref to aim at (branch / tag / commit / #n).");
            ui::hint(&format!(
                "e.g. `agit run {slug}@main` or `agit run {slug}@v2`"
            ));
            return Ok(ExitCode::Usage);
        }
        refs::Base::At => {
            ui::error("run doesn’t take `@` (your own line belongs to `agit resume`).");
            return Ok(ExitCode::Usage);
        }
    };

    // An ordinary name must select one identity before branch continuation can take priority.
    // Tailed selectors already pass through fork resolution and cannot continue a branch head.
    // Web ids retain their declaration/version alias contract instead of resolving its branch
    // spelling again, which could introduce unrelated tag or object-prefix candidates.
    if matches!(spec.tail, refs::Tail::None)
        && !crate::domain::meta::is_bare_id(&base_name)
        && let Err(error) = refs::resolve(&repo, &spec)
    {
        ui::error(&format!(
            "failed to resolve `{slug}@{base_name}`: {error:#}"
        ));
        return Ok(super::terminal_error_code(&error, ExitCode::Ref));
    }

    // The `agit-...` id the web interface shows (session declaration / version) folds back to
    // a branch name first: both id forms and the branch-name entry point land in one arbitration,
    // instead of forking a live line as if it were a historic point.
    let web_id = base_name.clone();
    let mut folded_oid: Option<String> = None;
    let base_name = match refs::version_alias(&repo, &base_name) {
        Some(b) => {
            folded_oid = crate::domain::meta::sha_from_id(&base_name).map(str::to_string);
            startup_notes.push(format!("  {base_name} → branch `{b}`"));
            b
        }
        None => base_name,
    };
    let aligns_published_history = folded_oid.as_ref().is_some_and(|oid| {
        repo.git_opt(&["cat-file", "-e", &format!("{oid}^{{commit}}")])
            .is_some()
    });
    let history_update = aligns_published_history
        .then(|| super::migration::begin_startup_recovery(&repo, "run-history"))
        .transpose()?
        .flatten();
    // After the fold, the local branch is aligned to the OID the id names: the web interface's
    // "continue" means **the head of this line right now** — absent locally it is created there,
    // behind and fast-forwardable it is fast-forwarded. A session-declaration id carries no OID
    // (there is nothing to align to, and the `cat-file` guard blocks it), and local work that has
    // forked away is never overwritten — two lines that have each settled have no lossless
    // answer, and saying so beats picking a side for the user.
    if let Some(oid) = &folded_oid
        && aligns_published_history
    {
        let head_ref = format!("refs/heads/{base_name}");
        let cur = repo
            .git_opt(&["rev-parse", &head_ref])
            .map(|s| s.trim().to_string());
        match cur {
            None => {
                repo.git(&["branch", &base_name, oid])?;
                startup_notes.push(format!(
                    "  created local `{base_name}` at {}",
                    &oid[..9.min(oid.len())]
                ));
            }
            Some(cur) if cur != *oid => {
                if repo
                    .git_opt(&["merge-base", "--is-ancestor", &cur, oid])
                    .is_some()
                {
                    super::plumbing::update_branch_cas_and_refresh(
                        &repo, &base_name, oid, &cur, false,
                    )?;
                    startup_notes.push(format!(
                        "  fast-forwarded `{base_name}` to {}",
                        &oid[..9.min(oid.len())]
                    ));
                } else if repo
                    .git_opt(&["merge-base", "--is-ancestor", oid, &cur])
                    .is_some()
                {
                    // The local side is already ahead: the history the id names is contained in
                    // the local line, so it continues on the local head.
                    startup_notes.push(format!(
                        "  local `{base_name}` is ahead of the published tip — continuing on the local head"
                    ));
                } else {
                    ui::error(&format!(
                        "local `{base_name}` and the published tip have diverged — neither side can absorb the other"
                    ));
                    ui::hint(&format!(
                        "fork the exact published version instead: agit fork {slug}@{web_id} -b <new>"
                    ));
                    return Ok(ExitCode::Policy);
                }
            }
            _ => {}
        }
    }

    super::migration::finish_external_history_update(&repo, history_update)?;

    // A branch head is judged at the published tip when that tip is strictly ahead: arbitration
    // on the older local head continues, or forks from, a line without the turns a collaborator
    // pushed.
    if matches!(spec.tail, refs::Tail::None) {
        let store = crate::domain::store::Store::open_or_init()?;
        match super::pull::align_to_published(&repo, &store, &slug, &base_name)? {
            super::pull::Alignment::Current => {}
            super::pull::Alignment::FastForwarded { to, commits } => startup_notes.push(format!(
                "  fast-forwarded `{base_name}` +{commits} to the published tip {}",
                &to[..9.min(to.len())]
            )),
            super::pull::Alignment::BroughtOver { turns } => {
                startup_notes.push(format!("  {}", super::pull::brought_over(turns)))
            }
            super::pull::Alignment::Diverged => return Ok(ExitCode::Precondition),
        }
    }

    // ── 3. Arbitration: continue or fork ──
    // A branch head is the local branch, or else the hub's branch as `origin` mirrors it: a
    // collaborator's first checkout of someone else's repo has only the remote-tracking form,
    // and judging that as a historic commit forks every hand-off to a new person.
    let local_head = format!("refs/heads/{base_name}");
    let remote_head = format!("refs/remotes/origin/{base_name}");
    let head_ref = if repo.has_ref(&local_head) {
        Some(local_head)
    } else if repo.has_ref(&remote_head) {
        Some(remote_head)
    } else {
        None
    };
    // The shape comes from `meta.line`: the file line cannot be continued, and neither can a
    // point with no meta — that is not "the file line", it is "no declaration", and both can only
    // fork.
    let is_session_line = head_ref.as_ref().is_some_and(|head| {
        crate::domain::meta::line_at_ref(&repo, head) == Some(crate::domain::meta::Line::Session)
    });
    let is_branch_head = matches!(spec.tail, refs::Tail::None)
        && is_session_line
        && head_ref
            .as_ref()
            .is_some_and(|head| !super::branch::is_sealed_at(&repo, head));

    // Write access decides where to go only on the branch-head path: every other shape forks
    // without asking, and asking would only add a network round trip to a `run <tag>` that could
    // have stayed offline.
    //
    // Your own namespace needs no network; someone else's namespace asks the hub's
    // write-permission gate — an org owner and a member granted this repo are both inside that
    // decision. Comparing only whether the owner is you forks an org branch you may write as if
    // it were someone else's read-only line. Network / auth errors propagate unchanged (as in
    // push / import): conflating a timeout with "read-only" opens an extra branch beside the
    // original line on the user's behalf.
    let access = if is_branch_head && !args.mine {
        Some(write_access(
            &crate::hub::Client::from_env(),
            &owner,
            &name,
        )?)
    } else {
        None
    };
    let can_continue = access.as_ref().is_some_and(continuable);

    if can_continue {
        // Resume continues a local branch: a head known only from `origin` becomes the local
        // branch tracking it, at exactly the published tip arbitration judged.
        if let Some(remote) = head_ref
            .as_ref()
            .filter(|head| head.starts_with("refs/remotes/"))
        {
            repo.git(&["branch", &base_name, remote])?;
            startup_notes.push(format!("  created local `{base_name}` tracking origin"));
        }
        super::echo::emit(
            "run",
            &[super::echo::Selection::new(
                format!("{slug}@{base_name}"),
                source,
            )],
        );
        startup_notes.flush();
        let head = match access {
            Some(super::Writability::Granted) => "a session branch head the hub lets you write",
            Some(super::Writability::Creatable) => {
                "a session branch head of a repo your org will create on first push"
            }
            _ => "a session branch head you can write",
        };
        println!(
            "{}",
            ui::dim(&format!("  arbitration: {head} → continue (resume)"))
        );
        // The receipt names the head arbitration chose, and goes out only once resume has
        // passed its own checks: a refused or cancelled continue has reused nothing.
        let receipt = prepare_reuse(
            &repo,
            (&owner, &name),
            None,
            &format!("refs/heads/{base_name}"),
            ReuseMode::Continue,
        );
        return super::resume::run_when_ready(
            super::resume::Args {
                target: Some(format!("{slug}@{base_name}")),
                as_runtime: args.as_runtime,
                cwd: args.cwd,
                no_launch: args.no_launch,
                force: false,
                register_images: false,
            },
            super::resume::HubCheck::Done,
            move || receipt.map(|(client, receipt)| reuse::send(client, receipt)),
        );
    }

    let (full_ref, fork_base) = match resolve_fork(&spec, &slug, &base_name, &cwd)? {
        ForkResolution::Selected(full_ref, fork_base) => (full_ref, fork_base),
        ForkResolution::Refused(code) => return Ok(code),
    };
    if !legacy_output {
        let target = if matches!(spec.tail, refs::Tail::None) {
            fork_base
                .resolved
                .branch
                .as_ref()
                .unwrap_or(&fork_base.resolved.sha)
        } else {
            &fork_base.resolved.sha
        };
        super::echo::emit(
            "run",
            &[super::echo::Selection::new(
                format!("{slug}@{target}"),
                source,
            )],
        );
        startup_notes.flush();
    }

    // Everything else: it forks by necessity.
    let why = if !matches!(spec.tail, refs::Tail::None) {
        "a historic point (not a branch head)"
    } else if head_ref.is_none() {
        // May be a tag or a sha
        "tag or historic commit"
    } else if head_ref
        .as_ref()
        .is_some_and(|head| crate::domain::meta::is_file_line_at(&repo, head))
    {
        "the file line (no session)"
    } else if !is_session_line {
        "a point with no declared line (incomplete checkout?)"
    } else if head_ref
        .as_ref()
        .is_some_and(|head| super::branch::is_sealed_at(&repo, head))
    {
        "a sealed branch"
    } else if args.mine {
        "your own copy (--mine)"
    } else if access == Some(super::Writability::ReadOnly) {
        "someone else’s branch (the hub grants you no write access)"
    } else {
        "someone else’s branch (the hub doesn’t list this repo for you)"
    };
    println!(
        "{}",
        ui::dim(&format!(
            "  arbitration: {why} → forking is mandatory (won’t continue on the original line)"
        ))
    );

    let new_name = match &args.branch {
        Some(b) => b.clone(),
        None => {
            // A `-run-1` left behind by an earlier run must not stop this one on a name
            // collision: take the first free ordinal.
            let suggestion = (1..)
                .map(|n| format!("{base_name}-run-{n}"))
                .find(|b| !repo.has_ref(&format!("refs/heads/{b}")))
                .expect("the sequence is unbounded");
            match ui::prompt::confirm(&format!("fork a new branch `{suggestion}`?"), true) {
                Ok(Some(true)) => suggestion,
                Ok(Some(false)) => {
                    println!(
                        "cancelled. to name it yourself: `agit run {} -b <name>`",
                        args.source
                    );
                    return Ok(ExitCode::Ok);
                }
                _ => {
                    ui::error("non-interactive runs must pass -b <new-branch>.");
                    ui::hint(&format!("e.g. `agit run {} -b {suggestion}`", args.source));
                    return Ok(ExitCode::Interactive);
                }
            }
        }
    };

    let Some(fork_commit) = super::fork::fork_branch(&fork_base, &full_ref, &new_name)? else {
        return Ok(ExitCode::Policy);
    };
    let receipt = prepare_reuse(
        &fork_base.repo,
        (&owner, &name),
        copied_from.as_ref().map(|(o, n)| (o.as_str(), n.as_str())),
        &fork_base.resolved.sha,
        ReuseMode::Fork,
    );
    ui::success(&format!("forked out {slug} @ {new_name}"));

    // ── 4. Materialize + launch (= resume's loading) ──
    let rargs = super::resume::Args {
        target: Some(new_name.clone()),
        as_runtime: args.as_runtime,
        cwd: args.cwd,
        no_launch: args.no_launch,
        force: false,
        register_images: false,
    };
    // The fork exists only to carry this run: a run that is cancelled or refused before the
    // runtime comes up leaves neither the branch nor a reuse receipt behind.
    let resumed = super::resume::resume_branch(&fork_base.repo, &slug, &new_name, &rargs);
    let Ok(Some(res)) = resumed else {
        discard_fork(&fork_base.repo, &slug, &new_name, &fork_commit);
        return resumed.map(|_| ExitCode::Precondition);
    };
    let _receipt = receipt.map(|(client, receipt)| reuse::send(client, receipt));
    super::resume::finish_pub(res, args.no_launch)
}

/// Removes a fork branch that no run took up.
///
/// The branch goes only while it still points at the fork commit and no runtime claims it: a
/// resume that failed after installing a runtime session, another process that took the fork
/// up, or anything that moved the branch leaves it in place, since deleting it would orphan
/// that work.
fn discard_fork(repo: &Repo, slug: &str, branch: &str, fork_commit: &str) {
    let (owner, agent) = slug.split_once('/').unwrap_or(("", slug));
    let Ok(root) = config::store_root() else {
        return;
    };
    let store = crate::domain::store::Store::at(root);
    // Resume registers its claim under this lock, so holding it from the check to the delete
    // keeps a concurrent resume of the fork from losing its branch.
    let Ok(_branch_guard) = crate::domain::link::lock_branch(&store, slug, branch) else {
        return;
    };
    if !crate::domain::link::active_for_branch(&store, owner, agent, branch).is_empty() {
        return;
    }
    match repo.git(&[
        "update-ref",
        "-d",
        &format!("refs/heads/{branch}"),
        fork_commit,
    ]) {
        Ok(_) => println!(
            "{}",
            ui::dim(&format!("  removed the unused fork branch `{branch}`"))
        ),
        Err(error) => ui::warning(&format!(
            "the unused fork branch `{branch}` was not removed: {error:#}"
        )),
    }
}

struct RunNotes {
    defer: bool,
    notes: Vec<String>,
}

impl RunNotes {
    fn push(&mut self, note: String) {
        if self.defer {
            self.notes.push(note);
        } else {
            println!("{}", ui::dim(&note));
        }
    }

    fn flush(&mut self) {
        for note in self.notes.drain(..) {
            println!("{}", ui::dim(&note));
        }
    }
}

enum ForkResolution {
    Selected(String, Box<super::fork::ForkBase>),
    Refused(ExitCode),
}

/// Fork selection uses the actual checkout and folded branch with the requested selector.
fn resolve_fork(
    spec: &refs::RefSpec,
    slug: &str,
    base_name: &str,
    cwd: &Path,
) -> crate::Result<ForkResolution> {
    let tail = match &spec.tail {
        refs::Tail::None => String::new(),
        refs::Tail::Tilde(n) => format!("~{n}"),
        refs::Tail::Turn(n) => format!("#{}", turn_display(*n)),
        refs::Tail::Event { turn, index } => format!("#{}.{}", turn_display(*turn), index),
        refs::Tail::Range { .. } => {
            ui::error("run can’t start from a range.");
            return Ok(ForkResolution::Refused(ExitCode::Usage));
        }
        refs::Tail::Path(_) => {
            ui::error("run can’t start from an in-tree file.");
            return Ok(ForkResolution::Refused(ExitCode::Usage));
        }
    };
    let full_ref = format!("{slug}@{base_name}{tail}");
    let Some(fork_base) = super::fork::resolve_base(&full_ref, cwd)? else {
        return Ok(ForkResolution::Refused(ExitCode::Ref));
    };
    Ok(ForkResolution::Selected(full_ref, Box::new(fork_base)))
}

fn turn_display(n: u32) -> String {
    if n == refs::LAST_TURN {
        "-1".to_string()
    } else {
        n.to_string()
    }
}

/// Promote into your own namespace (idempotent). Reuses the `clone --mine` path.
fn ensure_mine(slug: &str) -> crate::Result<()> {
    let (o, n) = super::parse_slug(slug)?;
    let me = crate::infra::credentials::current_user()
        .ok_or_else(|| anyhow::anyhow!("--mine needs `agit login` first"))?;
    if o == me {
        return Ok(());
    }
    // Already a local checkout under your own name?
    let n = super::checkout_spelling(&me, &n).unwrap_or(n);
    if Repo::open(config::repo_dir(&me, &n)?).is_some() {
        return Ok(());
    }
    // Take the route: reuse the `clone` command (`--mine`). clone only fetches and does not
    // launch; run materializes the target branch itself afterwards. No directory binding: this is
    // a promotion internal to run, and binding is a declaration the user makes only by typing
    // `clone` directly.
    let code = super::clone::acquire_mine(slug)?;
    if code != ExitCode::Ok {
        anyhow::bail!("clone --mine didn’t succeed (exit {})", code.as_i32());
    }
    Ok(())
}

/// The receipt for starting from the session at `point` of the checkout `checkout`, with the
/// client that will carry it. `None` when there is nothing to send, or no live access to send
/// it with (see [`reuse::client`]).
fn prepare_reuse(
    repo: &Repo,
    checkout: (&str, &str),
    copied_from: Option<(&str, &str)>,
    point: &str,
    mode: ReuseMode,
) -> Option<(crate::hub::Client, SessionReuse)> {
    let client = reuse::client()?;
    let receipt = reuse_receipt(repo, client.base(), checkout, copied_from, point, mode)?;
    Some((client, receipt))
}

/// The receipt for starting from `point`, when there is one to send to `hub`.
///
/// Only a checkout whose pinned origin is `checkout` on `hub` has one: a `local/` repository
/// has no origin, and naming a session of another Hub's checkout to this one would disclose it
/// to a server that does not hold it. A point without a settled session (the file line, a point
/// with no meta, a line whose first turn has not settled) names nothing the Hub could count.
///
/// Encrypted source points use authenticated accepted mappings. Other points require evidence
/// in the selected remote's history; a pin alone does not make local history public. Copies
/// report to `copied_from` only through its matching upstream and exchanged history.
pub(crate) fn reuse_receipt(
    repo: &Repo,
    hub: &str,
    checkout: (&str, &str),
    copied_from: Option<(&str, &str)>,
    point: &str,
    mode: ReuseMode,
) -> Option<SessionReuse> {
    let hub = crate::hub::identity::normalize_hub(hub).ok()?;
    let (owner, name) = checkout;
    if super::show::pinned_origin(repo)? != (hub.clone(), owner.to_owned(), name.to_owned()) {
        return None;
    }
    let (owner, name) = match copied_from {
        Some((source_owner, source_name))
            if upstream_on(repo, &hub)
                == Some((source_owner.to_owned(), source_name.to_owned())) =>
        {
            (source_owner, source_name)
        }
        _ => (owner, name),
    };
    let commit = repo.git_opt(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("{point}^{{commit}}"),
    ])?;
    let commit = commit.trim();
    let remote = if (owner, name) == checkout {
        let identity = crate::hub::identity::read(repo).ok()??;
        if let Some((session, public)) = crate::domain::privacy_git::accepted_session_identity(
            repo,
            point.strip_prefix("refs/heads/"),
            commit,
            &identity,
        )
        .ok()?
        {
            return SessionReuse::new(owner, name, &session, &public, mode);
        }
        "refs/remotes/origin/"
    } else {
        "refs/remotes/upstream/"
    };
    // Without an accepted projection, only history already exchanged with the selected
    // remote can name a public session. Local-only points must never leave through telemetry.
    let (status, published, _) = repo
        .git_status_local(&[
            "for-each-ref",
            "--format=%(refname)",
            "--contains",
            commit,
            remote,
        ])
        .ok()?;
    if status != Some(0) || published.is_empty() {
        return None;
    }
    let snapshot = meta::read_at_ref(repo, commit)?;
    if snapshot.is_file_line() {
        return None;
    }
    SessionReuse::new(owner, name, &snapshot.session, commit, mode)
}

/// The `(owner, name)` the checkout's `upstream` remote names on `hub`, which a copy made with
/// `--mine` records as its source.
fn upstream_on(repo: &Repo, hub: &str) -> Option<(String, String)> {
    let remote = repo.upstream_url()?;
    crate::infra::hub_authority::HubAuthority::parse(&remote).ok()?;
    let remote = crate::hub::identity::normalize_hub(&remote).ok()?;
    let (owner, name) = super::remote_slug(&remote)?;
    crate::domain::repo::valid_name(&owner).ok()?;
    crate::domain::repo::valid_name(&name).ok()?;
    let expected = format!("{hub}/{owner}/{name}");
    (remote == expected || remote == format!("{expected}.git")).then_some((owner, name))
}

/// What the Hub lets this sign-in do with a session branch of `owner/name`. With no sign-in there
/// is no identity a grant could name: only this machine's `local/` namespace counts as your own.
pub(super) fn write_access(
    client: &crate::hub::Client,
    owner: &str,
    name: &str,
) -> crate::Result<super::Writability> {
    Ok(match crate::infra::credentials::current_user() {
        Some(me) => super::writability_with(client, &me, owner, name)?,
        None if owner == "local" => super::Writability::Mine,
        None => super::Writability::ReadOnly,
    })
}

/// Whether a branch may be continued in place: the shapes whose first push can land on the
/// original line are your own, the ones the Hub allows, and the ones the Hub does not have yet in
/// an org that lets you create them (push creates it under the org) — the same set of answers
/// push and import accept.
pub(super) fn continuable(access: &super::Writability) -> bool {
    matches!(
        access,
        super::Writability::Mine | super::Writability::Granted | super::Writability::Creatable
    )
}

fn fetch_quiet(owner: &str, name: &str) -> bool {
    let Ok(dir) = config::repo_dir(owner, name) else {
        return false;
    };
    let Some(repo) = Repo::open(&dir) else {
        return false;
    };
    let client = crate::hub::Client::from_env();
    if crate::hub::identity::verify_slug(&repo, &client, owner, name).is_err() {
        return false;
    }
    let fetch =
        crate::hub::git::TagFetch::prepare(&repo, &["fetch", "origin", "--tags", "--prune"]);
    let fetched = match crate::hub::git::run(&repo, &fetch.args()) {
        Ok(o) => o.ok(),
        Err(_) => false,
    };
    fetch.report();
    fetched
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::identity::{self, RemoteIdentity};

    fn commit_meta(repo: &Repo, snapshot: &meta::Meta, message: &str) -> String {
        meta::write(repo.root(), snapshot).unwrap();
        repo.add_all().unwrap();
        repo.commit(message).unwrap();
        repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned()
    }

    /// A receipt names the settled session recorded at the point itself and that point's full
    /// commit, and exists only for a checkout whose pinned origin is the named repository on the
    /// current Hub. Reading the session at the branch head or HEAD instead names the wrong
    /// session for a historic point; skipping the origin check names a `local/` repository's or
    /// another Hub's sessions to this Hub.
    #[test]
    fn a_receipt_names_the_settled_session_at_its_point_on_the_pinned_hub() {
        let hub = "https://hub.example.test";
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(&dir.path().join("notes")).unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        commit_meta(&repo, &meta::Meta::new_file_line(), "file line");
        repo.git(&["checkout", "-b", "born"]).unwrap();
        commit_meta(
            &repo,
            &meta::Meta::new_session_line("claude-code".into(), "/work".into()),
            "birth",
        );
        let earlier = format!("{}{}", meta::ID_PREFIX, "a".repeat(meta::ID_HEX_LEN));
        let later = format!("{}{}", meta::ID_PREFIX, "b".repeat(meta::ID_HEX_LEN));
        repo.git(&["checkout", "-b", "work"]).unwrap();
        let historic = commit_meta(
            &repo,
            &meta::Meta::new(earlier.clone(), "claude-code".into(), "/work".into()),
            "earlier turn",
        );
        let head = commit_meta(
            &repo,
            &meta::Meta::new(later.clone(), "claude-code".into(), "/work".into()),
            "later turn",
        );
        repo.git(&["checkout", "--detach", "main"]).unwrap();

        let receipt = |hub: &str, owner: &str, point: &str, mode| {
            reuse_receipt(&repo, hub, (owner, "notes"), None, point, mode)
        };
        assert_eq!(
            receipt(hub, "alice", "refs/heads/work", ReuseMode::Continue),
            None,
            "a checkout with no pinned origin has no Hub to tell"
        );

        let agent_id = "01a05c78-4273-7110-9d90-6cc202250000";
        identity::pin(&repo, &RemoteIdentity::new(hub, agent_id).unwrap()).unwrap();
        repo.git(&["remote", "add", "origin", &format!("{hub}/alice/notes.git")])
            .unwrap();
        assert_eq!(
            receipt(hub, "alice", &head, ReuseMode::Continue),
            None,
            "a pinned origin does not authorize disclosing an unpublished point"
        );
        repo.git(&["update-ref", "refs/remotes/origin/work", &head])
            .unwrap();

        assert_eq!(
            receipt(
                &format!("{hub}/"),
                "alice",
                "refs/heads/work",
                ReuseMode::Continue
            ),
            SessionReuse::new("alice", "notes", &later, &head, ReuseMode::Continue)
        );
        assert_eq!(
            receipt(hub, "alice", &historic, ReuseMode::Fork),
            SessionReuse::new("alice", "notes", &earlier, &historic, ReuseMode::Fork)
        );
        for (hub, owner, point) in [
            ("https://other.example.test", "alice", "refs/heads/work"),
            (hub, "bob", "refs/heads/work"),
            (hub, "alice", "refs/heads/main"),
            (hub, "alice", "refs/heads/born"),
            (hub, "alice", "refs/heads/absent"),
        ] {
            assert_eq!(
                receipt(hub, owner, point, ReuseMode::Fork),
                None,
                "{hub} {owner} {point}"
            );
        }
    }

    /// A copy made with `--mine` reports to the repository it was copied from, which holds the
    /// same session and commit; addressed to the copy, the Hub sees the caller reusing their own
    /// work. The source is trusted only as far as the copy's `upstream` names it on this Hub, so
    /// an unrelated repository that merely shares the name is never credited.
    #[test]
    fn a_copy_reports_the_session_to_the_repository_it_was_copied_from() {
        let hub = "https://hub.example.test";
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(&dir.path().join("notes")).unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        let session = format!("{}{}", meta::ID_PREFIX, "a".repeat(meta::ID_HEX_LEN));
        let point = commit_meta(
            &repo,
            &meta::Meta::new(session.clone(), "claude-code".into(), "/work".into()),
            "turn",
        );
        let agent_id = "01a05c78-4273-7110-9d90-6cc202250000";
        identity::pin(&repo, &RemoteIdentity::new(hub, agent_id).unwrap()).unwrap();
        repo.git(&["remote", "add", "origin", &format!("{hub}/bob/notes.git")])
            .unwrap();
        repo.git(&["update-ref", "refs/remotes/origin/work", &point])
            .unwrap();
        let receipt = || {
            reuse_receipt(
                &repo,
                hub,
                ("bob", "notes"),
                Some(("alice", "notes")),
                &point,
                ReuseMode::Fork,
            )
        };

        let to = |owner: &str| SessionReuse::new(owner, "notes", &session, &point, ReuseMode::Fork);
        assert_eq!(receipt(), to("bob"), "no upstream: not known to be a copy");
        for (upstream, expected) in [
            (
                "https://other.example.test/alice/notes.git".to_string(),
                "bob",
            ),
            (format!("{hub}/carol/notes.git"), "bob"),
            (format!("{hub}/alice/notes.git"), "alice"),
        ] {
            repo.set_upstream(&upstream).unwrap();
            if expected == "alice" {
                assert_eq!(receipt(), None, "a copy needs source publication evidence");
                repo.git(&["update-ref", "refs/remotes/upstream/work", &point])
                    .unwrap();
            }
            assert_eq!(receipt(), to(expected), "{upstream}");
        }
    }
}
