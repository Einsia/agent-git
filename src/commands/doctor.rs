//! `agit doctor` — diagnostics.
//!
//! # It must answer one concrete question
//!
//! **"Is the version I wrote down still the one I wrote down?"**
//!
//! Version = commit SHA gives that question a far stronger answer than a per-turn hash can:
//! comparing a "recorded per-turn hash" against a "recomputed per-turn hash" leaves out thinking
//! blocks and encrypted reasoning, so an edit to those bytes is undetectable. A version ID is a
//! git commit SHA (a content address covering the whole parent → tree → blobs tree):
//!
//! 1. **The metadata is readable**: every commit carries `session/meta.json`; failing to read it
//!    is a partial checkout.
//! 2. **The VIEW is self-consistent**: every event the VIEW references is reachable in the log,
//!    and merge markers pair up and close.
//! 3. **The transcript is still append-only**: the live transcript in the runtime directory must
//!    have the committed bytes as its prefix. This one needs a local copy of what was committed:
//!    a staging area deleted once push succeeds leaves nothing to compare against.
//!
//! Every conclusion points straight at the next action.

mod history;
mod objects;
#[cfg(unix)]
mod permissions;
mod storage;
mod transaction;
mod worktrees;

use super::CmdResult;
use super::skill_bundle;
use crate::domain::link;
use crate::domain::meta;
use crate::domain::repo::{self, Repo};
use crate::domain::store::Store;
use crate::domain::transcript;
use crate::infra::config;
use crate::infra::credentials;
use crate::{ExitCode, adapter, ui};
use anyhow::Context as _;
use clap::Args as ClapArgs;
use std::path::{Path, PathBuf};

#[derive(ClapArgs)]
pub struct Args {
    /// Report storage under this explicit Agit home using filesystem metadata only
    #[arg(
        long,
        value_name = "AGIT_HOME",
        conflicts_with_all = ["repo", "deep", "check_backend", "repair_permissions", "repair_objects", "repair_worktrees"]
    )]
    pub storage: Option<PathBuf>,

    /// Repair permissions of one named Agit state carrier and its managed ancestors (Unix only)
    #[arg(long, value_name = "PATH", conflicts_with_all = ["repo", "check_backend", "deep"])]
    pub repair_permissions: Option<PathBuf>,

    /// Restore a local repository whose Git objects a hard stop left empty: refetch what the Hub
    /// has, and name what only this machine had
    #[arg(
        long,
        value_name = "OWNER/REPO",
        value_parser = parse_repo,
        conflicts_with_all = ["repair_permissions", "repo", "check_backend", "deep"]
    )]
    pub repair_objects: Option<String>,

    /// Move a local repository's worktrees that sit in another repository's place into its own,
    /// relinking each to it
    #[arg(
        long,
        value_name = "OWNER/REPO",
        value_parser = parse_repo,
        conflicts_with_all = ["repair_permissions", "repair_objects", "repo", "check_backend", "deep"]
    )]
    pub repair_worktrees: Option<String>,

    /// Restrict repository and adopted-session checks to this local owner/repo
    #[arg(long, value_name = "OWNER/REPO", value_parser = parse_repo)]
    pub repo: Option<String>,

    /// Also check backend connectivity
    #[arg(long)]
    pub check_backend: bool,

    /// Also check every session branch's VIEW against its saved LOG, and inspect the committed
    /// history reachable from local branches, tracking refs, tags, and HEAD. Without it doctor
    /// reads each branch's metadata and the live transcripts on this computer, and does neither
    #[arg(long)]
    pub deep: bool,
}

fn parse_repo(value: &str) -> Result<String, String> {
    let Some((owner, name)) = value.split_once('/') else {
        return Err("expected a complete owner/repo, without a branch or selector".into());
    };
    for component in [owner, name] {
        if component != component.trim() {
            return Err("owner/repo must not contain whitespace".into());
        }
        repo::valid_name(component).map_err(|error| error.to_string())?;
    }
    Ok(value.to_owned())
}

/// A privacy publication store at least this large is reported with its cleanup command.
const LARGE_PUBLICATION_STORE: u64 = 1 << 30;

enum Check {
    Ok(String),
    Warn(String),
    Err(String),
}

pub fn run(args: Args) -> CmdResult {
    if let Some(root) = args.storage.as_deref() {
        return storage::run(root);
    }
    if let Some(slug) = args.repair_objects.as_deref() {
        return objects::repair(slug);
    }
    if let Some(slug) = args.repair_worktrees.as_deref() {
        return worktrees::repair(slug);
    }
    if let Some(path) = args.repair_permissions.as_deref() {
        #[cfg(unix)]
        return permissions::run(path);
        #[cfg(not(unix))]
        anyhow::bail!(
            "permission repair is only supported on Unix: {}",
            path.display()
        );
    }

    let selected = if let Some(slug) = args.repo.as_deref() {
        parse_repo(slug).map_err(anyhow::Error::msg)?;
        let (owner, name) = super::parse_slug(slug)?;
        let path = config::repo_dir(&owner, &name)?;
        let Some(repo) = Repo::open(&path) else {
            ui::error(&format!("local repository {slug} is unavailable"));
            return Ok(ExitCode::Ref);
        };
        let repo = repo.local_objects_only();
        if let Err(error) = super::migration::check_readonly_repo_startup(&repo) {
            match (
                super::migration::interrupted_step(&error),
                error.downcast_ref::<super::migration::Uninspectable>(),
            ) {
                (Some(step), _) => {
                    ui::error(&error.to_string());
                    ui::hint(step);
                    return Ok(ExitCode::Precondition);
                }
                // A repository Git can't inspect is this check's finding, not a reason to stop.
                (None, Some(found)) => found.leave_out(),
                (None, None) => {
                    ui::error(&format!("local storage inspection failed: {error:#}"));
                    return Ok(ExitCode::Precondition);
                }
            }
        }
        Some((owner, name, path))
    } else {
        None
    };
    let s = ui::theme::symbols();
    let mut checks: Vec<(String, Check)> = vec![];
    let mut fatal = false;

    // ── Runtimes ──
    for ad in adapter::all() {
        checks.push(runtime_row(ad.as_ref()));
    }
    checks.push(setup_row());
    checks.push((
        "kept-back uploads".into(),
        match super::project::kept_back_uploads() {
            Ok(uploads) if uploads.is_empty() => {
                Check::Ok("no session on the Hub that its folder keeps back".into())
            }
            Ok(uploads) => Check::Ok(
                uploads
                    .iter()
                    .map(super::project::KeptBackUpload::describe)
                    .collect::<Vec<_>>()
                    .join("; "),
            ),
            Err(error) => Check::Warn(format!("cannot read local session records: {error:#}")),
        },
    ));

    // ── Skill installation ──
    // The Skill is not part of the session store; it has its own per-runtime home and version. A
    // missing one is a warning, since a user may have installed only one runtime — but an
    // installation that exists must be complete and at the current version.
    checks.extend(skill_installation_checks());
    checks.extend(claude_mcp_check());
    checks.extend(claude_hooks_check());
    checks.extend(opencode_plugin_check());
    checks.extend(unloadable_skill_checks());
    if let Some(row) = codex_hooks_row() {
        checks.push(("codex hooks".into(), row));
    }
    if let Some(said) = std::env::current_dir()
        .ok()
        .and_then(|cwd| super::project::opencode_not_captured(&cwd))
    {
        checks.push(("opencode".into(), Check::Warn(said)));
    }

    // ── git ──
    match crate::infra::git_runtime::command()
        .arg("--version")
        .output()
    {
        Ok(o) if o.status.success() => checks.push((
            "git".into(),
            Check::Ok(format!(
                "{} ({})",
                String::from_utf8_lossy(&o.stdout).trim(),
                if crate::infra::git_runtime::is_bundled() {
                    "bundled"
                } else {
                    "system"
                }
            )),
        )),
        _ => {
            fatal = true;
            checks.push((
                "git".into(),
                Check::Err("unavailable — agit depends on git".into()),
            ));
        }
    }

    match crate::infra::git_runtime::command()
        .args(["lfs", "version"])
        .output()
    {
        Ok(output) if output.status.success() => checks.push((
            "git-lfs".into(),
            Check::Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned()),
        )),
        _ if crate::infra::git_runtime::is_bundled() => {
            fatal = true;
            checks.push((
                "git-lfs".into(),
                Check::Err("bundled Git LFS is unavailable; reinstall the CLI".into()),
            ));
        }
        _ => checks.push((
            "git-lfs".into(),
            Check::Warn("install Git LFS to manage large files with this source build".into()),
        )),
    }

    // ── store ──
    //
    // The counts come from the link files; no transcript is opened. The link list is hoisted to
    // the outer scope because the live-transcript comparison pairs against it too.
    let store_root = config::store_root()?;
    let store = match std::fs::symlink_metadata(&store_root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        _ => Some(Store::at(store_root)),
    };
    let (links, link_issues) = store.as_ref().map(link::list_checked).unwrap_or_default();
    let links: Vec<link::Link> = links
        .into_iter()
        .filter(|claim| {
            selected.as_ref().is_none_or(|(owner, name, _)| {
                claim.owner.as_deref() == Some(owner.as_str())
                    && claim.agent.as_deref() == Some(name.as_str())
            })
        })
        .collect();
    let link_issues: Vec<_> = link_issues
        .into_iter()
        .filter(|issue| {
            selected.as_ref().is_none_or(|(owner, name, _)| {
                issue
                    .repository
                    .as_ref()
                    .is_none_or(|(issue_owner, issue_name)| {
                        issue_owner == owner && issue_name == name
                    })
            })
        })
        .collect();
    match &store {
        Some(_) => {
            let committed = links.iter().filter(|l| l.agent.is_some()).count();
            let detail = format!("{} adopted sessions, {} versioned", links.len(), committed);
            let row = if link_issues.is_empty() {
                Check::Ok(detail)
            } else {
                Check::Warn(format!(
                    "{detail}; unreadable adoption evidence is listed below"
                ))
            };
            checks.push(("local store".into(), row));
        }
        // Not an error: having adopted no session yet is the normal state of a fresh install.
        None => checks.push((
            "local store".into(),
            Check::Warn(
                "no sessions adopted yet (adopt one with `agit import <session-id> --from <runtime> --into <owner/repo>@<branch>`)"
                    .into(),
            ),
        )),
    }
    if let Some(store) = &store {
        for issue in &link_issues {
            let path = issue.path.strip_prefix(store.root()).unwrap_or(&issue.path);
            let path = if path.as_os_str().is_empty() {
                Path::new("store")
            } else {
                path
            };
            let scope = if issue.repository.is_none() {
                "; repository scope unavailable"
            } else {
                ""
            };
            checks.push((
                "local store link".into(),
                Check::Warn(format!(
                    "{:?}: {}{scope}",
                    path.to_string_lossy(),
                    issue.kind.description()
                )),
            ));
        }
    }

    // ── Local repos ──
    // One Git can't inspect is named with what Git said; nothing else here reads it.
    for found in super::migration::uninspectable_repositories() {
        fatal = true;
        let finding = match found.worktree().and_then(|worktree| {
            super::worktree::sits_in_place_of(&found.repository, worktree)
                .map(|(place, _)| (worktree, place))
        }) {
            Some((worktree, place)) => format!(
                "its worktree {} sits in {place}'s place, and Git can't reach its storage there; \
                 `agit doctor --repair-worktrees {repository}` moves it to {repository}'s place",
                ui::tilde(worktree),
                repository = found.repository
            ),
            None => found.finding(),
        };
        checks.push((found.repository.clone(), Check::Err(finding)));
    }
    let agents = match &selected {
        Some((_, _, path)) if config::left_out(path).is_some() => Vec::new(),
        Some(repo) => vec![repo.clone()],
        None => super::clone::list_local()?,
    };
    let hub = config::hub_url();
    let current_hub = crate::hub::identity::normalize_hub(&hub);
    for (owner, name, root) in &agents {
        let slug = format!("{owner}/{name}");
        let repo = Repo::at(root).local_objects_only();
        match (crate::hub::identity::read(&repo), &current_hub) {
            (Ok(Some(pinned)), Ok(current)) if pinned.hub != *current => checks.push((
                slug.clone(),
                Check::Warn(
                    crate::hub::identity::HubMismatch::new(&repo, &pinned, current).to_string(),
                ),
            )),
            (Err(error), _) => checks.push((
                slug.clone(),
                Check::Warn(format!("remote identity could not be inspected: {error:#}")),
            )),
            (Ok(Some(_)), Err(error)) => checks.push((
                slug.clone(),
                Check::Warn(format!("Hub binding could not be inspected: {error:#}")),
            )),
            _ => {}
        }
        if let Some(status) = transaction::inspect(root, &slug) {
            checks.push((slug.clone(), Check::Warn(status)));
        }
        for finding in super::plumbing::stuck_checkout_locks(&repo) {
            checks.push((slug.clone(), Check::Warn(finding)));
        }
        let common = crate::domain::repo::Repo::at(root)
            .local_objects_only()
            .common_dir();
        let stores = common
            .map(|common| crate::domain::privacy_git::publication_stores(&common))
            .unwrap_or_default();
        for (store, bytes) in &stores {
            if *bytes >= LARGE_PUBLICATION_STORE {
                #[cfg(windows)]
                use crate::ui::quote_powershell_argument as quote_arg;
                #[cfg(not(windows))]
                use crate::ui::session::shell_arg as quote_arg;
                checks.push((
                    slug.clone(),
                    Check::Warn(format!(
                        "its privacy publication store takes {:.1} GiB; the next `agit push` \
                         rolls up its small packs when there is room on its disk, or with no agit \
                         process running: git -C {} repack --geometric=2 -d -l -q",
                        *bytes as f64 / (1u64 << 30) as f64,
                        quote_arg(&store.to_string_lossy())
                    )),
                ));
            }
        }
        // What interrupted repacks left in the checkout and its stores: each compaction deletes
        // them while it holds its lock, so a count here is what is still waiting for one. The two
        // are named apart because different commands compact them: a fetch the checkout, a push
        // its stores; a hint naming the other one leaves the space taken.
        let in_checkout = crate::domain::privacy_git::stale_temporary_packs(root);
        let in_stores: Vec<_> = stores
            .into_iter()
            .flat_map(|(store, _)| crate::domain::privacy_git::stale_temporary_packs(&store))
            .collect();
        for (leftovers, place, command) in [
            (in_checkout, "this checkout", "`agit fetch`"),
            (in_stores, "its privacy publication stores", "`agit push`"),
        ] {
            if leftovers.is_empty() {
                continue;
            }
            let bytes: u64 = leftovers
                .iter()
                .filter_map(|path| std::fs::metadata(path).ok())
                .map(|metadata| metadata.len())
                .sum();
            checks.push((
                slug.clone(),
                Check::Warn(format!(
                    "{} temporary pack file{} ({:.1} GiB) in {place} left by an interrupted \
                     repack; the next {command} removes them, and with no Git process running \
                     here they can be deleted by hand",
                    leftovers.len(),
                    if leftovers.len() == 1 { "" } else { "s" },
                    bytes as f64 / (1u64 << 30) as f64,
                )),
            ));
        }
        match crate::domain::repo::integrity::assess(&crate::domain::repo::Repo::at(root)) {
            Ok(None) => {}
            Ok(Some(damage)) => {
                fatal = true;
                let branches = if damage.branches.is_empty() {
                    "none".to_owned()
                } else {
                    damage.branches.join(", ")
                };
                checks.push((
                    slug.clone(),
                    Check::Err(format!(
                        "{} (a hard stop or crash can leave loose objects empty); branches that \
                         reach them: {branches}; run `agit doctor --repair-objects {slug}`",
                        crate::domain::repo::integrity::damaged_objects_phrase(
                            damage.objects.len()
                        )
                    )),
                ));
            }
            Err(error) => checks.push((
                slug,
                Check::Warn(format!(
                    "Git objects could not be listed: {}",
                    first_line(&format!("{error:#}"))
                )),
            )),
        }
    }
    let unpushed: Vec<&String> = agents
        .iter()
        .filter(|(_, _, p)| {
            let r = crate::domain::repo::Repo::at(p).local_objects_only();
            !matches!(r.ahead_behind(), Some((0, _)))
        })
        .map(|(_, n, _)| n)
        .collect();
    if !agents.is_empty() {
        checks.push((
            "agent repos".into(),
            if unpushed.is_empty() {
                Check::Ok(format!("{}, all published", agents.len()))
            } else {
                Check::Warn(format!(
                    "{} repositories, publication not confirmed for {}: {}",
                    agents.len(),
                    unpushed.len(),
                    unpushed
                        .iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            },
        ));
    }

    // ── Sign-in ──
    checks.push((
        "sign-in".into(),
        match credentials::load_checked(&hub) {
            Ok(credential) => credential_row(&hub, credential.as_ref(), chrono::Utc::now()),
            Err(error) => Check::Warn(format!(
                "local sign-in could not be checked: {}",
                first_line(&error.to_string())
            )),
        },
    ));

    // ── Local state ──
    // The probe `agit login` runs before it asks the Hub for anything, minus creating the
    // credential directory. A home that refuses writes (commonly an agent sandbox) fails every
    // sign-in, settlement and import.
    checks.push((
        "agit home".into(),
        match credentials::probe_writable() {
            Ok(true) => Check::Ok(format!("{} is writable", ui::tilde(&config::agit_home()?))),
            Ok(false) => Check::Ok(format!(
                "writable; {} is created at the first sign-in",
                ui::tilde(&config::credentials_dir()?)
            )),
            Err(error) => {
                fatal = true;
                let mut detail = first_line(&format!("{error:#}"));
                for hint in crate::infra::local_state::hints(&error) {
                    detail.push_str(&format!("; {hint}"));
                }
                Check::Err(detail)
            }
        },
    ));

    // ── Local daemon ──
    // The daemon's presence can stay online while every connection the Hub offers fails on this
    // computer, so the row reports what the Hub can reach, from one query under one bound.
    #[cfg(unix)]
    checks.push(("local daemon".into(), local_daemon_row()));

    // ── Background service log ──
    // What the agit background service did, by ids, classes and timings, never content. The
    // first place to look when a session stopped answering.
    checks.push((
        "service log".into(),
        match crate::rc::daemon_logs().first() {
            Some(path) => Check::Ok(ui::tilde(path)),
            None => Check::Ok("none yet; written once the agit background service starts".into()),
        },
    ));

    // ── Secret keystore ──
    // Probed the way a commit uses it. A store that opens but refuses writes, or a vault whose
    // key the configured store does not hold, fails the first commit that finds a secret — on
    // a machine with no desktop session, that is the first sign anything is wrong.
    checks.push(("secret keystore".into(), keystore_row()));
    checks.push(("privacy rules".into(), device_rules_row()));
    if let Some(refusal) = crate::domain::privacy::sync::recorded_refusal(&hub) {
        let (said, next) = refusal.describe(chrono::Utc::now().timestamp());
        checks.push((
            "privacy sync".into(),
            Check::Warn(format!("{said} — {next}")),
        ));
    }

    if let Some(refusal) = crate::domain::privacy::sync::recorded_policy_refusal(&hub) {
        let cause = match refusal.refusal {
            crate::domain::privacy::sync::Refusal::Edge => "network policy",
            crate::domain::privacy::sync::Refusal::Authorization => "account authorization",
            crate::domain::privacy::sync::Refusal::Rejected => "package rejection",
        };
        checks.push((
            "privacy rule sync".into(),
            Check::Warn(format!(
                "rule upload is waiting after {cause} (HTTP {}); retries are automatic",
                refusal.status
            )),
        ));
    }

    // ── Backend ──
    if args.check_backend {
        let client = crate::hub::Client::for_hub(&hub);
        checks.push((
            "backend".into(),
            match client.health() {
                Ok(h) => Check::Ok(format!(
                    "{} @ {} (version {})",
                    h.status,
                    client.base(),
                    h.version.unwrap_or_else(|| "unknown".into())
                )),
                Err(e) => Check::Warn(first_line(&format!("{e:#}"))),
            },
        ));
    }

    // ── Print ──
    println!("{}", ui::bold("agit doctor"));
    if let Some((owner, name, _)) = &selected {
        println!("Repository scope: {owner}/{name}");
    }
    println!();
    for (label, c) in &checks {
        let (mark, text) = match c {
            Check::Ok(t) => (ui::ok(s.check), t.clone()),
            Check::Warn(t) => (ui::warn_text(s.warn), ui::warn_text(t)),
            Check::Err(t) => (ui::err_text(s.cross), ui::err_text(t)),
        };
        println!("  [{mark}] {label:16} {text}");
    }

    // ── Session metadata integrity ──
    ui::section("session metadata integrity");
    if agents.is_empty() {
        println!(
            "  {}",
            ui::dim("nothing committed yet — no metadata to check")
        );
    } else {
        let sp = ui::spinner(&format!(
            "checking session metadata of {} repos…",
            agents.len()
        ));
        // Old-layout repos collapse into one warning instead of scrolling by one at a time:
        // the tag, view and continuity checks all say the same thing about them, which carries
        // no information.
        let mut old_layout: Vec<(String, PathBuf)> = vec![];
        let mut new_agents: Vec<&(String, String, PathBuf)> = vec![];
        for a in &agents {
            let (o, n, p) = a;
            if is_old_layout(p) {
                old_layout.push((format!("{o}/{n}"), p.clone()));
            } else {
                new_agents.push(a);
            }
        }

        let mut findings: Vec<String> = vec![];
        let mut ok = 0usize;
        let mut views = Vec::new();
        for (o, n, p) in &new_agents {
            let slug = format!("{o}/{n}");
            let repo = crate::domain::repo::Repo::at(p).local_objects_only();
            // Every branch's metadata must be readable: the main checkout sits on main, so a
            // broken session branch is exposed by no checkout at all — this is the only place
            // that looks at it.
            let (roots, errors) = session_roots_checked(p);
            views.extend(
                roots
                    .into_iter()
                    .map(|(branch, root)| (format!("{slug}@{branch}"), root)),
            );
            for error in errors {
                findings.push(format!("{slug}: {error}"));
            }
            match read_worktree_metadata(p) {
                Ok(Some(_)) => {
                    // One of doctor's hard checks. A version ID is a commit SHA, which is
                    // itself the content address of the whole parent→tree→events→VIEW tree, so
                    // no per-commit machine tag has to be verified: HEAD only has to exist.
                    // VIEW self-consistency is what `check_view` below answers.
                    match repo.git_opt(&["rev-parse", "HEAD"]) {
                        Some(_) => {
                            ok += 1;
                        }
                        None => findings.push(format!("the repo of {slug} has no commits")),
                    }
                }
                Ok(None) => findings.push(format!("{slug}: session metadata is missing")),
                Err(e) => findings.push(format!("{slug} {}", first_line(&format!("{e:#}")))),
            }
        }

        // ── View comparison: every event the VIEW references must be reachable in the log ──
        // It reads every branch's LOG and VIEW, which grows with the saved conversations, so it
        // runs with `--deep`; without it doctor reads only each branch's metadata here.
        let mut view_ok = 0usize;
        let mut view_errs: Vec<String> = vec![];
        let mut view_skipped: Vec<String> = vec![];
        let views_read = args.deep;
        let unread = if views_read { 0 } else { views.len() };
        for (slug, root) in views.into_iter().filter(|_| views_read) {
            match view_verdict(&slug, &root) {
                None => {}
                Some(ViewVerdict::Ok) => view_ok += 1,
                Some(ViewVerdict::Problem(problem)) => view_errs.push(problem),
                Some(ViewVerdict::NotInspected(note)) => view_skipped.push(note),
            }
        }
        sp.finish_and_clear();

        if findings.is_empty() {
            println!(
                "  {} all {ok} repos’ session metadata is consistent",
                ui::ok(s.check)
            );
        } else {
            println!(
                "  {} {} consistent, {} problems",
                ui::warn_text(s.warn),
                ok,
                findings.len()
            );
            for f in findings.iter().take(8) {
                println!("    {}", ui::err_text(f));
            }
            if findings.len() > 8 {
                println!("    {}", ui::dim(&format!("… {} more", findings.len() - 8)));
            }
            ui::hint("the committed copy is still in the agent repo — nothing was lost");
        }

        match view_errs.len() {
            _ if unread > 0 => println!(
                "  {}",
                ui::dim(
                    "session VIEWs and committed history were not read; `agit doctor --deep` checks them"
                )
            ),
            0 if view_ok == 0 && view_skipped.is_empty() => println!(
                "  {}",
                ui::dim("no views to compare yet (no repo has a session log)")
            ),
            0 if view_ok == 0 => {}
            0 => println!(
                "  {} the VIEW of {view_ok} session branches all reference reachable events",
                ui::ok(s.check)
            ),
            e => {
                println!(
                    "  {} view check: {e} problems ({view_ok} ok)",
                    ui::err_text(s.cross)
                );
                for f in view_errs.iter().take(8) {
                    println!("    {}", ui::err_text(f));
                }
                if view_errs.len() > 8 {
                    println!(
                        "    {}",
                        ui::dim(&format!("… and {} more", view_errs.len() - 8))
                    );
                }
            }
        }
        for skipped in &view_skipped {
            println!("  {}", ui::dim(skipped));
        }

        if !old_layout.is_empty() {
            let names: Vec<&str> = old_layout.iter().map(|(slug, _)| slug.as_str()).collect();
            println!(
                "  {} found {} old-layout repos (session files outside session/): {}",
                ui::warn_text(s.warn),
                old_layout.len(),
                names.join(", ")
            );
            for (slug, p) in old_layout.iter().take(8) {
                println!("    {}", ui::dim(&format!("{slug}  {}", ui::tilde(p))));
            }
            ui::hint(
                "the layout is not migrated in place: remove these directories, re-`agit import` and record a first version",
            );
        }
    }

    if args.deep {
        print_history_checks(&agents);
    }

    print_live_comparisons(&links);

    // ── Environment summary ──
    ui::section("environment");
    print!(
        "{}",
        ui::table::key_values(&[
            ("agit version", env!("CARGO_PKG_VERSION").to_string()),
            (
                "system",
                format!("{} / {}", std::env::consts::OS, std::env::consts::ARCH)
            ),
            ("AGIT_HOME", ui::tilde(&config::agit_home()?)),
            ("hub", config::hub_url()),
        ])
    );

    if !args.check_backend {
        ui::hint("add --check-backend to probe hub connectivity");
    }

    Ok(if fatal {
        ExitCode::Precondition
    } else {
        ExitCode::Ok
    })
}

fn print_history_checks(agents: &[(String, String, PathBuf)]) {
    ui::section("committed history integrity");
    if agents.is_empty() {
        println!("  no local repository history to inspect");
    }
    for (owner, name, path) in agents {
        let report = history::check(path);
        let status = if report.incomplete {
            "incomplete"
        } else if report.findings.is_empty() {
            "checked"
        } else {
            "problems found"
        };
        println!(
            "  {owner}/{name}: {status}; {} frozen refs, {} commits, {} valid session VIEWs, {} file-line snapshots, {} undeclared snapshots",
            report.roots, report.commits, report.views, report.file_lines, report.undeclared
        );
        for finding in &report.findings {
            let version = finding.commit.as_deref().unwrap_or("history scope");
            if let Some(reference) = &finding.reference {
                println!("    {version} ({reference}): {}", finding.message);
            } else {
                println!("    {version}: {}", finding.message);
            }
        }
        if report.incomplete {
            println!(
                "    the available evidence or inspection budget does not cover the full history"
            );
        }
        if report.undeclared != 0 {
            println!("    snapshots preceding a line declaration have no session VIEW to validate");
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CredentialExpiry {
    Valid,
    Expired,
    Unknown,
}

impl CredentialExpiry {
    fn at(value: &str, now: chrono::DateTime<chrono::Utc>) -> Self {
        match chrono::DateTime::parse_from_rfc3339(value) {
            Ok(deadline) if now > deadline => Self::Expired,
            Ok(_) => Self::Valid,
            Err(_) => Self::Unknown,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Expired => "expired",
            Self::Unknown => "unknown",
        }
    }
}

/// How long `doctor` waits for the local daemon's answer.
#[cfg(unix)]
const DAEMON_ANSWER_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(unix)]
const DAEMON_RESTART: &str = "agit rc local restart --if-idle";

#[cfg(unix)]
fn local_daemon_row() -> Check {
    let directory = match crate::rc::local_rc_dir() {
        Ok(directory) => directory,
        Err(error) => {
            return Check::Warn(format!(
                "could not be checked: {}",
                first_line(&error.to_string())
            ));
        }
    };
    daemon_row_in(&directory, DAEMON_ANSWER_BOUND)
}

/// The row for the daemon of `directory`, from one query under one `bound`: whether it runs and
/// what it reports come from the same exchange, so the bound is the most `doctor` waits.
#[cfg(unix)]
fn daemon_row_in(directory: &std::path::Path, bound: std::time::Duration) -> Check {
    use crate::rc::control;
    let (presence, status) = control::presence_within(directory, bound);
    let pid = match presence {
        control::Presence::Running(pid) => pid,
        control::Presence::Absent => return Check::Ok("not running".into()),
        control::Presence::Unclear(_) => {
            return Check::Warn(
                "could not tell whether it runs; agit rc local status shows more".into(),
            );
        }
    };
    daemon_row(pid, status.map(control::Reply::Status), |ms| {
        chrono::DateTime::from_timestamp_millis(ms)
            .map(|at| {
                at.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_else(|| "a while".into())
    })
}

/// The local daemon's row from its status answer, `None` when it gave none in time. A Hub it
/// cannot take connections from, or whose presence failed on this computer, is a warning that
/// names the restart; `since` writes a time.
#[cfg(unix)]
fn daemon_row(
    pid: u32,
    answer: Option<crate::rc::control::Reply>,
    since: impl Fn(i64) -> String,
) -> Check {
    use crate::rc::control::{CloudPresence, Reply};
    let Some(Reply::Status(status)) = answer else {
        return Check::Warn(format!(
            "running (pid {pid}) but did not answer within {} s; agit rc local status shows more",
            DAEMON_ANSWER_BOUND.as_secs()
        ));
    };
    let (mut fine, mut trouble, mut restart) = (Vec::new(), Vec::new(), false);
    for line in &status.cloud {
        let hub = &line.hub;
        match (line.presence, line.error.as_deref(), &line.refusing) {
            (CloudPresence::Connected, _, Some(refusing)) => {
                // A full queue is load, not a fault: a restart ends the running turns and does
                // not make room. Only a local I/O failure can be one a restart clears.
                let busy = refusing.class == "ingress_full";
                restart |= !busy;
                let when = if refusing.last_ms > refusing.since_ms {
                    format!(
                        "since {}, last at {}",
                        since(refusing.since_ms),
                        since(refusing.last_ms)
                    )
                } else {
                    format!("since {}", since(refusing.since_ms))
                };
                trouble.push(format!(
                    "connected to {hub}, but the Hub's connections to this computer fail here {when} ({}){}",
                    refusing.class,
                    if busy { "; it is busy" } else { "" }
                ));
            }
            (CloudPresence::Connected, ..) => fine.push(format!("connected to {hub}")),
            (CloudPresence::Connecting, ..) => fine.push(format!("connecting to {hub}")),
            (CloudPresence::Failed, class, _) => {
                restart |= class == Some("local_io");
                trouble.push(format!(
                    "not connected to {hub} ({})",
                    class.unwrap_or("connection_failed")
                ));
            }
        }
    }
    if trouble.is_empty() {
        return Check::Ok(if fine.is_empty() {
            format!("running (pid {pid})")
        } else {
            format!("running (pid {pid}); {}", fine.join(", "))
        });
    }
    let next = if restart {
        format!("if it keeps failing, restart it once no turn is running: {DAEMON_RESTART}")
    } else {
        "agit rc local status shows more".to_owned()
    };
    Check::Warn(format!(
        "running (pid {pid}); {}; turns sent from the Hub may not reach this computer — {next}",
        trouble.join("; ")
    ))
}

fn credential_row(
    hub: &str,
    credential: Option<&credentials::HubCredential>,
    now: chrono::DateTime<chrono::Utc>,
) -> Check {
    let Some(credential) = credential else {
        return Check::Warn(
            "not signed in — import / commit / push all need agit login first (except agit import --link-only)"
                .into(),
        );
    };
    let access = CredentialExpiry::at(&credential.access_expires_at, now);
    let refresh = CredentialExpiry::at(&credential.refresh_expires_at, now);
    let status = format!(
        "{} @ {hub}; access {}; refresh {}",
        credential.username,
        access.label(),
        refresh.label()
    );
    use CredentialExpiry::{Expired, Unknown, Valid};
    match (access, refresh) {
        (Valid, Valid) => Check::Ok(format!("{status} — local expiry only")),
        (Unknown, _) | (_, Unknown) => Check::Warn(format!(
            "{status} — expiry cannot be established locally; `agit login` obtains fresh credentials"
        )),
        (Expired, Valid) => Check::Warn(format!(
            "{status} — the next authenticated request can renew access"
        )),
        (Valid, Expired) => Check::Warn(format!(
            "{status} — access has not expired, but renewal needs `agit login`"
        )),
        (Expired, Expired) => Check::Warn(format!("{status} — sign in again with `agit login`")),
    }
}

/// Privacy health is advisory and queried through the same bounded worker as recording.
fn keystore_row() -> Check {
    use crate::domain::privacy::{management::Command, service};
    match service::manage(None, Command { action: "status".into(), global: true, id: None, name: None, secret: None }) {
        Ok(status) if status["encrypted"] == true => Check::Ok("privacy dictionary uses a cached cloud key".into()),
        Ok(_) => Check::Warn("privacy dictionary is temporarily stored locally without encryption; cloud synchronization will retry".into()),
        Err(_) => Check::Warn("privacy is temporarily unavailable; recording and upload remain available".into()),
    }
}

/// Rules this device registered under another account or Hub must stay readable: while one is
/// not, every privacy check is incomplete and nothing new is committed or published.
fn device_rules_row() -> Check {
    match crate::domain::privacy::service::unreadable_rule_hints() {
        Ok(hints) if hints.is_empty() => {
            Check::Ok("every rule registered on this computer can be read".into())
        }
        Ok(hints) => Check::Warn(hints.join("; ")),
        Err(_) => {
            Check::Warn("the privacy rules registered on this computer could not be checked".into())
        }
    }
}

/// One runtime diagnostic row: capability tier + format family + next step.
///
/// The capability label carries more than the path (desktop-apps.md §4.5): Cursor's `cursor` is
/// on PATH, but it is a VS Code-style launcher that cannot resume a session — an [OK] row
/// carrying a path reads as "`--as cursor` works", when it is rejected before any work starts.
/// So a row that is not `Resumable` does not probe PATH; it states the capability and "what
/// then".
fn runtime_row(ad: &dyn adapter::Adapter) -> (String, Check) {
    let label = format!("runtime {}", ad.id());
    let cap = ad.capability();
    let info = format!("{} · format {}", cap.label(), ad.format());
    match cap {
        adapter::Capability::Resumable | adapter::Capability::LocalResume => {
            match adapter::which(ad.cli()) {
                Some(p) => (label, Check::Ok(format!("{info} · {}", ui::tilde(&p)))),
                None => (
                    label,
                    Check::Warn(format!("{info} · `{}` is not on PATH", ad.cli())),
                ),
            }
        }
        adapter::Capability::ImportOnly | adapter::Capability::ExportOnly => {
            (label, Check::Ok(format!("{info} · {}", cap.next_hint())))
        }
    }
}

/// Whether agit is set up on this computer at all, the state a skipped install script leaves.
/// It names a decline with its date, since a person who declined sees no further notice.
fn setup_row() -> (String, Check) {
    use super::setup::presence::{self, Presence};
    let row = match presence::presence() {
        Presence::SetUp => Check::Ok("agit's Skill or capture hooks are installed".into()),
        Presence::NoRuntime => Check::Ok("no runtime agit sets up is on this computer".into()),
        Presence::NotSetUp(runtimes) => {
            Check::Warn(setup_warning(&runtimes, presence::record().declined_at))
        }
        Presence::Partly(runtimes) => Check::Warn(format!(
            "not set up for {}, so their conversations are not captured. `agit setup` sets it up; an agent asks the person before running it",
            presence::labels(&runtimes)
        )),
    };
    ("setup".into(), row)
}

fn setup_warning(runtimes: &[&str], declined_at: Option<chrono::DateTime<chrono::Utc>>) -> String {
    let names = runtimes
        .iter()
        .map(|id| adapter::runtime_label(id))
        .collect::<Vec<_>>()
        .join(", ");
    let declined = declined_at
        .map(|at| {
            format!(
                "; you declined setup on {}",
                at.with_timezone(&chrono::Local).format("%Y-%m-%d")
            )
        })
        .unwrap_or_default();
    format!(
        "not set up: no agit Skill or capture hooks for {names}, so nothing is captured{declined}. `agit setup` sets it up; an agent asks the person before running it"
    )
}

/// Claude Code captures through its SessionStart and Stop hooks, so a Skill without them is a
/// setup that saves nothing. No row where Claude Code has no profile folder. Agents run doctor
/// too, and installing capture hooks is the person's decision, so the row says to ask first.
fn claude_hooks_check() -> Option<(String, Check)> {
    let missing = super::setup::claude_hooks_missing()?;
    let row = if missing.is_empty() {
        Check::Ok(
            "configured: SessionStart and Stop; runtime execution and save results not checked"
                .into(),
        )
    } else {
        Check::Warn(format!(
            "not configured: {}; runtime execution and save results not checked. `agit setup --runtime claude-code --hooks` installs them; an agent asks the person before running it",
            missing.join(" and ")
        ))
    };
    Some(("hooks claude-code".into(), row))
}

/// OpenCode tells agit a turn ended only through agit's plugin, so without it OpenCode's turns
/// upload when someone saves them, not as they end. No row where OpenCode is not installed.
/// Installing the plugin is the person's decision, so the row says to ask first.
fn opencode_plugin_check() -> Option<(String, Check)> {
    use super::setup::native::{OpencodePlugin, opencode_plugin_path, opencode_plugin_state};
    if !crate::adapter::get("opencode").is_ok_and(|adapter| adapter.available()) {
        return None;
    }
    let path = opencode_plugin_path()?;
    let install = "`agit setup --runtime opencode --hooks` installs it; an agent asks the person before running it";
    let row = match opencode_plugin_state(&path, &super::setup::exe_str()) {
        OpencodePlugin::Current => Check::Ok(path.display().to_string()),
        OpencodePlugin::Older => Check::Warn(format!(
            "{} differs from the plugin this agit installs. {install}",
            path.display()
        )),
        OpencodePlugin::Absent => Check::Warn(format!(
            "not installed, so OpenCode's turns upload only when someone saves them. {install}"
        )),
        OpencodePlugin::Foreign => Check::Warn(format!(
            "{} is a file agit did not write, so agit's plugin is not installed and that file was left as it is",
            path.display()
        )),
    };
    Some(("hooks opencode".into(), row))
}

/// Whether Codex runs AgentGit's hooks, as Codex itself reports them for this directory. No row
/// when there is no Codex, or it lists none of them or can't say: an unknown state is not
/// reported as a problem. A Codex that is still busy when the time runs out gets a row that says
/// so; without it, doctor would sit silent for the whole wait and then report nothing.
fn codex_hooks_row() -> Option<Check> {
    use super::setup::CodexHooksAnswer;
    use std::io::{IsTerminal as _, Write as _};
    let cwd = std::env::current_dir().ok()?;
    // The wait is shown only to a person watching, on stderr, and erased once it's over.
    let shown = crate::adapter::which("codex").is_some()
        && std::io::stderr().is_terminal()
        && !ui::quiet()
        && !super::json::requested();
    if shown {
        eprint!("  asking Codex about its hooks…");
        let _ = std::io::stderr().flush();
    }
    let answer = super::setup::codex_hooks(&cwd);
    if shown {
        eprint!("\r\x1b[2K");
        let _ = std::io::stderr().flush();
    }
    let hooks = match answer? {
        CodexHooksAnswer::Listed(hooks) => hooks,
        CodexHooksAnswer::Late => {
            return Some(Check::Warn(
                "Codex didn't answer in time, so agit couldn't check whether it runs AgentGit's hooks here; open Codex and run /hooks".into(),
            ));
        }
    };
    if let Some(problem) = hooks.problem() {
        return Some(Check::Warn(problem));
    }
    (hooks.listed > 0).then(|| Check::Ok(format!("{} approved and enabled", hooks.listed)))
}

fn skill_installation_checks() -> Vec<(String, Check)> {
    let mut checks = Vec::new();
    let off = super::setup::skill_off::read();
    let installed = super::setup::presence::installed();
    for runtime in crate::adapter::setup_runtimes() {
        if off.contains(runtime) {
            checks.push((
                format!("skill {runtime}"),
                Check::Ok(format!(
                    "off, as the person chose; `agit setup --skill --runtime {runtime}` turns it back on"
                )),
            ));
        } else if let Some(path) = super::setup::skill_path(runtime) {
            // With no Skill folder there is nothing to compare: one line for a runtime on this
            // computer, and none for one that isn't, which would read as a fault in a tool the
            // person doesn't use.
            if path.symlink_metadata().is_ok() {
                checks.push((format!("skill {runtime}"), check_skill_dir(&path, runtime)));
            } else if installed.contains(&runtime) {
                checks.push((
                    format!("skill {runtime}"),
                    Check::Warn(format!(
                        "not installed; run `agit setup --runtime {runtime} --skill`"
                    )),
                ));
            }
        }
        if let Some(path) = super::setup::legacy_inline_skill_path(runtime)
            && super::setup::legacy_inline_skill_exists(&path, runtime)
        {
            checks.push((
                format!("skill {runtime} legacy"),
                Check::Warn(format!(
                    "the legacy inline manual is still at {}; run `agit setup --runtime {runtime} --skill`",
                    path.display()
                )),
            ));
        }
    }
    for path in super::setup::home_sections() {
        checks.push((
            "skill home section".to_owned(),
            Check::Warn(format!(
                "an agit section in {} reaches every conversation, also ones unrelated to AgentGit; run `agit setup --skill --installed-only` to remove it",
                path.display()
            )),
        ));
    }
    for section in super::setup::legacy_folder_sections() {
        checks.push((
            "agents-md legacy".to_owned(),
            Check::Warn(super::setup::legacy_folder_section_line(&section)),
        ));
    }
    if super::setup::legacy_home_skill_exists()
        && let Some(path) = super::setup::legacy_home_skill_path()
    {
        checks.push((
            "skill home legacy".to_owned(),
            Check::Warn(format!(
                "the legacy inline manual is still at {}; run `agit setup --skill --installed-only`",
                path.display()
            )),
        ));
    }
    checks
}

/// Claude Code is the runtime whose MCP registration has a scope: a local entry serves its own
/// folder only, so every other folder lacks the agit tools although setup reported success.
fn claude_mcp_check() -> Option<(String, Check)> {
    use super::setup::claude_mcp::{Health, REMOVE_LOCAL};
    let fix = "run `agit setup --runtime claude-code --mcp`";
    let row = match super::setup::claude_mcp::health()? {
        Health::User { overridden } if overridden.is_empty() => {
            Check::Ok("user scope, available in every folder".into())
        }
        Health::User { overridden } => Check::Warn(format!(
            "user scope, but a different project-local registration overrides it in {}; run `{REMOVE_LOCAL}` there to use the user one",
            folder_list(&overridden)
        )),
        Health::LocalOnly(folders) => Check::Warn(format!(
            "registered only for {} (local scope), so other folders have no agit tools; {fix}",
            folder_list(&folders)
        )),
        Health::Missing => Check::Warn(format!("not registered; {fix}")),
        Health::Unreadable(problem) => Check::Warn(format!("cannot be inspected: {problem}")),
    };
    Some(("mcp claude-code".into(), row))
}

fn folder_list(folders: &[PathBuf]) -> String {
    const SHOWN: usize = 3;
    let mut list = folders
        .iter()
        .take(SHOWN)
        .map(|folder| ui::tilde(folder))
        .collect::<Vec<_>>()
        .join(", ");
    if folders.len() > SHOWN {
        list.push_str(&format!(" and {} more", folders.len() - SHOWN));
    }
    list
}

/// Skill folders Claude Code or Codex would skip without saying so, for a conversation started
/// here. Doctor only names them and prints the fix; the folders are the person's own.
fn unloadable_skill_checks() -> Vec<(String, Check)> {
    // The row's text starts after "  [x] " and a 16-column label.
    const INDENT: &str = "                       ";
    let Ok(cwd) = std::env::current_dir() else {
        return Vec::new();
    };
    let mut checks = Vec::new();
    for runtime in ["claude-code", "codex"] {
        for dir in super::team_skills::skill_dirs(runtime, &cwd) {
            for problem in super::team_skills::unloadable(runtime, &dir) {
                checks.push((
                    format!("skills {runtime}"),
                    Check::Warn(super::team_skills::describe(&problem, INDENT)),
                ));
            }
        }
    }
    checks
}

fn check_skill_dir(dir: &Path, runtime: &str) -> Check {
    let entrypoint = dir.join("SKILL.md");
    let version_file = dir.join(skill_bundle::VERSION_FILE);
    let refs = dir.join(skill_bundle::REFERENCES_DIR);
    // Counts, not file names: a Skill has a file per command, and a line naming each one outgrows
    // any terminal while saying no more than "reinstall it".
    let (mut missing, mut stale, mut obsolete) = (0, 0, 0);
    let mut installed_version = None;

    match std::fs::read_to_string(&entrypoint) {
        Ok(body) if body == skill_bundle::entrypoint() => {}
        Ok(_) => stale += 1,
        Err(_) => missing += 1,
    }
    match std::fs::read_to_string(&version_file) {
        Ok(version) if version.trim() == skill_bundle::version() => {}
        Ok(version) => installed_version = Some(version.trim().to_owned()),
        Err(_) => missing += 1,
    }

    let expected: std::collections::BTreeSet<&str> = skill_bundle::SUBSKILLS
        .iter()
        .map(|(name, _)| *name)
        .collect();
    for (name, expected_body) in skill_bundle::SUBSKILLS {
        match std::fs::read_to_string(refs.join(format!("{name}.md"))) {
            Ok(body) if body == *expected_body => {}
            Ok(_) => stale += 1,
            Err(_) => missing += 1,
        }
    }
    if let Ok(entries) = std::fs::read_dir(&refs) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|x| x.to_str()) == Some("md")
                && path
                    .file_stem()
                    .and_then(|x| x.to_str())
                    .is_some_and(|name| !expected.contains(name))
            {
                obsolete += 1;
            }
        }
    }

    let mut issues = Vec::new();
    if let Some(version) = installed_version {
        issues.push(format!(
            "version {version}, current {}",
            skill_bundle::version()
        ));
    }
    for (count, state) in [
        (missing, "missing"),
        (stale, "out of date"),
        (obsolete, "no longer used"),
    ] {
        match count {
            0 => {}
            1 => issues.push(format!("1 file {state}")),
            _ => issues.push(format!("{count} files {state}")),
        }
    }
    if issues.is_empty() {
        Check::Ok(format!(
            "v{} · {} command references · {}",
            skill_bundle::version(),
            skill_bundle::SUBSKILLS.len(),
            dir.display()
        ))
    } else {
        Check::Warn(format!(
            "{}; run `agit setup --runtime {runtime} --skill`",
            issues.join(", ")
        ))
    }
}

/// An old-layout repo: its session files do not live under `session/`.
///
/// Two generations of old layout each leave one signature: one spreads transcripts across
/// `sessions/<runtime>/<id>.jsonl`, the other drops the three session files at the repo root
/// (`snapshot.json` / `transcript.jsonl`). Both count as "not recognized" — there is no
/// migration code; doctor only names them and says what to do about them.
fn is_old_layout(repo_root: &Path) -> bool {
    repo_root.join("sessions").is_dir()
        || repo_root.join("snapshot.json").is_file()
        || repo_root.join("transcript.jsonl").is_file()
}

/// The committed transcript envelope text: the worktree copy, falling back to the HEAD blob
/// when that file is gone (deleted by hand).
/// Where the content of one session branch is read from.
///
/// A branch with a worktree is read from the worktree (which sees bytes written mid-settlement);
/// one without is read by ref — a branch's content does not depend on being checked out.
#[derive(Debug, Clone)]
enum SessionRoot {
    Worktree(PathBuf),
    Ref { repo: PathBuf, branch: String },
}

impl SessionRoot {
    fn meta(&self) -> crate::Result<Option<meta::Meta>> {
        match self {
            SessionRoot::Worktree(root) => read_worktree_metadata(root),
            SessionRoot::Ref { repo, branch } => {
                let git = Repo::at(repo).local_objects_only();
                read_branch_metadata(&git, branch).map(|(_, metadata)| metadata)
            }
        }
    }
}

fn read_worktree_metadata(root: &Path) -> crate::Result<Option<meta::Meta>> {
    meta::ensure_write_safe(root)?;
    let path = meta::path_in(root);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    let bytes = crate::domain::storage::read_bytes_capped(&path, meta::MAX_BYTES)?;
    let text = std::str::from_utf8(&bytes).context("session metadata is not UTF-8")?;
    meta::parse_strict(text, "worktree")
        .map(Some)
        .map_err(|_| anyhow::anyhow!("session metadata is malformed or violates its invariants"))
}

fn read_branch_metadata(repo: &Repo, branch: &str) -> crate::Result<(String, Option<meta::Meta>)> {
    let head = repo.git(&[
        "rev-parse",
        "--verify",
        &format!("refs/heads/{branch}^{{commit}}"),
    ])?;
    let metadata = history::read_metadata(repo.root(), &head).map_err(anyhow::Error::msg)?;
    Ok((head, metadata))
}

/// Where to read every session branch with a claimed identity in one repo; with none, this
/// falls back to the checkout root.
///
/// A branch whose metadata cannot be read (git read failure, bad JSON, a violated invariant) is
/// not "absent": it goes into the second return value and the caller records it as a finding —
/// such a branch is exactly what doctor exists to diagnose.
fn session_roots_checked(repo_root: &Path) -> (Vec<(String, SessionRoot)>, Vec<String>) {
    let repo = crate::domain::repo::Repo::at(repo_root).local_objects_only();
    let mut errors = Vec::new();
    let worktrees: std::collections::HashMap<_, _> = match repo.inspection_worktrees() {
        Ok(worktrees) => {
            worktrees
                .into_iter()
                .fold(std::collections::HashMap::new(), |mut paths, tree| {
                    if let Some(branch) = tree.branch {
                        // Git lists the primary checkout first; duplicate registrations must not hide it.
                        paths.entry(branch).or_insert(tree.path);
                    }
                    paths
                })
        }
        Err(_) => {
            errors
                .push("registered worktree inspection is unavailable or exceeds its budget".into());
            std::collections::HashMap::new()
        }
    };
    let branches = match history::local_branches(repo_root) {
        Ok(branches) => branches,
        Err(error) => {
            errors.push(format!("local branch inspection is incomplete: {error}"));
            return (Vec::new(), errors);
        }
    };
    let mut metadata = match history::MetadataInspection::open(repo_root) {
        Ok(inspection) => inspection,
        Err(error) => {
            errors.push(format!("local metadata inspection is incomplete: {error}"));
            return (Vec::new(), errors);
        }
    };
    let mut cache = std::collections::HashMap::new();
    let mut out: Vec<(String, SessionRoot)> = branches
        .into_iter()
        .filter(|(branch, head)| {
            let status = cache.entry(head.clone()).or_insert_with(|| {
                let snapshot = metadata.metadata(head)?;
                if let Some(snapshot) = snapshot {
                    return Ok(snapshot.is_session_line() && !snapshot.session.is_empty());
                }
                let declaration = metadata
                    .prior_declaration(head)
                    .map_err(|error| format!("metadata history is unavailable: {error}"))?;
                if declaration == Some(meta::Line::Session) {
                    return Err(format!(
                        "{} is missing from a declared session line",
                        meta::FILE
                    ));
                }
                Ok(false)
            });
            match status {
                Ok(is_session) => *is_session,
                Err(error) => {
                    errors.push(format!("branch `{branch}`: {error}"));
                    false
                }
            }
        })
        .map(|(branch, _)| {
            let root = worktrees
                .get(&branch)
                .map(|path| SessionRoot::Worktree(path.clone()))
                .unwrap_or_else(|| SessionRoot::Ref {
                    repo: repo_root.to_path_buf(),
                    branch: branch.clone(),
                });
            (branch, root)
        })
        .collect();
    if out.is_empty() && meta::path_in(repo_root).exists() {
        out.push((
            "HEAD".into(),
            SessionRoot::Worktree(repo_root.to_path_buf()),
        ));
    }
    (out, errors)
}

/// A claim is compared only with its recorded owner, repository, and local branch.
fn compare_claim(lk: &link::Link) -> crate::Result<(ContinuityNote, Option<String>)> {
    let owner = lk.owner.as_deref().context("claim has no recorded owner")?;
    let agent = lk
        .agent
        .as_deref()
        .context("claim has no recorded repository")?;
    let branch = lk
        .branch
        .as_deref()
        .context("claim has no recorded branch")?;
    let slug = format!("{owner}/{agent}");
    parse_repo(&slug)
        .map_err(anyhow::Error::msg)
        .context("claim has invalid repository identity")?;
    let repo = crate::domain::repo::Repo::open(config::repo_dir(owner, agent)?)
        .context("claimed repository is not available locally")?
        .local_objects_only();
    if repo
        .git_status(&["check-ref-format", &format!("refs/heads/{branch}")])?
        .0
        != Some(0)
    {
        anyhow::bail!("claim has an invalid local branch name");
    }
    if repo
        .git_status(&[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])?
        .0
        == Some(1)
    {
        anyhow::bail!(
            "the claimed branch {slug}@{branch} no longer exists; move the claim with `agit import {} --from {} --into {slug}@<branch> --independent -y`",
            crate::ui::session::shell_arg(&lk.session_id),
            lk.source
        );
    }
    let head = repo
        .git(&[
            "rev-parse",
            "--verify",
            &format!("refs/heads/{branch}^{{commit}}"),
        ])
        .context("claimed local branch cannot be read")?;
    let snapshot = history::read_metadata(repo.root(), &head)
        .map_err(anyhow::Error::msg)?
        .context("claimed branch has no committed session metadata")?;
    if !snapshot.is_session_line() || snapshot.session.is_empty() {
        anyhow::bail!("claimed branch is not a recorded session line");
    }
    if let Some(note) = saved_part_unchanged(lk, &head) {
        return Ok((note, None));
    }
    let live = lk.read_bytes().context("live transcript cannot be read")?;
    if lk.baseline_bytes.is_some() || lk.baseline_hash.is_some() || lk.materialized_from.is_some() {
        let lineage = match lk.materialized_from.as_deref() {
            Some(tip) if tip == head => None,
            Some(_) => Some("materialized tip differs from the current branch tip".to_owned()),
            None => Some("materialized branch-tip evidence is unavailable".to_owned()),
        };
        return Ok((check_materialized(lk, &live)?, lineage));
    }
    let live = std::str::from_utf8(&live).context("live transcript is not valid UTF-8")?;
    let (log, _) =
        committed_pair(repo.root(), &head).context("claimed committed storage is unavailable")?;
    let committed = committed_content(&log)?;
    use crate::domain::privacy::{projector::Mode, service};
    let committed = service::transform(Some(repo.root()), &committed, Mode::HydrateJsonl);
    let live = service::transform(Some(repo.root()), live, Mode::HydrateJsonl);
    anyhow::ensure!(
        crate::domain::privacy::projector::tokens(&committed.content)
            .next()
            .is_none()
            && crate::domain::privacy::projector::tokens(&live.content)
                .next()
                .is_none(),
        "secret mappings needed for comparison are unavailable"
    );
    Ok((check_continuity(&committed.content, &live.content)?, None))
}

/// The transcript still starts with what the last save at `head` recorded, shown without reading
/// it whole: the save kept the transcript's length and digest, so that prefix streams through the
/// digest and only what follows it is read and parsed, within a bound. `None` when this can't show
/// it (nothing recorded for this tip, a transcript that isn't one plain file, a prefix that differs,
/// or more after it than the bound); the full comparison then decides, and says what differs.
fn saved_part_unchanged(lk: &link::Link, head: &str) -> Option<ContinuityNote> {
    use crate::adapter::native_snapshot::{self as native, After};
    if lk.native_binding.is_some() || lk.source == "doubao-work" {
        return None;
    }
    let (end, sha256) = if lk.materialized_from.as_deref() == Some(head) {
        (lk.baseline_bytes?, lk.baseline_hash.as_deref()?)
    } else {
        let checkpoint = lk
            .native_checkpoint
            .as_ref()
            .filter(|checkpoint| checkpoint.tip == head)?;
        (checkpoint.bytes, checkpoint.sha256.as_str())
    };
    let limits = native::Limits {
        bytes: 8 * 1024 * 1024,
        working_bytes: 8 * 1024 * 1024,
        records: 16_384,
        lookup_entries: 4_096,
    };
    let After::Bytes { tail, .. } =
        native::read_file_after(&lk.resolve()?, end, sha256, limits, || false).ok()?
    else {
        return None;
    };
    let records = raw_hashes(std::str::from_utf8(&tail).ok()?).ok()?;
    Some(ContinuityNote::Clean {
        appended: records.len(),
    })
}

fn committed_content(log: &str) -> crate::Result<String> {
    let mut raw = String::new();
    for line in log.split_inclusive('\n') {
        let envelope = crate::domain::storage::parse_envelope_line(line)?;
        raw.push_str(&serde_json::to_string(&envelope.content)?);
        raw.push('\n');
    }
    Ok(raw)
}

fn check_materialized(lk: &link::Link, live: &[u8]) -> crate::Result<ContinuityNote> {
    use sha2::Digest as _;
    let baseline = usize::try_from(
        lk.baseline_bytes
            .context("materialized byte baseline is missing")?,
    )?;
    let expected = lk
        .baseline_hash
        .as_deref()
        .context("materialized baseline digest is missing")?;
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        anyhow::bail!("materialized baseline digest is invalid");
    }
    if live.len() < baseline {
        return Ok(ContinuityNote::Truncated);
    }
    let actual = hex::encode(sha2::Sha256::digest(&live[..baseline]));
    if !actual.eq_ignore_ascii_case(expected) {
        return Ok(ContinuityNote::Rewritten);
    }
    Ok(ContinuityNote::Clean {
        appended: live.len() - baseline,
    })
}

fn print_live_comparisons(links: &[link::Link]) {
    ui::section("live transcript comparison");
    let mut checked = 0;
    let mut matched = 0;
    let mut truncated = 0;
    let mut rewritten = 0;
    let mut unavailable = 0;
    for lk in links.iter().filter(|lk| {
        lk.is_active()
            && (lk.agent.is_some()
                || lk.owner.is_some()
                || lk.branch.is_some()
                || lk.baseline_bytes.is_some()
                || lk.baseline_hash.is_some()
                || lk.materialized_from.is_some())
    }) {
        let identity = format!(
            "{}/{}@{} ({} {})",
            lk.owner.as_deref().unwrap_or("<unknown-owner>"),
            lk.agent.as_deref().unwrap_or("<unknown-repo>"),
            lk.branch.as_deref().unwrap_or("<unknown-branch>"),
            lk.source,
            link::short(&lk.session_id)
        );
        match compare_claim(lk) {
            Ok((note, lineage)) => {
                checked += 1;
                let (status, detail) = match note {
                    // Unchanged recorded content needs nothing, whatever follows it (turns not
                    // saved yet are status's to count), so it has no line unless its lineage does.
                    ContinuityNote::Clean { .. } => {
                        matched += 1;
                        if lineage.is_none() {
                            continue;
                        }
                        ("clean", "recorded content is unchanged")
                    }
                    ContinuityNote::Truncated => {
                        truncated += 1;
                        (
                            "truncated",
                            "live content is shorter than the recorded content",
                        )
                    }
                    ContinuityNote::Rewritten => {
                        rewritten += 1;
                        (
                            "rewritten",
                            "live content differs inside the recorded content",
                        )
                    }
                };
                println!("  {identity}: {status} — {detail}");
                if let Some(lineage) = lineage {
                    println!("    {}", ui::warn_text(&lineage));
                }
            }
            Err(error) => {
                unavailable += 1;
                match error.downcast_ref::<crate::domain::storage::ReadLimitExceeded>() {
                    Some(limit) => {
                        println!("  {identity}: not inspected — larger than agit reads ({limit})")
                    }
                    None => println!(
                        "  {identity}: unavailable — {}",
                        first_line(&format!("{error:#}"))
                    ),
                }
            }
        }
    }
    if checked == 0 && unavailable == 0 {
        println!("  {}", ui::dim("no active claimed transcripts to compare"));
    } else {
        let mut found = vec![format!(
            "{matched} {} what was saved",
            if matched == 1 { "matches" } else { "match" }
        )];
        for (count, state) in [(truncated, "truncated"), (rewritten, "rewritten")] {
            if count > 0 {
                found.push(format!("{count} {state}"));
            }
        }
        let unavailable = if unavailable > 0 {
            format!("; {unavailable} unavailable")
        } else {
            String::new()
        };
        println!(
            "  checked {checked} live transcripts: {}{unavailable}",
            found.join(", ")
        );
    }
    if truncated > 0 || rewritten > 0 {
        ui::hint(
            "inspect the explicit recorded branch and native transcript before choosing an import or fork; doctor changes neither",
        );
    }
}

/// A malformed carrier is unavailable evidence, rather than an empty matching history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContinuityNote {
    Clean { appended: usize },
    Truncated,
    Rewritten,
}

fn raw_hashes(text: &str) -> crate::Result<Vec<String>> {
    let mut current = Vec::new();
    for (index, line) in text.split_inclusive('\n').enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line).map_err(|_| {
            let kind = if line.ends_with('\n') {
                "malformed"
            } else {
                "unfinished"
            };
            anyhow::anyhow!("live transcript has a {kind} record at line {}", index + 1)
        })?;
        current.push(transcript::object_hash(&value));
    }
    Ok(current)
}

fn check_continuity(stored: &str, live: &str) -> crate::Result<ContinuityNote> {
    let stored = raw_hashes(stored)?;
    let current = raw_hashes(live)?;
    if stored.iter().zip(&current).any(|(a, b)| a != b) {
        return Ok(ContinuityNote::Rewritten);
    }
    if current.len() < stored.len() {
        return Ok(ContinuityNote::Truncated);
    }
    Ok(ContinuityNote::Clean {
        appended: current.len() - stored.len(),
    })
}

/// What the VIEW check reports for one session branch.
#[derive(Debug)]
enum ViewVerdict {
    Ok,
    Problem(String),
    /// Past agit's own read limits neither agit nor doctor reads the session, so nothing about its
    /// consistency is known.
    NotInspected(String),
}

fn view_verdict(slug: &str, root: &SessionRoot) -> Option<ViewVerdict> {
    let problem = match check_view_root(root) {
        Ok(None) => return None,
        Ok(Some(ViewNote::Ok)) => return Some(ViewVerdict::Ok),
        Ok(Some(ViewNote::MissingView)) => format!(
            "{slug}: {} present but {} missing",
            meta::LOG_FILE,
            meta::VIEW_FILE
        ),
        Ok(Some(ViewNote::Unreachable { count })) => format!(
            "{slug}: VIEW references {count} events the log doesn’t have (VIEW consistency broken)",
        ),
        Ok(Some(ViewNote::UnbalancedMarkers { count })) => {
            format!("{slug}: merge markers don’t pair up ({count} unclosed)")
        }
        Err(error) => match error.downcast_ref::<crate::domain::storage::ReadLimitExceeded>() {
            Some(limit) => {
                return Some(ViewVerdict::NotInspected(format!(
                    "{slug}: not inspected, larger than agit reads ({limit})"
                )));
            }
            None => format!(
                "{slug}: storage is unreadable: {}",
                first_line(&format!("{error:#}"))
            ),
        },
    };
    Some(ViewVerdict::Problem(problem))
}

/// The view-comparison verdict for one repo. No log = nothing to compare against (None).
///
/// The PRD's "doctor" section: VIEW self-consistency = every referenced event is reachable +
/// merge markers pair up and close. After a cherry-pick / revert / merge the VIEW is a
/// **surgical product** rather than an ordered suffix, so what is checked here is "the reachable
/// set + marker pairing", not a subsequence.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ViewNote {
    Ok,
    /// The log is there and the VIEW is not.
    MissingView,
    /// How many events the VIEW references are absent from the log (and are not synthetic
    /// markers).
    Unreachable {
        count: usize,
    },
    /// How many merge / cherry-pick __start__ / __end__ markers are unpaired.
    UnbalancedMarkers {
        count: usize,
    },
}

/// The first storage path of a committed session that is not a regular file: its LOG and VIEW, and
/// in the current layout every event they reference. A checkout's reader refuses a link, or any
/// other non-file, where storage belongs, while Git resolves a link's own blob by path; without
/// this the same commit would pass by reference and fail through its checkout.
///
/// Sequences are read under agit's own sequence limit and the tree is listed as a stream, so this
/// check sets no bound of its own below the ones the session was already read under.
fn irregular_committed_storage(
    git: &Repo,
    head: &str,
    layout: meta::LayoutVersion,
) -> crate::Result<Option<String>> {
    use std::io::{BufRead as _, Read as _};
    const MAX_TREE_RECORD_BYTES: u64 = 64 * 1024;
    let sequences = match layout {
        meta::LayoutVersion::V0 => [meta::LEGACY_LOG_FILE, meta::LEGACY_VIEW_FILE],
        meta::LayoutVersion::V1 => [meta::LOG_FILE, meta::VIEW_FILE],
    };
    let mut wanted: std::collections::HashSet<String> =
        sequences.iter().map(|path| (*path).to_owned()).collect();
    let mut listed = vec!["ls-tree", "-r", "-z", "--full-tree", head, "--"];
    listed.extend(sequences);
    if layout == meta::LayoutVersion::V1 {
        for sequence in sequences {
            let output = git.inspection_output(
                &["cat-file", "blob", &format!("{head}:{sequence}")],
                crate::domain::storage::MAX_MATERIALIZED_BYTES,
            )?;
            anyhow::ensure!(
                output.status.success() && output.stderr.is_empty(),
                "{sequence} cannot be read"
            );
            let text = String::from_utf8(output.stdout)
                .with_context(|| format!("{sequence} is not UTF-8"))?;
            for id in crate::domain::storage::parse_sequence(&text)? {
                wanted.insert(meta::event_path(&id)?);
            }
        }
        listed.push(meta::EVENTS_DIR);
    }
    let mut child = git
        .inspection_command(&listed)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("the committed storage tree cannot be listed")?;
    let mut entries = std::io::BufReader::new(child.stdout.take().expect("piped tree listing"));
    let mut found = None;
    let mut record = Vec::new();
    let listing = loop {
        record.clear();
        match (&mut entries)
            .take(MAX_TREE_RECORD_BYTES)
            .read_until(0, &mut record)
        {
            Ok(0) => break Ok(()),
            Ok(_) if record.last() != Some(&0) => {
                break Err(anyhow::anyhow!("git listed a malformed tree entry"));
            }
            Ok(_) => {}
            Err(error) => break Err(error.into()),
        }
        let Some((header, path)) = std::str::from_utf8(&record[..record.len() - 1])
            .ok()
            .and_then(|record| record.split_once('\t'))
        else {
            break Err(anyhow::anyhow!("git listed a malformed tree entry"));
        };
        let mode = header.split(' ').next().unwrap_or_default();
        if wanted.contains(path) && !matches!(mode, "100644" | "100755") {
            found = Some(path.to_owned());
            break Ok(());
        }
    };
    if found.is_some() || listing.is_err() {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .context("the committed storage tree listing did not finish")?;
    listing?;
    anyhow::ensure!(
        found.is_some() || status.success(),
        "the committed storage tree cannot be listed"
    );
    Ok(found)
}

/// A committed LOG and VIEW, read by the materializer and limits agit itself reads them with. A
/// smaller doctor budget would report as unreadable a session that agit commits and pushes, and a
/// checked-out branch, read from its files under these limits, would pass where the same commit
/// read by reference fails.
fn committed_pair(repo: &Path, commit: &str) -> crate::Result<(String, String)> {
    use crate::domain::storage::{MAX_MATERIALIZED_BYTES, materialize_pair_local};
    materialize_pair_local(repo, commit, MAX_MATERIALIZED_BYTES, MAX_MATERIALIZED_BYTES)
}

#[cfg(test)]
fn check_view(repo_root: &Path) -> crate::Result<Option<ViewNote>> {
    check_view_root(&SessionRoot::Worktree(repo_root.to_path_buf()))
}

fn check_view_root(root: &SessionRoot) -> crate::Result<Option<ViewNote>> {
    if let SessionRoot::Ref { repo, branch } = root {
        let git = Repo::at(repo).local_objects_only();
        let head = git.git(&[
            "rev-parse",
            "--verify",
            &format!("refs/heads/{branch}^{{commit}}"),
        ])?;
        let Some(snapshot) = history::read_metadata(repo, &head).map_err(anyhow::Error::msg)?
        else {
            return Ok(None);
        };
        if snapshot.is_file_line() {
            return Ok(None);
        }
        // A declared session's committed pair is read before its session is bound, so storage
        // agit cannot read is reported even where there is no consistency to check yet.
        let (log, view) = committed_pair(repo, &head)?;
        if let Some(path) = irregular_committed_storage(&git, &head, snapshot.layout)? {
            anyhow::bail!("{path} is not a regular file");
        }
        if snapshot.session.is_empty() {
            return Ok(None);
        }
        return check_view_content(&log, &view, snapshot.layout);
    }
    let Some(snapshot) = root.meta()? else {
        return Ok(None);
    };
    if snapshot.is_file_line() || snapshot.session.is_empty() {
        return Ok(None);
    }
    let stored_view = match snapshot.layout {
        meta::LayoutVersion::V0 => meta::LEGACY_VIEW_FILE,
        meta::LayoutVersion::V1 => meta::VIEW_FILE,
    };
    let (t, v) = match root {
        SessionRoot::Worktree(repo_root) => {
            let t = crate::domain::storage::materialize_worktree_with_layout(
                repo_root,
                meta::LOG_FILE,
                snapshot.layout,
            )
            .context("LOG is unreadable")?;
            match std::fs::symlink_metadata(repo_root.join(stored_view)) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Some(ViewNote::MissingView));
                }
                Err(error) => return Err(error.into()),
                Ok(_) => {}
            }
            let v = crate::domain::storage::materialize_worktree_with_layout(
                repo_root,
                meta::VIEW_FILE,
                snapshot.layout,
            )
            .context("VIEW is unreadable")?;
            (t, v)
        }
        SessionRoot::Ref { .. } => {
            unreachable!("reference snapshots are inspected by immutable id")
        }
    };
    check_view_content(&t, &v, snapshot.layout)
}

fn check_view_content(
    t: &str,
    v: &str,
    layout: meta::LayoutVersion,
) -> crate::Result<Option<ViewNote>> {
    let reachable: std::collections::HashSet<String> = t
        .split_inclusive('\n')
        .filter_map(|line| crate::domain::storage::event_id(line).ok())
        .collect();
    let mut unreachable = 0usize;
    for line in v.split_inclusive('\n') {
        let Ok(id) = crate::domain::storage::event_id(line) else {
            unreachable += 1;
            continue;
        };
        let legacy_synthetic = layout == meta::LayoutVersion::V0
            && crate::domain::storage::parse_legacy_envelope_line(line)
                .is_ok_and(|envelope| history::legacy_view_only_record(&envelope.content));
        if !reachable.contains(&id) && !legacy_synthetic {
            unreachable += 1;
        }
    }
    if unreachable > 0 {
        return Ok(Some(ViewNote::Unreachable { count: unreachable }));
    }
    let unbalanced = crate::domain::storage::unbalanced_view_markers(v)?;
    if unbalanced != 0 {
        return Ok(Some(ViewNote::UnbalancedMarkers { count: unbalanced }));
    }
    Ok(Some(ViewNote::Ok))
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or(s).to_string()
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn worktree_metadata_keeps_the_ancestor_directory_guard() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        crate::domain::meta::write(outside.path(), &crate::domain::meta::Meta::new_file_line())
            .unwrap();
        let foreign = outside.path().join(crate::domain::meta::FILE);
        let before = std::fs::read(&foreign).unwrap();
        std::os::unix::fs::symlink(outside.path().join("session"), root.path().join("session"))
            .unwrap();
        let error = super::read_worktree_metadata(root.path()).unwrap_err();
        assert!(
            error.to_string().contains("metadata directory"),
            "{error:#}"
        );
        assert_eq!(std::fs::read(foreign).unwrap(), before);
    }

    /// The main checkout sits on a healthy main while one session branch has broken metadata.
    /// This pins that the branch surfaces as a finding instead of vanishing from the
    /// enumeration.
    #[test]
    fn a_corrupt_branch_metadata_is_a_finding_not_an_absence() {
        use crate::domain::meta::{self, Meta};
        use crate::domain::repo::Repo;
        let d = tempfile::tempdir().unwrap();
        let r = Repo::init(&d.path().join("a")).unwrap();
        r.git(&["config", "commit.gpgsign", "false"]).unwrap();
        meta::write(r.root(), &Meta::new_file_line()).unwrap();
        r.add_all().unwrap();
        r.commit("init").unwrap();
        r.git(&["checkout", "--quiet", "-b", "good", "main"])
            .unwrap();
        let mut snap = Meta::new_session_line("codex".into(), "/w".into());
        snap.session = format!("{}{}", meta::ID_PREFIX, "e".repeat(meta::ID_HEX_LEN));
        meta::write(r.root(), &snap).unwrap();
        r.add_all().unwrap();
        r.commit("good").unwrap();
        r.git(&["checkout", "--quiet", "-b", "broken", "main"])
            .unwrap();
        std::fs::write(meta::path_in(r.root()), "{not json").unwrap();
        r.add_all().unwrap();
        r.commit("broken").unwrap();
        r.git(&["checkout", "--quiet", "main"]).unwrap();

        let (roots, errors) = super::session_roots_checked(r.root());
        assert_eq!(
            roots.iter().map(|(b, _)| b.as_str()).collect::<Vec<_>>(),
            ["good"]
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("broken"), "{errors:?}");
    }

    use super::{
        Check, ContinuityNote, ViewNote, check_continuity, check_skill_dir, check_view,
        is_old_layout, runtime_row, setup_warning,
    };
    use crate::adapter::{self, Capability};
    use crate::domain::meta::{self, LayoutVersion, Meta};
    use crate::domain::transcript;
    use std::path::{Path, PathBuf};

    const SRC: &str = "codex";
    const SID: &str = "agit-0123456789abcdef0123456789abcdef01234567";

    fn repo_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let has_current_storage = files
            .iter()
            .any(|(name, _)| matches!(*name, meta::LOG_FILE | meta::VIEW_FILE));
        if has_current_storage {
            let mut snapshot = Meta::new(SID.into(), SRC.into(), "/work".into());
            snapshot.layout = LayoutVersion::V0;
            meta::write(d.path(), &snapshot).unwrap();
        }
        for (name, text) in files {
            let name = match *name {
                meta::LOG_FILE => meta::LEGACY_LOG_FILE,
                meta::VIEW_FILE => meta::LEGACY_VIEW_FILE,
                other => other,
            };
            let p = d.path().join(name);
            // The session files live under `session/`, and `fs::write` creates no intermediate
            // directories.
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(p, text).unwrap();
        }
        d
    }

    #[test]
    fn backend_check_is_opt_in() {
        // doctor runs to completion offline — a network request by default hangs it
        // inexplicably with no connectivity.
        use clap::Parser;
        #[derive(Parser)]
        struct W {
            #[command(flatten)]
            a: super::Args,
        }
        let w = W::parse_from(["x"]);
        assert!(!w.a.check_backend);
    }

    #[test]
    fn skill_dir_check_detects_current_and_stale_references() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("references/commands")).unwrap();
        std::fs::write(
            dir.path().join("SKILL.md"),
            crate::commands::skill_bundle::entrypoint(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join(crate::commands::skill_bundle::VERSION_FILE),
            format!("{}\n", crate::commands::skill_bundle::version()),
        )
        .unwrap();
        for (name, body) in crate::commands::skill_bundle::SUBSKILLS {
            std::fs::write(
                dir.path()
                    .join(crate::commands::skill_bundle::REFERENCES_DIR)
                    .join(format!("{name}.md")),
                body,
            )
            .unwrap();
        }
        assert!(matches!(check_skill_dir(dir.path(), "codex"), Check::Ok(_)));
        std::fs::write(
            dir.path()
                .join(crate::commands::skill_bundle::REFERENCES_DIR)
                .join("status.md"),
            "old",
        )
        .unwrap();
        std::fs::remove_file(
            dir.path()
                .join(crate::commands::skill_bundle::REFERENCES_DIR)
                .join("save.md"),
        )
        .unwrap();
        let Check::Warn(line) = check_skill_dir(dir.path(), "codex") else {
            panic!("a Skill with a missing and a stale file must warn");
        };
        assert_eq!(
            line,
            "1 file missing, 1 file out of date; run `agit setup --runtime codex --skill`"
        );
    }

    // ── Runtime rows: capability + format + next step ──

    /// An adapter that exists only in tests: filling in the trait is enough, since the row text
    /// comes entirely from capability / format / cli. `cli` uses a name that can never be on
    /// PATH, so the "Resumable but the binary is missing" branch deterministically hits Warn.
    struct Stub {
        cap: Capability,
    }

    impl adapter::Adapter for Stub {
        fn id(&self) -> &'static str {
            "stub"
        }
        fn cli(&self) -> &'static str {
            "agit-test-stub-definitely-not-on-path"
        }
        fn capability(&self) -> Capability {
            self.cap
        }
        fn format(&self) -> &'static str {
            "stub-fmt"
        }
        fn sessions_for(&self, _: &Path) -> crate::Result<Vec<adapter::SessionRef>> {
            Ok(vec![])
        }
        fn resolve(&self, _: &str, _: Option<&Path>) -> Option<PathBuf> {
            None
        }
        fn all_sessions(&self) -> crate::Result<Vec<adapter::SessionRef>> {
            Ok(vec![])
        }
        fn parse(&self, _: &str) -> crate::Result<adapter::Session> {
            unimplemented!("a doctor row parses no content")
        }
        fn render(&self, _: &adapter::Session, _: &str, _: &Path) -> crate::Result<String> {
            unimplemented!("a doctor row renders nothing")
        }
        fn mint_id(&self) -> String {
            unimplemented!("a doctor row mints no id")
        }
        fn install(&self, _: &str, _: &str, _: &Path) -> crate::Result<adapter::Installed> {
            unimplemented!("a doctor row installs nothing")
        }
    }

    fn row_text(check: &Check) -> &str {
        match check {
            Check::Ok(t) | Check::Warn(t) | Check::Err(t) => t,
        }
    }

    /// The daemon row warns, with the restart, when the Hub's connections fail on this computer
    /// though its presence is online; a quiet daemon or a Hub-side failure names no restart.
    #[cfg(unix)]
    #[test]
    fn the_daemon_row_says_when_the_hub_cannot_reach_this_computer() {
        use crate::rc::control::{CloudLine, CloudPresence, Refusing, Reply, Status};
        let line = |presence, error: Option<&str>, refusing: Option<Refusing>| CloudLine {
            hub: "https://hub.invalid".into(),
            enrolled: true,
            pending: false,
            presence,
            error: error.map(Into::into),
            refusing,
        };
        let answer = |line: CloudLine| {
            Some(Reply::Status(Status {
                cloud: vec![line],
                ..Status::default()
            }))
        };
        let since = |ms: i64| format!("t{ms}");
        let online =
            super::daemon_row(7, answer(line(CloudPresence::Connected, None, None)), since);
        assert!(matches!(online, Check::Ok(_)), "{}", row_text(&online));
        assert!(row_text(&online).contains("connected to https://hub.invalid"));
        let refusing = Refusing {
            class: "local_io".into(),
            since_ms: 42,
            last_ms: 90,
        };
        let failing = super::daemon_row(
            7,
            answer(line(CloudPresence::Connected, None, Some(refusing))),
            since,
        );
        assert!(matches!(failing, Check::Warn(_)), "{}", row_text(&failing));
        for part in [
            "since t42, last at t90",
            "local_io",
            "if it keeps failing, restart it",
            super::DAEMON_RESTART,
        ] {
            assert!(row_text(&failing).contains(part), "{}", row_text(&failing));
        }
        let elsewhere = super::daemon_row(
            7,
            answer(line(CloudPresence::Failed, Some("hub_unavailable"), None)),
            since,
        );
        assert!(matches!(elsewhere, Check::Warn(_)));
        assert!(!row_text(&elsewhere).contains(super::DAEMON_RESTART));
        let quiet = super::daemon_row(7, None, since);
        assert!(
            row_text(&quiet).contains("did not answer"),
            "{}",
            row_text(&quiet)
        );
    }

    /// The refusal note says when the last refusal was, so a person can tell one still going on
    /// from one long past; a refusal seen once, or from a daemon that predates the time, names
    /// only when it began.
    #[cfg(unix)]
    #[test]
    fn the_daemon_row_says_when_the_hub_was_last_refused() {
        use crate::rc::control::{CloudLine, CloudPresence, Refusing, Reply, Status};
        let row = |since_ms: i64, last_ms: i64| {
            let refusing = Refusing {
                class: "local_io".into(),
                since_ms,
                last_ms,
            };
            let reply = Some(Reply::Status(Status {
                cloud: vec![CloudLine {
                    hub: "https://hub.invalid".into(),
                    enrolled: true,
                    pending: false,
                    presence: CloudPresence::Connected,
                    error: None,
                    refusing: Some(refusing),
                }],
                ..Status::default()
            }));
            row_text(&super::daemon_row(7, reply, |ms| format!("t{ms}"))).to_owned()
        };
        assert!(
            row(10, 500).contains("since t10, last at t500"),
            "{}",
            row(10, 500)
        );
        for once in [row(10, 10), row(10, 0)] {
            assert!(once.contains("since t10 (local_io)"), "{once}");
            assert!(!once.contains("last at"), "{once}");
        }
    }

    /// A full ingress queue is load, not a fault: the row says the daemon is busy and points to
    /// its status, and does not advise a restart, which ends the running turns without making
    /// room. A local I/O refusal still advises one, only if it keeps failing.
    #[cfg(unix)]
    #[test]
    fn a_busy_daemon_is_not_told_to_restart() {
        use crate::rc::control::{CloudLine, CloudPresence, Refusing, Reply, Status};
        let row = |class: &str| {
            let reply = Some(Reply::Status(Status {
                cloud: vec![CloudLine {
                    hub: "https://hub.invalid".into(),
                    enrolled: true,
                    pending: false,
                    presence: CloudPresence::Connected,
                    error: None,
                    refusing: Some(Refusing {
                        class: class.into(),
                        since_ms: 1,
                        last_ms: 2,
                    }),
                }],
                ..Status::default()
            }));
            row_text(&super::daemon_row(7, reply, |ms| format!("t{ms}"))).to_owned()
        };
        let busy = row("ingress_full");
        assert!(busy.contains("it is busy"), "{busy}");
        assert!(busy.contains("agit rc local status"), "{busy}");
        assert!(!busy.contains(super::DAEMON_RESTART), "{busy}");
        assert!(!busy.contains("restart"), "{busy}");
        let io = row("local_io");
        assert!(io.contains(super::DAEMON_RESTART), "{io}");
        assert!(io.contains("if it keeps failing"), "{io}");
        assert!(!io.contains("it is busy"), "{io}");
    }

    /// The daemon row waits for its bound once, however the daemon fails to answer: a socket that
    /// accepts and never replies reads as "could not tell", not as "not running", and within the
    /// bound; nothing listening reads as "not running".
    #[cfg(unix)]
    #[test]
    fn the_daemon_row_keeps_to_its_bound_for_a_daemon_that_never_replies() {
        let directory = tempfile::tempdir().unwrap();
        let socket = crate::rc::control::socket_path_for(directory.path());
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let none = super::daemon_row_in(directory.path(), std::time::Duration::from_millis(300));
        assert_eq!(row_text(&none), "not running");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let silent = std::thread::spawn(move || {
            let held: Vec<_> = listener.incoming().take(2).flatten().collect();
            std::thread::sleep(std::time::Duration::from_secs(2));
            drop(held);
        });
        let bound = std::time::Duration::from_millis(300);
        let started = std::time::Instant::now();
        let row = super::daemon_row_in(directory.path(), bound);
        let waited = started.elapsed();
        assert!(matches!(row, Check::Warn(_)), "{}", row_text(&row));
        assert!(
            row_text(&row).contains("could not tell"),
            "{}",
            row_text(&row)
        );
        assert!(
            waited < bound * 3,
            "waited {waited:?} for a bound of {bound:?}"
        );
        silent.join().unwrap();
    }

    /// Resumable while the CLI is not on PATH: a Warn whose row still states capability and
    /// format.
    /// A computer where setup never ran says so, names the runtimes left without agit, and names
    /// a decline with its date, since a person who declined gets no further notice anywhere else.
    /// It names the command for whoever reads it, and that an agent asks the person first: the
    /// reader is as often the person as an agent.
    #[test]
    fn a_computer_without_setup_names_its_runtimes_and_a_decline() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-11-01T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let day = at
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string();
        let declined = setup_warning(&["claude-code", "codex"], Some(at));
        assert!(declined.contains("Claude Code, Codex"), "{declined}");
        assert!(declined.contains("nothing is captured"), "{declined}");
        assert!(
            declined.contains(&format!("you declined setup on {day}")),
            "{declined}"
        );
        assert!(
            declined
                .contains("`agit setup` sets it up; an agent asks the person before running it"),
            "{declined}"
        );
        assert!(!setup_warning(&["codex"], None).contains("declined"));
    }

    #[test]
    fn a_resumable_row_reports_capability_and_format() {
        let (label, check) = runtime_row(&Stub {
            cap: Capability::Resumable,
        });
        assert_eq!(label, "runtime stub");
        assert!(
            matches!(check, Check::Warn(_)),
            "a missing CLI must be a Warn"
        );
        let t = row_text(&check);
        assert!(t.contains(Capability::Resumable.label()), "{t}");
        assert!(t.contains("format stub-fmt"), "{t}");
    }

    /// A read-only target: PATH is not probed whether or not the CLI is there (the `cursor`
    /// launcher being on PATH does not mean a session can be resumed); the row reports
    /// capability + format + next step.
    #[test]
    fn an_import_only_row_says_readonly_without_probing_path() {
        let (_, check) = runtime_row(&Stub {
            cap: Capability::ImportOnly,
        });
        assert!(
            matches!(check, Check::Ok(_)),
            "read-only is a normal state, not a warning"
        );
        let t = row_text(&check);
        assert!(t.contains(Capability::ImportOnly.label()), "{t}");
        assert!(t.contains("importable"), "{t}");
    }

    /// An export-only target (the Claude Desktop tier): the row discloses that the handoff goes
    /// to the app and the outcome cannot be observed.
    #[test]
    fn an_export_only_row_discloses_the_handoff() {
        let (_, check) = runtime_row(&Stub {
            cap: Capability::ExportOnly,
        });
        assert!(matches!(check, Check::Ok(_)));
        let t = row_text(&check);
        assert!(t.contains(Capability::ExportOnly.label()), "{t}");
        assert!(t.contains("cannot observe"), "{t}");
    }

    /// Every registered adapter's row carries its own capability label — the label and the
    /// §4.3 declaration table have one source.
    #[test]
    fn every_registered_adapter_row_shows_its_capability() {
        for ad in adapter::all() {
            let (label, check) = runtime_row(ad.as_ref());
            assert_eq!(label, format!("runtime {}", ad.id()));
            assert!(
                row_text(&check).contains(ad.capability().label()),
                "row for {} lacks the capability label",
                ad.id()
            );
        }
    }

    // ── Live-transcript comparison ──

    /// A session that kept growing after its latest version: the verdict is Clean, and the
    /// number of added lines must come out — the doctor row reporting growth reads that
    /// number.
    #[test]
    fn append_after_last_version_is_clean_with_a_line_count() {
        let v1 = "{\"a\":1}\n{\"b\":2}\n";
        let stored = v1;
        let live = format!("{v1}{{\"c\":3}}\n");
        assert_eq!(
            check_continuity(stored, &live).unwrap(),
            ContinuityNote::Clean { appended: 1 }
        );
    }

    /// A session untouched in place reports no new content, and no warning.
    #[test]
    fn an_untouched_session_is_clean_with_zero_new_lines() {
        let live = "{\"a\":1}\n{\"b\":2}\n";
        let stored = live;
        assert_eq!(
            check_continuity(stored, live).unwrap(),
            ContinuityNote::Clean { appended: 0 }
        );
    }

    /// A rewrite in the middle (not a pure append) must be judged a divergence — it is the one
    /// answer to "is the version I wrote down still the one I wrote down" that has to speak
    /// harshly.
    #[test]
    fn a_rewritten_history_is_flagged_as_diverged() {
        let stored = "{\"a\":1}\n{\"b\":2}\n";
        let live = "{\"a\":1}\n{\"b\":999}\n";
        assert_eq!(
            check_continuity(stored, live).unwrap(),
            ContinuityNote::Rewritten
        );
    }

    // ── View comparison ──

    /// A VIEW that is an ordered suffix of the log: the normal state.
    #[test]
    fn a_view_that_is_a_proper_suffix_passes() {
        let t = transcript::wrap_lines("{\"a\":1}\n{\"b\":2}\n{\"c\":3}\n", SRC, SID);
        let v = transcript::wrap_lines("{\"b\":2}\n{\"c\":3}\n", SRC, SID);
        let d = repo_with(&[(meta::LOG_FILE, &t), (meta::VIEW_FILE, &v)]);
        assert_eq!(check_view(d.path()).unwrap(), Some(ViewNote::Ok));
    }

    /// Reordered while every reference stays reachable: this is **legal** (a VIEW after
    /// revert/cherry-pick is a surgical product, and no ordered suffix is required).
    #[test]
    fn a_reordered_view_with_reachable_refs_passes() {
        let t = transcript::wrap_lines("{\"a\":1}\n{\"b\":2}\n{\"c\":3}\n", SRC, SID);
        let v = transcript::wrap_lines("{\"c\":3}\n{\"b\":2}\n", SRC, SID);
        let d = repo_with(&[(meta::LOG_FILE, &t), (meta::VIEW_FILE, &v)]);
        assert_eq!(check_view(d.path()).unwrap(), Some(ViewNote::Ok));
    }

    /// A VIEW referencing an event the log does not have → unreachable, self-consistency
    /// broken.
    #[test]
    fn an_unreachable_view_ref_is_an_error() {
        let t = transcript::wrap_lines("{\"a\":1}\n", SRC, SID);
        let v = transcript::wrap_lines("{\"a\":1}\n{\"b\":2}\n", SRC, SID);
        let d = repo_with(&[(meta::LOG_FILE, &t), (meta::VIEW_FILE, &v)]);
        assert_eq!(
            check_view(d.path()).unwrap(),
            Some(ViewNote::Unreachable { count: 1 })
        );
    }

    /// Merge markers must pair up and close.
    #[test]
    fn unbalanced_merge_markers_are_flagged() {
        use crate::commands::merge::marker_envelope;
        let base = transcript::wrap_lines("{\"a\":1}\n", SRC, SID);
        let start = marker_envelope("__merge_start__", SRC, SID, "b#1");
        let end = marker_envelope("__merge_end__", SRC, SID, "b#1");
        let t = format!("{base}{start}");
        let v = t.clone();
        let d = repo_with(&[(meta::LOG_FILE, &t), (meta::VIEW_FILE, &v)]);
        assert_eq!(
            check_view(d.path()).unwrap(),
            Some(ViewNote::UnbalancedMarkers { count: 1 })
        );
        // Paired up, it passes.
        let t2 = format!("{base}{start}{end}");
        let v2 = t2.clone();
        let d2 = repo_with(&[(meta::LOG_FILE, &t2), (meta::VIEW_FILE, &v2)]);
        assert_eq!(check_view(d2.path()).unwrap(), Some(ViewNote::Ok));
    }

    /// The VIEW is a required file: a log present with no VIEW is an error.
    #[test]
    fn a_missing_view_is_an_error_not_a_skip() {
        let t = transcript::wrap_lines("{\"a\":1}\n{\"b\":2}\n", SRC, SID);
        let d = repo_with(&[(meta::LOG_FILE, &t)]);
        assert_eq!(check_view(d.path()).unwrap(), Some(ViewNote::MissingView));
        // The counter-case is pinned too: a repo without even a log has no view to compare
        // against, which is not an error.
        let empty = repo_with(&[]);
        assert_eq!(check_view(empty.path()).unwrap(), None);
    }

    #[test]
    fn corrupt_storage_is_reported_instead_of_disappearing_from_doctor() {
        let valid = transcript::wrap_lines("{\"a\":1}\n", SRC, SID);
        let d = repo_with(&[
            (meta::LOG_FILE, "{not-an-envelope}\n"),
            (meta::VIEW_FILE, &valid),
        ]);
        let error = check_view(d.path()).unwrap_err();
        assert!(error.to_string().contains("LOG"), "{error:#}");
        assert!(super::committed_content("{not-an-envelope}\n").is_err());
    }

    // ── Old-layout detection (what the aggregate warning rests on) ──

    /// Both generations of old layout are recognized: a `sessions/` directory still present, or
    /// the session files spread across the repo root. There is no migration code, so recognizing
    /// them is the whole job — doctor reports, the user starts over.
    #[test]
    fn pre_session_dir_repos_are_detected_as_old_layout() {
        let with_sessions = repo_with(&[("sessions/codex/AB.jsonl", "{}\n")]);
        assert!(
            is_old_layout(with_sessions.path()),
            "a surviving sessions/ directory is the old layout"
        );

        let root_snapshot = repo_with(&[(
            "snapshot.json",
            &format!("{{\"session\":\"{SID}\",\"runtime\":\"codex\",\"cwd\":\"/r\"}}\n"),
        )]);
        assert!(
            is_old_layout(root_snapshot.path()),
            "a snapshot.json at the repo root is an old layout"
        );

        let root_transcript = repo_with(&[("transcript.jsonl", "{}\n")]);
        assert!(is_old_layout(root_transcript.path()));

        // Neither the current layout nor an empty repo with no commits is one.
        let new_layout = repo_with(&[(
            meta::FILE,
            &format!(
                "{{\"line\":\"session\",\"session\":\"{SID}\",\"runtime\":\"codex\",\"cwd\":\"/r\"}}\n"
            ),
        )]);
        assert!(!is_old_layout(new_layout.path()));
        let bare = repo_with(&[]);
        assert!(!is_old_layout(bare.path()));
    }
}
