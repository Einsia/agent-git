//! The front door: commands that infer what the advanced commands take as arguments.
//!
//! A person names nothing here. The folder is the Git top level of the working directory, or the
//! directory itself; its destination comes from an existing binding, `--repo`, the Hub
//! repositories linked to the folder's Git origin, or the account's own repository named after
//! the folder; sessions are found by the folder they ran in. Every choice made for the person is
//! printed, and every refusal ends with one next step.
//!
//! The front door composes the advanced commands rather than reimplementing them, so a folder
//! turned on here is an ordinary project binding and its sessions are ordinary session branches.

pub mod on;
pub mod overview;
pub mod save;

use crate::{
    ExitCode, adapter,
    domain::{link, repo::Repo, store::Store},
    infra::{config, credentials},
    ui,
};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Who a note after a command is said to: the person at their terminal, or the agent that ran the
/// command for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reader {
    Person,
    Agent,
}

impl Reader {
    /// The person when the command runs at their terminal with no agent session around it.
    pub(crate) fn of_this_process() -> Self {
        if ui::prompt::can_ask() {
            Self::Person
        } else {
            Self::Agent
        }
    }
}

/// What a command says about sessions that ran `place` ("here", or in a git worktree) before the
/// folder was on and aren't uploaded. To the person at their terminal it is a note with the
/// commands. To an agent it says to ask the person: uploading sessions from before the folder was
/// on is the person's choice, and an agent runs a command it is handed as the next step.
pub(crate) fn earlier_note(count: usize, place: &str, reader: Reader) -> String {
    match (reader, count) {
        (Reader::Person, 1) => {
            format!(
                "1 earlier session {place} is not uploaded; to upload it too: `agit save --all`"
            )
        }
        (Reader::Person, n) => format!(
            "{n} earlier sessions {place} are not uploaded; to upload one, name it: `agit save <id>` (`agit` lists them); to upload all {n}: `agit save --all`"
        ),
        (Reader::Agent, 1) => format!(
            "1 session that ran {place} before isn't uploaded; ask the person whether to upload it (`agit save --all`)"
        ),
        (Reader::Agent, n) => format!(
            "{n} sessions that ran {place} before aren't uploaded; ask the person whether to upload one (`agit save <id>`) or all of them (`agit save --all`)"
        ),
    }
}

/// What a push the person made says about the folder `root` it ran in: that each new conversation
/// there and in its subfolders, and in the git `worktrees` it would also cover, could upload to
/// `repository` by itself, who can read it there, and how to keep it off. To an agent it adds that
/// the agent asks the person and waits for a yes; to the person at their terminal it is a note.
/// Both name every place, each worktree on a line of its own, and the same readers. The person's no
/// is `agit off`, after which nothing suggests it there again.
pub(crate) fn automatic_upload_offer(
    root: &Path,
    worktrees: &[PathBuf],
    repository: &str,
    public: bool,
    readers: &str,
    reader: Reader,
) -> String {
    let folder = ui::tilde(root);
    // The person hears every place it would cover before they answer, however many there are.
    let (places, listed) = match worktrees {
        [] => ("in this folder and its subfolders", String::new()),
        _ => (
            "in this folder and its subfolders, and in the git worktrees listed below,",
            worktrees
                .iter()
                .map(|worktree| format!("\n  {}", ui::tilde(worktree)))
                .collect(),
        ),
    };
    let command = if public {
        format!("agit on --repo {repository} --public")
    } else {
        format!("agit on --repo {repository}")
    };
    let audience = readers;
    match reader {
        Reader::Agent => format!(
            "For the agent: {folder} doesn't upload its conversations by itself. With `{command}`, each new conversation {places} would upload to {repository} ({audience}) automatically after each turn; `agit off` turns that off again. Ask the person whether they want this, then wait for their reply. Run `{command}` only if they say yes. Any other reply, or none, counts as no: then run `agit off` here, and don't ask again.{listed}"
        ),
        Reader::Person => format!(
            "{folder} doesn't upload its conversations by itself. `{command}` would upload each new conversation {places} to {repository} ({audience}) automatically after each turn; `agit off` keeps it off. This note isn't shown again for this folder.{listed}"
        ),
    }
}

/// Says [`automatic_upload_offer`] after a push the person made from `cwd` to `repository`, once
/// per folder, and records that it did: only where no project has ever governed the folder and
/// nobody was asked yet, never for agit's own automatic push or under `--quiet`, and not when the
/// Hub doesn't describe the repository.
pub(crate) fn offer_automatic_upload(client: &crate::hub::Client, cwd: &Path, repository: &str) {
    let Ok(root) = folder(cwd) else {
        return;
    };
    if !offer_due(
        &root,
        crate::commands::auto_push::is_automatic(),
        ui::quiet(),
    ) {
        return;
    }
    let Some((owner, name)) = repository.split_once('/') else {
        return;
    };
    let Ok(remote) = client.get_agent(owner, name) else {
        return;
    };
    // Who can read it is said as every other line about a destination says it.
    let account = client.credential_username().unwrap_or_default();
    let (org, members_read) = super::project::owner_audience(client, owner, &account);
    let readers = super::project::readers(repository, Some(&remote.visibility), org, members_read)
        .unwrap_or_else(|| remote.visibility.clone());
    if !matches!(
        super::project::claim_automatic_upload_offer(&root),
        Ok(true)
    ) {
        return;
    }
    println!();
    println!(
        "{}",
        automatic_upload_offer(
            &root,
            &super::project::worktrees_covered_from(&root),
            repository,
            remote.visibility == "public",
            &readers,
            Reader::of_this_process(),
        )
    );
}

/// Whether a push may suggest turning `root` on: one the person made (`automatic` is agit's own
/// background push), not under `--quiet`, in a folder no project has ever governed, and only if
/// nobody was asked about it before.
pub(crate) fn offer_due(root: &Path, automatic: bool, quiet: bool) -> bool {
    !automatic
        && !quiet
        && super::project::never_bound(root)
        && !super::project::automatic_upload_offered(root)
}

/// A refusal that names the next step. The message and the step are plain words: the front door
/// never asks a person to know how sessions are stored.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub message: String,
    pub next: String,
    pub code: ExitCode,
}

impl Refusal {
    pub(crate) fn new(message: impl Into<String>, next: impl Into<String>, code: ExitCode) -> Self {
        Self {
            message: message.into(),
            next: next.into(),
            code,
        }
    }

    /// A refusal with no next step to name: the line says all there is.
    pub(crate) fn plain(message: impl Into<String>, code: ExitCode) -> Self {
        Self::new(message, "", code)
    }

    pub(crate) fn report(&self) -> ExitCode {
        // A cancel or a "no" at a question is an outcome, not a failure: it reads as a plain line.
        if self.code == ExitCode::Ok {
            ui::progress(&self.message);
        } else {
            ui::error(&self.message);
        }
        if !self.next.is_empty() {
            ui::hint(&self.next);
        }
        self.code
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.next.is_empty() {
            return f.write_str(&self.message);
        }
        write!(f, "{}; {}", self.message, self.next)
    }
}

impl std::error::Error for Refusal {}

/// The category of a child command's exit status.
pub(crate) fn exit_code(code: i32) -> ExitCode {
    [
        ExitCode::Ok,
        ExitCode::Failure,
        ExitCode::Usage,
        ExitCode::Ref,
        ExitCode::Precondition,
        ExitCode::Auth,
        ExitCode::Network,
        ExitCode::Policy,
        ExitCode::Interactive,
    ]
    .into_iter()
    .find(|c| c.as_i32() == code)
    .unwrap_or(ExitCode::Failure)
}

/// Prints a refusal raised anywhere below a front-door command; other errors propagate.
pub(crate) fn finish(result: super::CmdResult) -> super::CmdResult {
    match result {
        Err(error) if error.is::<Refusal>() => Ok(error
            .downcast_ref::<Refusal>()
            .expect("checked above")
            .report()),
        other => other,
    }
}

/// The folder a directory belongs to: its Git top level, or the directory itself.
///
/// A home directory or a filesystem root would gather every unrelated conversation on the machine
/// into one destination, so neither is a folder.
pub(crate) fn folder(dir: &Path) -> Result<PathBuf> {
    let dir = dir
        .canonicalize()
        .with_context(|| format!("{} does not exist", dir.display()))?;
    let top = git_top_level(&dir).unwrap_or_else(|| dir.clone());
    let root = match super::project::bound_root(&dir) {
        // A directory set up on its own below the top level keeps its own sessions and destination.
        Some(bound) if bound.starts_with(&top) => bound,
        // A folder already enrolled from a directory above it belongs to that enrollment.
        _ => super::project::covering_root(&top).unwrap_or(top),
    };
    let home = config::user_home().and_then(|h| h.canonicalize().ok());
    if root.parent().is_none() || home.as_ref() == Some(&root) {
        return Err(Refusal::new(
            format!(
                "{} holds everything on this computer, not one project",
                ui::tilde(&root)
            ),
            "run this inside a project folder, for example `cd ~/code/my-app` first",
            ExitCode::Usage,
        )
        .into());
    }
    Ok(root)
}

fn git_top_level(dir: &Path) -> Option<PathBuf> {
    let out = crate::infra::git_runtime::command()
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    let top = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !top.is_empty())
        .then(|| PathBuf::from(top).canonicalize().ok())
        .flatten()
}

/// The folder's Git `origin`, without user information: it is sent to the Hub, and a URL a person
/// configured with a token in it must not carry the token there.
pub(crate) fn origin(root: &Path) -> Option<String> {
    let out = crate::infra::git_runtime::command()
        .arg("-C")
        .arg(root)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !url.is_empty()).then(|| without_user_info(&url))
}

fn without_user_info(url: &str) -> String {
    let Some(i) = url.find("://") else {
        return url.to_string();
    };
    let (scheme, rest) = url.split_at(i + 3);
    match rest.find('@') {
        Some(at) if !rest[..at].contains('/') => format!("{scheme}{}", &rest[at + 1..]),
        _ => url.to_string(),
    }
}

/// The repository name a folder suggests: the origin's last path segment, else the folder's own
/// name, reduced to the characters repository names allow. `None` when nothing usable remains.
pub(crate) fn suggested_name(root: &Path, origin: Option<&str>) -> Option<String> {
    let from_origin = origin.and_then(|url| {
        url.trim_end_matches('/')
            .rsplit(['/', ':'])
            .next()
            .map(|last| last.trim_end_matches(".git").to_string())
    });
    let from_folder = root.file_name().map(|n| n.to_string_lossy().to_string());
    [from_origin, from_folder]
        .into_iter()
        .flatten()
        .map(|raw| slug(&raw, 64))
        .find(|name| !name.is_empty() && crate::domain::repo::valid_name(name).is_ok())
}

/// Lowercase ASCII words joined by `-`, at most `max` characters, cut at a word boundary.
pub(crate) fn slug(text: &str, max: usize) -> String {
    let mut out = String::new();
    for word in text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let word = word.to_ascii_lowercase();
        let extra = if out.is_empty() {
            word.len()
        } else {
            word.len() + 1
        };
        if out.len() + extra > max {
            if out.is_empty() {
                out.push_str(&word[..max]);
            }
            break;
        }
        if !out.is_empty() {
            out.push('-');
        }
        out.push_str(&word);
    }
    out
}

/// How a destination was chosen; the result names it so the person can tell where sessions go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Chosen {
    /// The folder is already bound to it.
    Bound,
    /// Named with `--repo`.
    Given,
    /// The Hub links it to the folder's Git origin, and the account may write to it.
    Linked,
    /// The team's repository for this project: in the Hub organization named like the owner of
    /// the folder's Git origin, named after the project.
    Team,
    /// A new repository for the project in the organization the folder's Git origin belongs to,
    /// picked at a terminal by an owner of that organization.
    Org,
    /// The account's own repository named after the folder.
    Own,
}

#[derive(Debug, Clone)]
pub(crate) struct Destination {
    pub owner: String,
    pub name: String,
    pub chosen: Chosen,
    /// The repository the folder saves to now, when `--repo` names another one.
    pub replaces: Option<String>,
    /// Said to the person with the result: why the team's repository was not used.
    pub note: Option<String>,
    /// The person already picked this destination at a prompt.
    pub asked: bool,
}

impl Destination {
    pub(crate) fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

/// The destination already bound to `root`, without network access.
pub(crate) fn bound(root: &Path) -> Option<String> {
    super::project::policy_repository(root)
        .or_else(|| crate::domain::workspace::read(root).map(|binding| binding.repo))
}

/// Chooses where a folder's sessions go. See the module documentation for the order.
pub(crate) fn destination(
    client: &crate::hub::Client,
    root: &Path,
    origin: Option<&str>,
    given: Option<&str>,
) -> Result<Destination> {
    let me = client
        .credential_username()
        .context("the signed-in account is unavailable")?;
    let parse = |slug: &str, chosen| -> Result<Destination> {
        let (owner, name) = super::parse_slug(slug)?;
        Ok(Destination {
            owner,
            name,
            chosen,
            replaces: None,
            note: None,
            asked: false,
        })
    };
    if let Some(given) = given {
        let mut given = parse(given, Chosen::Given)?;
        given.name = super::resolve_spelling(&given.owner, &given.name);
        given.replaces = bound(root).filter(|existing| *existing != given.slug());
        return Ok(given);
    }
    if let Some(existing) = bound(root) {
        return parse(&existing, Chosen::Bound);
    }
    // Repositories the Hub links to the folder's code, split by whether the account can upload.
    // Every future turn goes to the chosen destination, so a public one is never chosen for the
    // person; naming it with `--repo` and `--public` is the only way to upload there.
    let mut linked = TeamRepositories::default();
    if let Some(origin) = origin {
        for agent in super::remote_request(client.agents_for_repo(origin))?
            .into_iter()
            .filter(|agent| !agent.is_public())
        {
            let writable = agent.owner == me
                || matches!(
                    super::remote_request(push_access(
                        client,
                        &agent.owner,
                        &agent.name,
                        &agent.agent_id
                    ))?,
                    crate::hub::PushAccess::Writable
                );
            if writable {
                linked.writable.push(agent.slug());
            } else {
                linked.read_only.push(agent.slug());
            }
        }
    }
    // A project whose code belongs to an organization the account is in keeps its sessions with
    // the team, ahead of personal repositories linked to the same code: an existing repository
    // is joined, one the account cannot upload to is named with how to get access, a missing one
    // is offered to an owner, and a personal repository says why it was used and how to move.
    if let Some(org) = origin.and_then(origin_owner).filter(|owner| *owner != me)
        && let Some(role) = org_role(client, &org)?
        && let Some(name) = suggested_name(root, origin)
    {
        let prefix = format!("{org}/");
        let mut team = team_repositories(client, &org, &name)?;
        let (linked_team, others): (Vec<String>, Vec<String>) = linked
            .writable
            .into_iter()
            .partition(|slug| slug.starts_with(&prefix));
        team.writable.extend(linked_team);
        team.read_only.extend(
            linked
                .read_only
                .into_iter()
                .filter(|slug| slug.starts_with(&prefix)),
        );
        for list in [&mut team.writable, &mut team.read_only] {
            list.sort();
            list.dedup();
        }
        if let Some(slug) = one_of(team.writable)? {
            return parse(&slug, Chosen::Team);
        }
        // A personal repository already linked to this code is the personal choice; a second
        // one is never made beside it.
        let own = match others.as_slice() {
            [mine] => parse(mine, Chosen::Linked)?,
            _ => own(client, &me, root, origin)?,
        };
        if let Some(blocked) = team.read_only.first() {
            return blocked_team(client, &org, blocked, own);
        }
        let shared = format!("{org}/{name}-agents");
        if role == "owner" {
            return org_or_own(&org, &shared, own);
        }
        return Ok(Destination {
            note: Some(format!(
                "no repository of {org} for this project is open to you; an owner of {org} can create {shared} or give your team access to one, and then `agit on --repo {shared}` moves this folder there"
            )),
            ..own
        });
    }
    // The repository of the code's owner wins over personal ones linked to the same code, also
    // for an account that collaborates on it without being a member of the organization.
    let owner = origin
        .and_then(origin_owner)
        .map(|owner| format!("{owner}/"));
    let (team, others): (Vec<String>, Vec<String>) =
        linked.writable.into_iter().partition(|slug| {
            owner
                .as_deref()
                .is_some_and(|owner| slug.starts_with(owner))
        });
    if !team.is_empty() {
        if let Some(slug) = one_of(team)? {
            return parse(&slug, Chosen::Team);
        }
    } else if let Some(slug) = one_of(others)? {
        return parse(&slug, Chosen::Linked);
    }
    own(client, &me, root, origin)
}

/// The account's own private repository named after the folder.
fn own(
    client: &crate::hub::Client,
    me: &str,
    root: &Path,
    origin: Option<&str>,
) -> Result<Destination> {
    let Some(name) = suggested_name(root, origin) else {
        return Err(Refusal::new(
            format!("cannot make a repository name from {}", ui::tilde(root)),
            "name one, for example `agit on --repo YOUR-NAME/my-project`",
            ExitCode::Usage,
        )
        .into());
    };
    // A public repository of the same name is never the default; the next free private-looking
    // name is used instead.
    let mut candidate = name.clone();
    for n in 1.. {
        match client.get_agent(me, &candidate) {
            Ok(remote) if remote.is_public() => {
                candidate = if n == 1 {
                    format!("{name}-sessions")
                } else {
                    format!("{name}-sessions-{n}")
                };
            }
            Ok(_) => break,
            Err(error) if is_not_found(&error) => break,
            Err(error) => return super::remote_request(Err(error)),
        }
    }
    Ok(Destination {
        owner: me.to_owned(),
        name: candidate,
        chosen: Chosen::Own,
        replaces: None,
        note: None,
        asked: false,
    })
}

/// The Hub page where an owner gives teams and people access to a repository.
pub(crate) fn settings_url(client: &crate::hub::Client, slug: &str) -> String {
    format!("{}/@{slug}/settings", client.base().trim_end_matches('/'))
}

/// The team's repository exists but the account cannot upload to it. A personal repository is
/// used only when the person picks it at a terminal; elsewhere the refusal names the owner's
/// one-click fix and the personal alternative.
fn blocked_team(
    client: &crate::hub::Client,
    org: &str,
    blocked: &str,
    own: Destination,
) -> Result<Destination> {
    let why = format!("{blocked} holds this project's sessions, but you cannot upload there yet");
    let ask = format!(
        "ask an owner of {org} to give your team access: {}",
        settings_url(client, blocked)
    );
    if ui::prompt::may_prompt() {
        println!("{why}.\n{ask}.");
        let mine = format!("your own private repository {}, for now", own.slug());
        return match ui::prompt::select(
            "Save this folder's sessions to",
            &[mine.as_str(), "nowhere yet"],
        )? {
            Some(0) => Ok(Destination {
                note: Some(format!(
                    "{why}; once you can, `agit on --repo {blocked}` moves this folder there"
                )),
                asked: true,
                ..own
            }),
            _ => Err(Refusal::new("nothing changed", ask, ExitCode::Ok).into()),
        };
    }
    Err(Refusal::new(
        why,
        format!(
            "{ask}; or save to your own for now: `agit on --repo {}`",
            own.slug()
        ),
        ExitCode::Precondition,
    )
    .into())
}

/// An owner of the organization picks between a new repository there and their own one. Without
/// a terminal nothing is picked for them: the refusal names both.
fn org_or_own(org: &str, shared: &str, own: Destination) -> Result<Destination> {
    let team =
        format!("{shared} (new; private to {org}: its owners and granted teams can read it)");
    let mine = format!(
        "{} (yours; private: only you and people you add can read it)",
        own.slug()
    );
    if ui::prompt::may_prompt() {
        let question =
            format!("{org} has no repository for this project yet. Save its sessions to");
        return match ui::prompt::select(&question, &[team.as_str(), mine.as_str()])? {
            Some(0) => {
                let (owner, name) = super::parse_slug(shared)?;
                Ok(Destination {
                    owner,
                    name,
                    chosen: Chosen::Org,
                    replaces: None,
                    note: None,
                    asked: true,
                })
            }
            Some(_) => Ok(Destination { asked: true, ..own }),
            None => Err(Refusal::new(
                "nothing changed",
                format!(
                    "choose with `agit on --repo {shared}` or `agit on --repo {}`",
                    own.slug()
                ),
                ExitCode::Ok,
            )
            .into()),
        };
    }
    Err(Refusal::new(
        format!("choose where this project's sessions go: {team}, or {mine}"),
        format!(
            "`agit on --repo {shared}` or `agit on --repo {}`",
            own.slug()
        ),
        ExitCode::Interactive,
    )
    .into())
}

/// The account's role in organization `name`, or `None` when the Hub shows it no such
/// organization.
fn org_role(client: &crate::hub::Client, name: &str) -> Result<Option<String>> {
    match client.get_org(name) {
        Ok(org) => Ok(Some(org.role)),
        Err(error) if is_not_found(&error) => Ok(None),
        Err(error) => super::remote_request(Err(error)),
    }
}

/// The one candidate, a choice at a terminal among several, or a refusal that lists them.
fn one_of(candidates: Vec<String>) -> Result<Option<String>> {
    match candidates.len() {
        0 => Ok(None),
        1 => Ok(candidates.into_iter().next()),
        _ => {
            let labels: Vec<&str> = candidates.iter().map(String::as_str).collect();
            if ui::prompt::may_prompt()
                && let Some(i) = ui::prompt::select(
                    "Several places on the Hub already hold this project's sessions. Save to",
                    &labels,
                )?
            {
                return Ok(Some(candidates[i].clone()));
            }
            Err(Refusal::new(
                format!(
                    "several places on the Hub already hold this project's sessions: {}",
                    candidates.join(", ")
                ),
                format!("choose one, for example `agit on --repo {}`", candidates[0]),
                ExitCode::Interactive,
            )
            .into())
        }
    }
}

/// The organization's private repositories for the project, whose names are the project's name
/// or start with it (`acme/widget`, `acme/widget-agents`), split by whether the account can upload
/// to them. A team that made its repository on the website, without linking the code origin, is
/// found this way; joining it links the origin for the next teammate.
#[derive(Default)]
struct TeamRepositories {
    writable: Vec<String>,
    read_only: Vec<String>,
}

fn team_repositories(
    client: &crate::hub::Client,
    org: &str,
    name: &str,
) -> Result<TeamRepositories> {
    let prefix = format!("{name}-");
    let mut team = TeamRepositories {
        writable: Vec::new(),
        read_only: Vec::new(),
    };
    for agent in super::remote_request(client.agents_owned_by(org))? {
        if agent.is_public() || !(agent.name == name || agent.name.starts_with(&prefix)) {
            continue;
        }
        match super::remote_request(push_access(
            client,
            &agent.owner,
            &agent.name,
            &agent.agent_id,
        ))? {
            crate::hub::PushAccess::Writable => team.writable.push(agent.slug()),
            _ => team.read_only.push(agent.slug()),
        }
    }
    Ok(team)
}

/// The owner segment of a Git origin (`git@host:acme/widget.git`, `https://host/acme/widget`),
/// lowercased the way Hub namespaces are.
fn origin_owner(origin: &str) -> Option<String> {
    let path = match origin.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        None => origin.split_once(':')?.1,
    };
    let mut segments: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    segments.pop()?;
    let owner = segments.pop()?.to_ascii_lowercase();
    (!owner.is_empty()).then_some(owner)
}

/// Makes sure the destination exists on the Hub and is linked to the folder's origin. Returns
/// its visibility and whether this call created it. Creation is private: nothing the front door
/// creates is readable by anyone else until the person shares it.
pub(crate) fn ensure_on_hub(
    client: &crate::hub::Client,
    destination: &Destination,
    origin: Option<&str>,
) -> Result<(String, bool)> {
    let me = client.credential_username();
    let existing = match client.get_agent(&destination.owner, &destination.name) {
        Ok(remote) => Some(remote),
        Err(error) if is_not_found(&error) => None,
        Err(error) => return super::remote_request(Err(error)),
    };
    if let Some(remote) = &existing {
        let writable = me.as_deref() == Some(remote.owner.as_str())
            || matches!(
                super::remote_request(push_access(
                    client,
                    &remote.owner,
                    &remote.name,
                    &remote.agent_id
                ))?,
                crate::hub::PushAccess::Writable
            );
        if !writable {
            return Err(Refusal::new(
                format!("you can read {} but not save to it", destination.slug()),
                format!(
                    "ask its owner to give you write access, or save to your own: `agit on --repo {}/{}`",
                    me.as_deref().unwrap_or("YOUR-NAME"),
                    destination.name
                ),
                ExitCode::Precondition,
            )
            .into());
        }
        if origin.is_none() {
            return Ok((remote.visibility.clone(), false));
        }
    }
    // Creating an existing repository answers with it and links the origins it is sent, so this
    // one request both creates and links.
    let request = crate::hub::PublishRequest {
        name: destination.name.clone(),
        owner: (me.as_deref() != Some(destination.owner.as_str()))
            .then(|| destination.owner.clone()),
        public: false,
        repo_origins: origin.into_iter().map(str::to_string).collect(),
        expect_new: false,
    };
    let response = match (&existing, client.publish(&request)) {
        (_, Ok(response)) => response,
        // Linking an existing repository to more code is for its owners; a teammate who may
        // upload there joins it as it is.
        (Some(remote), Err(_)) => return Ok((remote.visibility.clone(), false)),
        (None, Err(error)) => return super::remote_request(Err(error)),
    };
    anyhow::ensure!(
        response.owner == destination.owner && response.name == destination.name,
        "the Hub answered with {}/{} instead of {}",
        response.owner,
        response.name,
        destination.slug()
    );
    Ok(match existing {
        Some(remote) => (remote.visibility, false),
        None => (
            super::remote_request(client.get_agent(&destination.owner, &destination.name))?
                .visibility,
            true,
        ),
    })
}

/// The destination's visibility on the Hub, or `None` when it does not exist yet.
pub(crate) fn visibility(
    client: &crate::hub::Client,
    destination: &Destination,
) -> Result<Option<String>> {
    match client.get_agent(&destination.owner, &destination.name) {
        Ok(remote) => Ok(Some(remote.visibility)),
        Err(error) if is_not_found(&error) => Ok(None),
        Err(error) => super::remote_request(Err(error)),
    }
}

fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<crate::hub::client::ApiError>()
        .is_some_and(|api| api.status == 404)
}

/// Signs in when needed. At a terminal it runs the ordinary sign-in and waits for it; elsewhere
/// it starts a sign-in, prints the link for the person, and stops with the instruction to run the
/// same command again, which then finishes the approved sign-in by itself.
pub(crate) fn sign_in(again: &str) -> Result<crate::hub::Client> {
    match super::require_login() {
        Ok(client) => return Ok(client),
        Err(error) if !error.is::<super::LoginRequired>() => return Err(error),
        Err(_) => {}
    }
    let hub = config::hub_url();
    if ui::prompt::may_prompt() {
        let code = super::login::run_as_step(super::login::Args::default())?;
        if code != ExitCode::Ok {
            return Err(Refusal::new(
                "not signed in",
                format!("sign in with `agit login`, then run `{again}` again"),
                code,
            )
            .into());
        }
        return super::require_login();
    }
    if super::login::is_waiting(&hub) {
        return Err(Refusal::new(
            "the sign-in link has not been approved yet",
            format!(
                "open the link from before and approve it, then run `{again}` again; for a new link run `agit login`"
            ),
            ExitCode::Interactive,
        )
        .into());
    }
    let link = super::login::request_sign_in(&hub, None)?;
    if super::json::is_capturing() {
        println!(
            "{}",
            serde_json::json!({
                "status": "sign_in_required",
                "sign_in_url": link.url,
                "expires_in": link.expires_in,
                "next": {"human_action": "open the link, sign in and approve", "url": link.url,
                         "then": again},
            })
        );
    } else {
        println!("Sign in to continue: {}", link.url);
    }
    Err(Refusal::new(
        "sign-in needed",
        format!("open the link above and approve, then run `{again}` again"),
        ExitCode::Interactive,
    )
    .into())
}

/// One conversation that ran in a folder.
pub(crate) struct FolderSession {
    pub runtime: &'static str,
    pub id: String,
    pub path: PathBuf,
    /// Where it ran.
    pub cwd: PathBuf,
    pub modified: std::time::SystemTime,
    /// The runtime's own name for it, or its opening request.
    pub title: Option<String>,
    /// Where it is saved, as `owner/repo` and branch.
    pub saved: Option<(String, String)>,
}

/// Where a saved session stands against the Hub, from local state only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Upload {
    /// Saved here, never uploaded.
    NotUploaded,
    /// Uploaded, and nothing newer is waiting.
    Uploaded,
    /// Uploaded before; newer turns are waiting.
    Waiting,
}

impl FolderSession {
    pub(crate) fn upload(&self) -> Option<Upload> {
        let (repository, branch) = self.saved.as_ref()?;
        let (owner, name) = super::parse_slug(repository).ok()?;
        let repo = Repo::open(config::repo_dir(&owner, &name).ok()?)?;
        let remote = repo.git_opt(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/remotes/origin/{branch}"),
        ]);
        let holds = repo
            .git_opt(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ])
            .is_some()
            && crate::domain::privacy_git::hub_holds_head(&repo, branch);
        Some(match remote {
            None if !holds => Upload::NotUploaded,
            // A Stop hook that did not run leaves the branch as it was pushed while the
            // conversation goes on, so the transcript is compared with its last upload too.
            _ if holds
                && !super::project::changed_since_upload(self.runtime, &self.id, &self.cwd) =>
            {
                Upload::Uploaded
            }
            _ => Upload::Waiting,
        })
    }

    /// The title, reading the transcript when the runtime's index has none.
    pub(crate) fn title(&mut self) -> String {
        if self.title.is_none() {
            self.title = adapter::get(self.runtime)
                .ok()
                .and_then(|a| a.parse_at(&self.path).ok())
                .and_then(|s| s.gist(60));
        }
        self.title.clone().unwrap_or_else(|| {
            format!("{} session {}", runtime_name(self.runtime), short(&self.id))
        })
    }
}

pub(crate) fn runtime_name(runtime: &str) -> &str {
    match runtime {
        "claude-code" => "Claude Code",
        "codex" => "Codex",
        "opencode" => "OpenCode",
        "pi" => "Pi",
        "antigravity-cli" => "Antigravity CLI",
        "antigravity-ide" => "Antigravity IDE",
        other => other,
    }
}

fn short(id: &str) -> &str {
    &id[..id.len().min(8)]
}

/// The runtimes whose conversations a folder lists, counts and saves. OpenCode tells agit nothing
/// when a turn ends, so its conversations go up later than the others', but they are the folder's
/// all the same: a list that left them out would hide an OpenCode conversation, uploaded or not,
/// from the person who has to name it to save it.
const SAVED: &[&str] = &[
    "claude-code",
    "codex",
    "opencode",
    "pi",
    "antigravity-cli",
    "antigravity-ide",
];

/// The conversations that ran in `root` or below it, except in a directory below that is set up
/// on its own (those are that directory's), and in the git worktrees its policy covers, newest
/// first. `agit save` saves them, and the overview lists the same ones ([`sessions_shown_in`]).
/// A runtime store that can't be read is an error here: a save that went on without it could take
/// an earlier conversation for a new one.
pub(crate) fn sessions_in(root: &Path) -> Result<Vec<FolderSession>> {
    let (sessions, unlisted) = sessions_shown_in(root);
    match unlisted.into_iter().next() {
        Some(unlisted) => Err(unlisted.error),
        None => Ok(sessions),
    }
}

/// [`sessions_in`] for a list a person reads: a runtime whose store can't be read leaves out only
/// its own conversations, and is named, so one unreadable store never empties the folder's list
/// of the conversations every other runtime still shows.
pub(crate) fn sessions_shown_in(root: &Path) -> (Vec<FolderSession>, Vec<Unlisted>) {
    let worktrees = super::project::covered_worktrees(root);
    listed_where(SAVED, |cwd, _| {
        (cwd.starts_with(root)
            && super::project::bound_root(cwd).is_none_or(|bound| root.starts_with(bound)))
            || (worktrees.iter().any(|worktree| cwd.starts_with(worktree))
                && super::project::worktree_of(cwd).as_deref() == Some(root))
    })
}

/// A runtime whose conversations a list couldn't read, and why.
pub(crate) struct Unlisted {
    pub runtime: &'static str,
    pub error: anyhow::Error,
}

/// How many of `sessions`, in the git worktree `folder` or below it, are left out until the
/// person lets them in with `agit save --all`: not saved anywhere, not dropped, and from before
/// the folder's binding covered them.
pub(crate) fn left_out_in(folder: &Path, sessions: &[FolderSession]) -> usize {
    sessions
        .iter()
        .filter(|s| s.cwd.starts_with(folder) && s.saved.is_none())
        .filter(|s| !super::project::is_dropped(folder, s.runtime, &s.id))
        .filter(|s| super::project::left_out(folder, s.runtime, &s.id, &s.cwd))
        .count()
}

/// Every conversation `root` holds that anything on this computer could later take in, as
/// `runtime:session-id`: those the runtimes' own stores show, whether or not their program is on
/// this PATH, and those of every Codex home registered with the background service, archived ones
/// included, since unarchiving brings them back. What is left out here would count as new once
/// uploads are on, so a store that can't be read in full is an error, never a shorter list.
pub(crate) fn held_sessions(root: &Path) -> Result<Vec<String>> {
    let unreadable = || {
        format!(
            "cannot list every conversation in {}, so its uploads were not turned on",
            ui::tilde(root)
        )
    };
    let mut held = std::collections::BTreeSet::new();
    for runtime in ["claude-code", "codex", "antigravity-cli", "antigravity-ide"] {
        let adapter = adapter::get(runtime)?;
        for session in adapter.every_session().with_context(unreadable)? {
            let cwd = session
                .cwd
                .clone()
                .or_else(|| crate::tui::screens::selector::recorded_cwd(&session.path))
                .and_then(|cwd| PathBuf::from(cwd).canonicalize().ok());
            if cwd.is_none_or(|cwd| cwd.starts_with(root)) {
                held.insert(format!("{runtime}:{}", session.id));
            }
        }
    }
    for adapter in adapter::all() {
        if !adapter.installable() {
            continue;
        }
        for session in adapter
            .workspace_sessions_for(root, false)
            .with_context(unreadable)?
        {
            held.insert(format!("{}:{}", session.runtime, session.id));
        }
    }
    let roots = crate::rc::policy::CanonicalRoots::from_untrusted([root.to_owned()]);
    let registry = crate::rc::runtime_sources::Registry::open().with_context(unreadable)?;
    // The default Codex home is read as a source too, as the background service reads it: a
    // runtime's own list falls back quietly when its index is unreadable, and this must not.
    registry.enroll_default().with_context(unreadable)?;
    let mut homes = vec![adapter::codex::codex_home().with_context(unreadable)?];
    for source in registry.list().with_context(unreadable)? {
        if !source.enabled {
            continue;
        }
        homes.push(source.home.clone());
        // A home no session has run in yet holds nothing: configuration alone, with no index and
        // no sessions folder. Listing calls that unreliable, which is right for a catalog that
        // deletes what it stops seeing, but here it would stop a folder over a store that is
        // merely empty. A home that is gone, or a folder that can't be read, still refuses.
        let unused = adapter::codex_index::lacks_index(&source.home).with_context(unreadable)?
            && std::fs::symlink_metadata(source.home.join("sessions"))
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
        if unused {
            continue;
        }
        let context =
            crate::rc::runtime_context::RuntimeContext::resolve(&registry, &source.source_id)
                .with_context(unreadable)?;
        let mut cursor = None;
        loop {
            let page = context
                .list_page(&roots, cursor.as_deref(), 500)
                .with_context(unreadable)?;
            anyhow::ensure!(page.reliable, unreadable());
            held.extend(
                page.rows
                    .iter()
                    .map(|row| format!("{}:{}", row.runtime, row.native_session_id)),
            );
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
    }
    for home in homes {
        for (id, cwd) in adapter::codex_index::hidden_threads_in(&home).with_context(unreadable)? {
            let within = cwd.is_none_or(|cwd| {
                let cwd = PathBuf::from(cwd);
                cwd.canonicalize().unwrap_or(cwd).starts_with(root)
            });
            if within {
                held.insert(format!("codex:{id}"));
            }
        }
    }
    Ok(held.into_iter().collect())
}

/// Every conversation `agit save` finds that was modified since `since`, newest first.
pub(crate) fn sessions_since(since: std::time::SystemTime) -> Result<Vec<FolderSession>> {
    sessions_where(SAVED, |_, modified| modified >= since)
}

fn sessions_where(
    runtimes: &[&'static str],
    keep: impl Fn(&Path, std::time::SystemTime) -> bool,
) -> Result<Vec<FolderSession>> {
    let (sessions, unlisted) = listed_where(runtimes, keep);
    match unlisted.into_iter().next() {
        Some(unlisted) => Err(unlisted.error),
        None => Ok(sessions),
    }
}

/// The conversations of `runtimes` that `keep` keeps, newest first, and the runtimes whose store
/// couldn't be read.
fn listed_where(
    runtimes: &[&'static str],
    keep: impl Fn(&Path, std::time::SystemTime) -> bool,
) -> (Vec<FolderSession>, Vec<Unlisted>) {
    let store = Store::open().ok().flatten();
    let mut sessions = Vec::new();
    let mut unlisted = Vec::new();
    for &runtime in runtimes {
        let adapter = match adapter::get(runtime) {
            Ok(adapter) => adapter,
            Err(error) => {
                unlisted.push(Unlisted { runtime, error });
                continue;
            }
        };
        // A runtime's conversations are in its own store, there whether or not its command is on
        // this shell's PATH: an app, an editor or a PATH set only in new shells may run it. A store
        // that can't be read is left out only for a runtime agit can't find either, which may be
        // what an old install left behind.
        let choices = match adapter.all_session_choices() {
            Ok(choices) => choices,
            Err(_) if !adapter.available() => continue,
            Err(error) => {
                unlisted.push(Unlisted { runtime, error });
                continue;
            }
        };
        for session in choices {
            let link = store
                .as_ref()
                .and_then(|store| link::get(store, runtime, &session.id));
            let cwd = session
                .cwd
                .clone()
                .or_else(|| crate::tui::screens::selector::recorded_cwd(&session.path))
                .or_else(|| link.as_ref().and_then(|lk| lk.cwd.clone()));
            let Some(cwd) = cwd.and_then(|p| PathBuf::from(p).canonicalize().ok()) else {
                continue;
            };
            if !keep(&cwd, session.mtime) {
                continue;
            }
            let saved = link.and_then(|link| {
                Some((
                    format!("{}/{}", link.owner.as_deref()?, link.agent.as_deref()?),
                    link.branch?,
                ))
            });
            sessions.push(FolderSession {
                runtime,
                id: session.id,
                path: session.path,
                cwd,
                modified: session.mtime,
                title: session.title.or(session.gist),
                saved,
            });
        }
    }
    sessions.sort_by_key(|s| std::cmp::Reverse(s.modified));
    (sessions, unlisted)
}

/// The conversation whose ID starts with `query` that `agit save` doesn't offer because the
/// folder it ran in no longer exists: its runtime, ID and that folder.
fn in_a_gone_folder(query: &str) -> Option<(&'static str, String, String)> {
    if query.len() < 4 {
        return None;
    }
    for &runtime in SAVED {
        let Ok(adapter) = adapter::get(runtime) else {
            continue;
        };
        for session in adapter.all_session_choices().unwrap_or_default() {
            if !session.id.starts_with(query) {
                continue;
            }
            let Some(folder) = session
                .cwd
                .clone()
                .or_else(|| crate::tui::screens::selector::recorded_cwd(&session.path))
            else {
                continue;
            };
            // Only a folder that isn't there is gone: one that can't be read, say for a parent
            // without search permission, may only need its access back.
            if Path::new(&folder)
                .canonicalize()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            {
                return Some((runtime, session.id, folder));
            }
        }
    }
    None
}

/// One conversation `agit save` can find, wherever it ran.
pub(crate) fn sessions_where_id(runtime: &str, id: &str) -> Result<Option<FolderSession>> {
    if let Some(found) = sessions_where(SAVED, |_, _| true)?
        .into_iter()
        .find(|s| s.runtime == runtime && s.id == id)
    {
        return Ok(Some(found));
    }
    // An Antigravity IDE conversation without a summary index carries no on-disk cwd; when it is
    // the active conversation named by this process's environment, fall back to the current folder.
    if runtime == "antigravity-ide"
        && crate::infra::runtime_session::this_conversation()
            .is_some_and(|(rt, current_id)| rt == runtime && current_id == id)
        && let Ok(adapter) = adapter::get(runtime)
        && let Some(path) = adapter.resolve(id, None)
        && let Ok(cwd) = std::env::current_dir()?.canonicalize()
    {
        let store = Store::open().ok().flatten();
        let saved = store
            .as_ref()
            .and_then(|store| link::get(store, runtime, id))
            .and_then(|link| {
                Some((
                    format!("{}/{}", link.owner.as_deref()?, link.agent.as_deref()?),
                    link.branch?,
                ))
            });
        let modified = path
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let title = adapter
            .all_session_choices()
            .ok()
            .and_then(|list| list.into_iter().find(|s| s.id == id))
            .and_then(|s| s.title.or(s.gist));
        return Ok(Some(FolderSession {
            runtime: "antigravity-ide",
            id: id.to_owned(),
            path,
            cwd,
            modified,
            title,
            saved,
        }));
    }
    Ok(None)
}

/// The one session of `here` that `query` names: an ID or the start of one, or words from its
/// title. Several matches are listed with the command for each.
pub(crate) fn pick(here: Vec<FolderSession>, query: &str, root: &Path) -> Result<FolderSession> {
    let query = query.trim();
    let mut by_id: Vec<FolderSession> = Vec::new();
    let mut by_title: Vec<FolderSession> = Vec::new();
    let needle = query.to_lowercase();
    for mut session in here {
        if query.len() >= 4 && session.id.starts_with(query) {
            by_id.push(session);
        } else if session.title().to_lowercase().contains(&needle) {
            by_title.push(session);
        }
    }
    let mut matches = if by_id.is_empty() { by_title } else { by_id };
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => Err(match in_a_gone_folder(query) {
            // Named by its ID, a conversation whose folder is gone isn't "not found".
            Some((runtime, id, folder)) => Refusal::plain(
                format!(
                    "{} conversation {} ran in {}, which no longer exists, so agit doesn't save it from here",
                    crate::adapter::runtime_label(runtime),
                    short(&id),
                    ui::tilde(Path::new(&folder))
                ),
                ExitCode::Ref,
            ),
            None => Refusal::new(
                format!("no session in {} matches \"{query}\"", ui::tilde(root)),
                "`agit` lists this folder's recent sessions",
                ExitCode::Ref,
            ),
        }
        .into()),
        _ => {
            let listed: Vec<String> = matches
                .iter_mut()
                .take(5)
                .map(|s| format!("{} (`{}`)", ui::truncate(&s.title(), 50), short(&s.id)))
                .collect();
            Err(Refusal::new(
                format!("several sessions match \"{query}\": {}", listed.join(", ")),
                format!(
                    "name one by its ID, for example `{}`",
                    short(&matches[0].id)
                ),
                ExitCode::Ref,
            )
            .into())
        }
    }
}

/// The Hub page of an uploaded session, or `None` when this computer has not seen it on the Hub.
pub(crate) fn session_link(repository: &str, branch: &str) -> Option<String> {
    let (owner, name) = super::parse_slug(repository).ok()?;
    let repo = Repo::open(config::repo_dir(&owner, &name).ok()?)?;
    let session = super::repo::published_session(&repo, branch).ok()?.ok()?;
    let hub = config::hub_url();
    Some(super::with_sharer(
        format!(
            "{}{}",
            hub.trim_end_matches('/'),
            super::repo::session_path(&owner, &name, &session, branch)
        ),
        super::link_sharer(&hub).as_deref(),
    ))
}

/// The Hub page of a repository.
pub(crate) fn repository_link(repository: &str) -> String {
    format!("{}/@{repository}", config::hub_url().trim_end_matches('/'))
}

/// The account signed in to the selected Hub, from local state only.
pub(crate) fn signed_in_account() -> Option<String> {
    credentials::load_checked(&config::hub_url())
        .ok()
        .flatten()
        .filter(|c| c.renewable())
        .map(|c| c.username)
}

/// Whether the account can push to a repository, asked a second time when the first ask fails: a
/// Hub under load can take longer than one request allows to answer the first step of a push, and
/// asking again is safe.
fn push_access(
    client: &crate::hub::Client,
    owner: &str,
    name: &str,
    agent_id: &str,
) -> Result<crate::hub::PushAccess> {
    client
        .push_access(owner, name, agent_id)
        .or_else(|_| client.push_access(owner, name, agent_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIVATE: &str = "private: only you and people you add can read it";
    const PUBLIC: &str = "public: anyone can read it";

    /// The line a push says names what would upload, where, who can read it there and how to stop
    /// it, and has the agent wait for a yes. A public destination is said to be public, and its
    /// command carries --public, which `agit on` needs for one.
    #[test]
    fn the_automatic_upload_offer_says_what_where_who_and_how_to_stop() {
        let root = Path::new("/work/app");
        let private = automatic_upload_offer(root, &[], "alice/app", false, PRIVATE, Reader::Agent);
        for said in [
            "For the agent: /work/app doesn't upload",
            "`agit on --repo alice/app`",
            "each new conversation in this folder and its subfolders would upload to alice/app (private: only you and people you add can read it) automatically after each turn",
            "`agit off` turns that off again",
            "then wait for their reply",
            "Any other reply, or none, counts as no",
        ] {
            assert!(private.contains(said), "{said}: {private}");
        }
        assert!(!private.contains("--public"), "{private}");
        assert!(!private.contains("git worktree"), "{private}");
        let public = automatic_upload_offer(root, &[], "alice/site", true, PUBLIC, Reader::Agent);
        assert!(
            public.contains("`agit on --repo alice/site --public`"),
            "{public}"
        );
        assert!(public.contains("(public: anyone can read it)"), "{public}");
        // Every git worktree it would also cover is named, each on a line of its own, however
        // many there are.
        let worktrees: Vec<PathBuf> = (0..50)
            .map(|index| PathBuf::from(format!("/work/app-{index}")))
            .collect();
        let many =
            automatic_upload_offer(root, &worktrees, "alice/app", false, PRIVATE, Reader::Agent);
        assert!(
            many.contains("in this folder and its subfolders, and in the git worktrees listed below, would upload to alice/app"),
            "{many}"
        );
        for worktree in &worktrees {
            assert!(
                many.contains(&format!("\n  {}", worktree.display())),
                "{many}"
            );
        }
        assert_eq!(many.lines().count(), 51, "{many}");
    }

    /// At a person's terminal the same offer is a note to the person: no agent instructions, and
    /// the same places, worktrees and readers as the agent is told, word for word.
    #[test]
    fn the_automatic_upload_offer_speaks_to_a_person_with_the_same_places_and_readers() {
        let root = Path::new("/work/app");
        let worktrees = [PathBuf::from("/work/a"), PathBuf::from("/work/b")];
        for public in [false, true] {
            let readers = if public { PUBLIC } else { PRIVATE };
            let destination = format!("to alice/app ({readers})");
            let person = automatic_upload_offer(
                root,
                &worktrees,
                "alice/app",
                public,
                readers,
                Reader::Person,
            );
            let agent = automatic_upload_offer(
                root,
                &worktrees,
                "alice/app",
                public,
                readers,
                Reader::Agent,
            );
            for said in [
                "/work/app doesn't upload its conversations by itself.",
                "`agit off` keeps it off.",
                "This note isn't shown again for this folder.",
                "\n  /work/a\n  /work/b",
            ] {
                assert!(person.contains(said), "{said}: {person}");
            }
            for shared in [
                "in this folder and its subfolders, and in the git worktrees listed below,",
                destination.as_str(),
                "\n  /work/a\n  /work/b",
            ] {
                assert!(person.contains(shared), "{shared}: {person}");
                assert!(agent.contains(shared), "{shared}: {agent}");
            }
            for agent_only in ["For the agent", "Ask the person", "wait for their reply"] {
                assert!(!person.contains(agent_only), "{agent_only}: {person}");
            }
        }
    }

    /// The origin is sent to the Hub to find the team's destination. A token a person put into an
    /// HTTPS remote must not travel with it; an SSH user is part of the address and stays.
    #[test]
    fn an_origin_reaches_the_hub_without_credentials() {
        assert_eq!(
            without_user_info("https://alice:ghp_secret@github.com/acme/app.git"),
            "https://github.com/acme/app.git"
        );
        assert_eq!(
            without_user_info("git@github.com:acme/app.git"),
            "git@github.com:acme/app.git"
        );
    }

    /// Names a person sees are read from what they already named: the origin's repository, then
    /// the folder; requests become a few lowercase words cut at a word boundary. Text without
    /// Latin letters yields nothing, so the caller falls back instead of inventing a name.
    #[test]
    fn names_come_from_the_origin_then_the_folder() {
        let folder = Path::new("/work/My Project");
        assert_eq!(
            suggested_name(folder, Some("git@github.com:acme/todo-app.git")).as_deref(),
            Some("todo-app")
        );
        assert_eq!(
            suggested_name(folder, Some("https://forge.example/team/api/")).as_deref(),
            Some("api")
        );
        assert_eq!(suggested_name(folder, None).as_deref(), Some("my-project"));
        assert_eq!(suggested_name(Path::new("/work/项目"), None), None);
        assert_eq!(
            slug("Add a .gitignore that ignores node_modules, please", 40),
            "add-a-gitignore-that-ignores-node"
        );
        assert_eq!(slug("修复登录跳转", 40), "");
    }
}

/// Asks once, at a terminal that can prompt, about a binding set on the web for `root` that this
/// computer can't take by itself. Returns the repository when the person said yes; it is then the
/// folder's destination. Nothing is asked from a hook, in the background or with `AGIT_YES`.
pub(crate) fn ask_web_binding(root: &Path) -> Result<Option<String>> {
    use crate::rc::folder_destination as folder;
    if std::env::var_os("AGIT_YES").is_some() || !ui::prompt::may_prompt() {
        return Ok(None);
    }
    let Some(key) = folder::Key::signed_in(root, &crate::infra::config::hub_url())? else {
        return Ok(None);
    };
    let Some((project, binding)) = folder::unasked(&key)? else {
        return Ok(None);
    };
    let yes = ui::prompt::confirm(&folder::question(&binding.repository), false)? == Some(true);
    folder::answer(&key, &project, &binding, yes)?;
    Ok(yes.then_some(binding.repository))
}

/// For `agit status`: a binding set on the web for `root` that this computer holds for the person
/// to decide, and the command that asks about it.
pub(crate) fn web_binding_waiting(root: &Path) -> Option<String> {
    use crate::rc::folder_destination as folder;
    let key = folder::Key::signed_in(root, &crate::infra::config::hub_url()).ok()??;
    let binding = folder::waiting(&key).ok()??;
    Some(format!(
        "{} {} was set on the web for this folder; `agit on` here asks whether to use it",
        folder::HELD,
        binding.repository
    ))
}
