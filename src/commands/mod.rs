//! Subcommand implementations.
//!
//! # One file per subcommand
//!
//! To find out how `agit push` works, open `commands/push.rs` and nothing else — argument
//! definitions, execution logic, output format and tests all live there. No jumping between a few
//! large files.
//!
//! Every file has the same structure:
//!
//! ```ignore
//! pub struct Args { ... }     // clap arguments
//! pub fn run(args) -> ...     // the single entry point
//! fn <private helper>         // serves this command only
//! mod tests                   // tests for this command
//! ```
//!
//! # What the command layer does not do
//!
//! No business logic (that is `domain/`), no reading environment variables directly (that is
//! `infra::config`), no hand-rolled terminal escapes (that is `ui/`). A command file over 200
//! lines usually means logic that belongs further down.

// Authentication
pub mod config;
pub mod login;
pub mod logout;
pub mod whoami;

// Repositories
pub mod clone;
pub mod init;
pub mod org;
pub mod repo;
pub mod run;

// Adoption and status
pub mod branch;
pub mod context;
pub mod echo;
pub mod fix;
pub mod front;
pub mod import;
pub mod json;
pub mod project;
pub mod status;
pub mod target;
pub mod upgrade;

// plumbing (the low-level git surgery fork/merge/seal share)
pub mod plumbing;
pub mod rc;
pub mod worktree;

// Recording
pub(crate) mod auto_push;
pub mod commit;
pub mod file;
pub mod memory;
pub(crate) mod settle_failures;
pub(crate) mod stop_requests;
pub mod tag;
pub(crate) mod upload_outcome;

// Inspection
pub mod activity;
pub mod diff;
pub mod log;
pub mod month;
pub mod show;
pub mod view;

// Forking and continuing
pub mod fork;
pub mod new;
pub mod resume;

// Merging
pub mod cherry_pick;
pub mod merge;
pub mod revert;

// Remote
pub mod fetch;
pub mod pull;
pub mod push;
pub mod remote;

// Discovery and sharing
pub mod pr;
pub mod privacy;
pub mod search;
pub mod share;

// Export and governance
pub mod doctor;
pub mod export;
/// runtime hook entry point (hidden).
pub mod hooks;
/// stdio MCP server (hidden).
pub mod mcp;
pub mod migration;
pub mod repair;
pub mod scan;
#[path = "secrets.rs"]
pub mod secret_vault;
pub mod setup;
pub mod skill;
pub(crate) mod skill_bundle;
pub mod team_skills;

use crate::domain::secrets;
use crate::{ExitCode, Result};

pub type CmdResult = Result<ExitCode>;

#[derive(Debug)]
struct RemoteRequest;

impl std::fmt::Display for RemoteRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote request failed")
    }
}

/// Only client I/O earns a network fallback; surrounding local validation retains its type.
pub(crate) fn remote_request<T>(result: Result<T>) -> Result<T> {
    result.map_err(|error| {
        if error.is::<crate::hub::client::RequestConfiguration>() {
            error
        } else {
            error.context(RemoteRequest)
        }
    })
}

/// Require sign-in, otherwise give an actionable next step.
///
/// Several commands need this precondition, so the wording lives in one place. Without
/// credentials it first claims a sign-in the human approved after `agit login` recorded it (see
/// [`with_approved_sign_in`]), so a login whose waiting process was stopped still signs in.
pub fn require_login() -> Result<crate::hub::Client> {
    let c = crate::hub::Client::from_env();
    if c.checked_access_token()?.is_some() {
        return Ok(c);
    }
    let c = with_approved_sign_in(c);
    if c.checked_access_token()?.is_some() {
        return Ok(c);
    }
    Err(anyhow::Error::new(LoginRequired::new(c.base())))
}

/// [`require_login`] for a command that promises to make no Hub request: it only reads the saved
/// credentials and the local sign-in record, and claims nothing.
pub fn require_saved_login() -> Result<crate::hub::Client> {
    let c = crate::hub::Client::from_env();
    if c.checked_access_token()?.is_some() {
        return Ok(c);
    }
    Err(anyhow::Error::new(LoginRequired::new(c.base())))
}

/// `client`, or, when it has no credentials, a client for the same Hub holding the credentials of
/// a sign-in the human approved after `agit login` recorded its request. The claim is one poll
/// that never waits for the human (see [`login::claim_recorded`]).
pub(crate) fn with_approved_sign_in(client: crate::hub::Client) -> crate::hub::Client {
    if client.has_token() {
        return client;
    }
    match login::claim_recorded(client.base()) {
        login::PendingSignIn::SignedIn => crate::hub::Client::for_stored_hub(client.base()),
        login::PendingSignIn::Waiting | login::PendingSignIn::Absent => client,
    }
}

#[derive(Debug)]
pub(crate) struct LoginRequired {
    pub(crate) hub: String,
    /// A sign-in request for the Hub waits for the human's approval, so the next step is to
    /// finish it rather than to start another one.
    pub(crate) pending: bool,
}

impl LoginRequired {
    /// The failure for a command that found no credentials for `hub`. It reads the local sign-in
    /// record only and claims nothing.
    pub(crate) fn new(hub: &str) -> Self {
        Self {
            hub: hub.to_owned(),
            pending: login::is_waiting(hub),
        }
    }

    /// The command that signs in. A waiting sign-in is finished, not replaced: a new login needs
    /// a new approval.
    pub(crate) fn fix(&self) -> Option<fix::FixCommand> {
        let mut args = vec!["login", "--hub", &self.hub];
        if self.pending {
            args.push("--complete");
        }
        fix::FixCommand::at_hub(&args, &self.hub, true)
    }
}

impl std::fmt::Display for LoginRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let next = if self.pending {
            login::complete_hint(&self.hub)
        } else {
            crate::ui::login_hint(&self.hub)
        };
        write!(f, "not logged in to {} yet.\n  {next}", self.hub)
    }
}

impl std::error::Error for LoginRequired {}

#[derive(Debug)]
pub(crate) struct InteractionRequired(pub String);

impl std::fmt::Display for InteractionRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InteractionRequired {}

/// The person answered a confirmation with no: nothing changed, and nothing failed. The command
/// ends with exit 0 and says so; the advice to pass `--yes` is only for a caller nobody could ask.
#[derive(Debug)]
pub struct Cancelled;

impl Cancelled {
    pub const MESSAGE: &'static str = "Cancelled; nothing changed.";
}

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(Self::MESSAGE)
    }
}

impl std::error::Error for Cancelled {}

/// A refusal whose next step is a command for someone at a terminal. The message is the reason
/// alone, so a caller that acts on `--json`'s `refusal` shows a sentence that tells nobody to type
/// anything; the terminal shows the hint under it.
#[derive(Debug)]
pub struct Hinted {
    pub message: String,
    pub hint: String,
}

impl std::fmt::Display for Hinted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Hinted {}

/// Typed failures preserve their category through context; authentication takes precedence.
pub fn terminal_error_code(error: &anyhow::Error, fallback: ExitCode) -> ExitCode {
    if error.chain().any(|cause| {
        cause.is::<LoginRequired>()
            || cause
                .downcast_ref::<crate::hub::client::ApiError>()
                .is_some_and(|api| api.status == 401)
    }) {
        ExitCode::Auth
    } else if crate::infra::local_state::find(error).is_some() {
        // Unwritable or held local state is a local precondition, even when it surfaced while a
        // Hub request was being prepared.
        ExitCode::Precondition
    } else if error.is::<crate::hub::client::RequestConfiguration>() {
        ExitCode::Usage
    } else if error.is::<RemoteRequest>()
        || error.chain().any(|cause| {
            cause
                .downcast_ref::<crate::hub::client::ApiError>()
                .is_some_and(|api| api.status == 503 && api.kind == "repository_unavailable")
        })
        || error.chain().any(|cause| {
            cause
                .downcast_ref::<crate::hub::git::AdvertisementUnread>()
                .is_some_and(|unread| unread.transient)
        })
    {
        // A Hub that didn't answer a read, however deep it surfaced, is a network failure: the
        // next try may get past it.
        ExitCode::Network
    } else if error.is::<Cancelled>() {
        ExitCode::Ok
    } else if error.is::<InteractionRequired>() {
        ExitCode::Interactive
    } else if crate::domain::refs::is_not_found(error) || error.is::<target::MissingLocalRepo>() {
        ExitCode::Ref
    } else if error.is::<crate::domain::refs::Ambiguous>() {
        if crate::ui::prompt::can_ask() {
            ExitCode::Ref
        } else {
            ExitCode::Interactive
        }
    } else if error.is::<crate::InputValidation>() {
        ExitCode::Usage
    } else {
        fallback
    }
}

/// Render diagnostics without exposing a transparent input classification twice.
pub fn terminal_error_message(error: &anyhow::Error) -> String {
    crate::input_diagnostic(error)
}

/// Parse the `<owner>/<name>` form. Owners are lowercase on the hub, so an owner typed in any
/// case names that one; the name keeps the spelling it was typed in until the hub answers with
/// the one it stores.
pub fn parse_slug(s: &str) -> Result<(String, String)> {
    let s = s.trim();
    match s.split_once('/') {
        Some((o, n)) if !o.is_empty() && !n.is_empty() && !n.contains('/') => {
            Ok((o.to_ascii_lowercase(), n.to_string()))
        }
        _ => anyhow::bail!("use the <owner>/<agent> form, e.g. einsia/payments (got: {s})"),
    }
}

/// `name` as the local checkout of `owner/name` spells it, without asking the hub: the checkout
/// named exactly so, else the only checkout of `owner` with the name in another case. The hub
/// finds a repository whatever the case of its name, and its checkout and every local record of
/// it use the one spelling. Two checkouts whose names differ only in case are two repositories,
/// so neither stands in for a third spelling, which keeps the typed one. `None` when `owner` has
/// no checkout of that name in any case.
pub(crate) fn checkout_spelling(owner: &str, name: &str) -> Option<String> {
    let checkouts: Vec<String> = crate::infra::config::repos_dir()
        .ok()
        .and_then(|dir| std::fs::read_dir(dir.join(owner)).ok())
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|checkout| checkout.eq_ignore_ascii_case(name))
        .collect();
    match checkouts.as_slice() {
        [] => None,
        [only] => Some(only.clone()),
        _ => Some(name.to_owned()),
    }
}

/// [`checkout_spelling`], else the spelling the hub stores, else as typed. A hub that cannot
/// answer leaves the typed spelling, the one a new repository gets.
pub(crate) fn resolve_spelling(owner: &str, name: &str) -> String {
    checkout_spelling(owner, name).unwrap_or_else(|| {
        stored_name(&crate::hub::Client::from_env(), owner, name)
            .ok()
            .flatten()
            .unwrap_or_else(|| name.to_owned())
    })
}

/// The spelling the hub stores for `owner/name`. The hub finds a repository whatever the case of
/// its name, so a name typed in another case is answered with the stored one. `None` when the
/// hub has no such repository the caller can read.
fn stored_name(client: &crate::hub::Client, owner: &str, name: &str) -> Result<Option<String>> {
    match remote_request(client.get_agent(owner, name)) {
        Ok(remote) => {
            anyhow::ensure!(
                remote.owner == owner && remote.name.eq_ignore_ascii_case(name),
                "the Hub answered for {owner}/{name} with {}/{}",
                remote.owner,
                remote.name
            );
            Ok(Some(remote.name))
        }
        Err(error) if is_not_found(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether I may write to `<owner>/<name>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Writability {
    /// My own namespace.
    Mine,
    /// Someone else's namespace, but the hub's write gate allows it (an org owner, or a member
    /// granted access to this agent).
    Granted,
    /// The agent is on the hub and you can see it, but the write gate does not allow it.
    ReadOnly,
    /// The hub has no such agent (or it is private and you cannot see it), and `owner` is an org
    /// that lets you create repositories: a first push creates it under that org.
    Creatable,
    /// The hub has no such agent (or you cannot see it), and you are not entitled to create a
    /// repo under `owner` either.
    Missing,
}

/// My own name is writable outright; any other name is a question for the hub, never inferred
/// from an org member list.
///
/// The two questions are asked separately, because the hub's write gate answers "exists but not
/// writable" and "does not exist" with the same 404: first ask whether the agent exists at all
/// with the readable `GET /api/agents/{owner}/{name}`, and if it does, probe the write gate (org
/// owners, members writing through the base permission and people granted write on this agent
/// all sit inside that one decision); if it does not, ask the org whether I may create a
/// repository under it.
///
/// Network and auth errors propagate unchanged: conflating a timeout with "no permission" makes
/// `import` land a version locally and makes `push` offer to copy the repo — both decide for the
/// user on a question that has no answer.
pub fn writability(me: &str, owner: &str, name: &str) -> Result<Writability> {
    writability_with(&crate::hub::Client::from_env(), me, owner, name)
}

/// [`writability`] asked through `client`, so a caller that must not wait long on the Hub bounds
/// every request; a request that runs out of time is an error like any other network failure.
pub(crate) fn writability_with(
    client: &crate::hub::Client,
    me: &str,
    owner: &str,
    name: &str,
) -> Result<Writability> {
    if owner == me {
        return Ok(Writability::Mine);
    }
    if !client.has_token() {
        if login::is_waiting(client.base()) {
            anyhow::bail!(
                "{owner}/{name} is not your namespace — {}",
                login::complete_hint(client.base())
            );
        }
        anyhow::bail!(
            "{owner}/{name} is not your namespace — sign in (`agit login`) so the hub can say whether you may write to it"
        );
    }
    match remote_request(client.get_agent(owner, name)) {
        Ok(agent) => Ok(
            match remote_request(client.push_access(owner, name, &agent.agent_id))? {
                crate::hub::PushAccess::Writable => Writability::Granted,
                crate::hub::PushAccess::ReadOnly | crate::hub::PushAccess::Missing => {
                    Writability::ReadOnly
                }
            },
        ),
        Err(e) if is_not_found(&e) => match remote_request(client.get_org(owner)) {
            Ok(org) if org.creates_repositories() => Ok(Writability::Creatable),
            Ok(_) => Ok(Writability::Missing),
            Err(e) if is_not_found(&e) => Ok(Writability::Missing),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<crate::hub::client::ApiError>()
        .is_some_and(|api| api.status == 404)
}

/// What to do about one secret hit — **the remedies that branch on the carrier**.
///
/// The test for branching is [`secrets::Source`]: the same advice on a different carrier is not
/// "less convenient", it is **impossible to follow**. When the hit is inside a blob, commit or tag
/// object, that line is not in the working tree and there is no line to write
/// `agit:allow-secret` on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretRemedy {
    /// Write `agit:allow-secret` on that line. Only a hit in a working-tree file can reach it.
    InlineAnnotation,
    /// The hit is in Agent history, which AgentGit never rewrites.
    AgentHistory,
}

/// Which remedies this batch of hits earns. A pure function; the return order is the print order.
pub fn secret_remedies(sources: impl IntoIterator<Item = secrets::Source>) -> Vec<SecretRemedy> {
    let (mut file, mut object) = (false, false);
    for s in sources {
        match s {
            secrets::Source::File => file = true,
            secrets::Source::BlobObject
            | secrets::Source::CommitObject
            | secrets::Source::TagObject
            | secrets::Source::Record => object = true,
        }
    }
    let mut out = Vec::new();
    if file {
        out.push(SecretRemedy::InlineAnnotation);
    }
    if object {
        out.push(SecretRemedy::AgentHistory);
    }
    out
}

/// Print the remedies [`secret_remedies`] selected.
///
pub fn hint_secret_remedies(sources: impl IntoIterator<Item = secrets::Source>) {
    for r in secret_remedies(sources) {
        crate::ui::hint(&remedy_hint(r));
    }
}

/// The rule that matched takes part in the remedy too: an explicitly registered rule accepts
/// no inline annotation; local allowlists still apply.
///
/// The history remedy holds for both kinds of rule; only a built-in heuristic hit in the working
/// tree can be allowed through with `agit:allow-secret`.
pub fn hint_secret_hit_remedies<'a>(hits: impl IntoIterator<Item = &'a secrets::Hit>) {
    let mut registered = false;
    let mut sources = Vec::new();
    for hit in hits {
        if hit.rule == "registered-secret" {
            registered = true;
            if hit.source != secrets::Source::File {
                sources.push(hit.source);
            }
        } else {
            sources.push(hit.source);
        }
    }
    if registered {
        crate::ui::hint(
            "· registered-secret rules ignore inline annotations: remove the value or review local rule labels with `agit secrets list`",
        );
    }
    hint_secret_remedies(sources);
}

/// The body of each remedy.
///
/// Split out from printing so the **text itself** can be asserted on: the history remedy must
/// never name a history rewrite, which the agit rules installed in every Agent repo forbid.
fn remedy_hint(r: SecretRemedy) -> String {
    match r {
        SecretRemedy::InlineAnnotation => format!(
            "· inline annotation (working-tree files only): put `{}` on that line",
            secrets::INLINE_PRAGMA
        ),
        // Deleting or reverting is the natural reaction and it removes the value from the VIEW
        // only: the object stays reachable and a copy may already be on the Hub, so a real
        // credential has to be revoked where it was issued.
        SecretRemedy::AgentHistory => "· some findings are in Agent history (blob, commit or tag objects), which AgentGit never rewrites. What the Hub already holds stays, and a push sends files, tag messages and low-confidence values as they are, so don't publish this branch until you've checked them. If a value is a credential, whoever it belongs to should revoke and rotate it; if it isn't yours, tell its owner. To continue the work publicly, start a new session. `agit revert <owner/repo>@<branch>#n.k` removes an event from the VIEW; LOG and Git history keep it".to_string(),
    }
}

/// Say "this part I did not scan" out loud.
///
/// **`push` and `scan` both call this one**, for the reason given in [`hint_secret_remedies`].
///
/// # Why it must be as loud as "a secret was found"
///
/// What was never scanned and what is clean look identical in an empty hit list. Silently
/// returning "clean scan" is fail open — a gate allowing the input it cannot reach, and saying
/// nothing about it. So this prints both the reason and the next step the user can actually take;
/// the verdict is the caller's, by the same rule (stop, unless `AGIT_ALLOW_SECRETS`).
pub fn report_binary_carriers(count: u64) {
    if count > 0 {
        crate::ui::warning(&format!(
            "Read {count} binary carriers: artifact publication does not text-scan or unpack their contents. Review these artifacts before publishing; absence of text findings does not establish that they are safe."
        ));
    }
}

pub fn report_unscanned(u: &secrets::Unscanned) {
    if !u.unsupported.is_empty() {
        crate::ui::error(
            "Some carriers could not be read completely; absence of findings does not establish that their content is safe.",
        );
        for label in u.unsupported.iter().take(5) {
            crate::ui::hint(label);
        }
    }
    if let Some((bytes, budget)) = u.over_budget {
        // All three words are deliberate.
        //
        // **surface** rather than history: the overrun can happen on the working-tree pass (no
        // commit needed at all), and "history" sends the reader digging through history that has
        // nothing to do with it.
        //
        // **at least**: that number is a lower bound — at the moment of the overrun what was left
        // was never counted, see [`secrets::Unscanned::over_budget`]. Reporting it as the total
        // invents a number nobody ever counted.
        //
        // **not fully**: the part read before the overrun really was scanned. "NOT scanned" would
        // make the user think that half went unchecked too, and rerun to wait for an answer that
        // will not change.
        crate::ui::error(&format!(
            "this publish surface is larger than the local scan budget (at least {} vs {}) — it was NOT fully scanned.",
            mib(bytes),
            mib(budget)
        ));
        // Both of these have to be **true**. The scan surface is "every object reachable from
        // the local branches" minus "what the destination already has", so `-b` does not shrink
        // it (`-b` picks which refs to push, not which objects to scan) — "push one branch at a
        // time" is advice that goes nowhere. The two real levers are: delete local branches you
        // never intend to publish (shrink the minuend), and do not hoard — publish a little every
        // time and the destination side keeps growing (shrink the difference).
        crate::ui::hint(
            "· the surface is everything reachable from your local branches minus what the destination already has — deleting local branches you never publish shrinks it",
        );
        crate::ui::hint(
            "· publishing regularly keeps each run small; a first publish of a very long history is the expensive case",
        );
        // Both levers above act on the history half only. The working-tree pass spends the same
        // budget, and the shape that blows it there (a pile of uncommitted logs / build output)
        // is immune to both: deleting every branch does not shrink it by one byte. Without this
        // line the user deletes branches as advised, reruns, and sees exactly the same number.
        crate::ui::hint(
            "· the budget also covers your working tree — untracked logs or build output can eat it on their own; move them out of the repo and scan again",
        );
        crate::ui::hint(
            "· the server scans on its own when content becomes readable by others, so going public later may still be refused",
        );
    }
    if !u.oversized.is_empty() {
        crate::ui::error(&format!(
            "{} object(s) exceed the per-object read limit and were NOT scanned.",
            u.oversized.len()
        ));
        for (oid, n) in u.oversized.iter().take(5) {
            crate::ui::hint(&format!("· {oid} ({})", mib(*n)));
        }
        // The hub **refuses** the same thing rather than skipping it (`blob_bytes`, with the
        // same default), so it is stopped here too — said early, the user can still deal with the
        // content before it enters history.
        crate::ui::hint(
            "· an object this large is refused by the hub too — inspect it with `git cat-file -p <oid>` and rewrite the history that carries it",
        );
    }
    // The working-tree ledger is reported **separately**. The handle is a path, not an oid, and
    // the next action is entirely different: the file has most likely never entered history (in
    // practice an uncommitted `artifact.log`), so moving or deleting it is the whole fix and no
    // history rewrite is needed. Reported together, the user walks into the dead end of
    // `git cat-file -p <path>` and the sentence that works has nowhere to go.
    if !u.oversized_files.is_empty() {
        crate::ui::error(&format!(
            "{} working-tree file(s) exceed the per-file read limit and were NOT scanned.",
            u.oversized_files.len()
        ));
        for (path, n) in u.oversized_files.iter().take(5) {
            crate::ui::hint(&format!("· {path} ({})", mib(*n)));
        }
        crate::ui::hint(
            "· these are files as they sit in your working tree — move them out of the repo (or delete them) and scan again; nothing to rewrite unless they are also committed",
        );
    }
}

pub(crate) fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

/// Ask the destination once: **where this repo's next push goes, and what is already there**.
///
/// **`push` and `scan` both call this one.** The two local gates must reach the same verdict, the
/// verdict depends on the scan surface, and the scan surface depends on this answer; computed
/// separately the verdicts drift apart sooner or later, and the direction of the drift is always
/// one of them under-scanning.
///
/// # The test: `origin` is this destination, and the far side says so itself
///
/// None of the three steps can be dropped:
///
/// 1. **`origin` must point at the hub this push goes to.** With `AGIT_HUB_URL=… agit push`
///    switching hubs ([`crate::hub`] recommends exactly that usage), `origin` still points at the
///    hub before it — asking that one is asking the wrong party, and it answers "I have all of
///    these" with full confidence.
/// 2. **The agent on `origin` must be the one being published now** ([`lands_on`]: owner and name
///    both have to match). A read-only checkout's `origin` points, by repo contract, at the
///    **original author**'s copy, while `agit push` always publishes under **your** name
///    (`ensure_remote(client, me, …)` after `promote_if_read_only`, see
///    [`crate::commands::push`]); the name half stops **another** agent under the same account.
///    Missing either half, history objects the far side already owns and this destination does
///    not are subtracted wholesale by `--not`: `agit scan` / `agit push --dry-run` report clean,
///    and only the server's full rescan on a real push refuses — handing back that verdict early
///    is the one thing the two local gates are for, and they hand back the opposite one.
/// 3. **Only the refs the far side reports itself count.** Local `refs/remotes/origin/*` records
///    the result of the preceding fetch/push and does not change by one character once the remote
///    is deleted and rebuilt (`agit repo delete` defaults "delete the local copy too?" to false,
///    so the local tracking refs stay).
///
/// A step that cannot be answered gives [`secrets::Destination::Unknown`] — scan the full
/// history. That direction is the right one: scanning twice is only slow, scanning too little
/// ships the secret.
///
/// # Why the test lives **here** and not in `push`
///
/// Because "may the destination shrink the scan surface" is one question, not two. Written into
/// [`crate::commands::push`], the `agit scan` path does not have it — and these two gates must
/// reach the same verdict. `--dry-run` is a third site: it returns **before** the read-only
/// promotion, so the `origin` it sees is never the real destination. At the one place that
/// produces the narrowed surface, none of the three has to remember to run the test itself.
///
/// That "one" has a test watching it, see `only_one_place_can_narrow_the_scan_surface`.
///
/// # What `agent` is
///
/// The name of the agent being published to, supplied by the caller: `agit push` takes it from
/// the checkout it selected (`checkout.name`, the same name `ensure_remote` creates or fetches),
/// `agit scan` from the slug it resolved. It is the third segment of the destination identity —
/// it **must not** be derived here from `origin`, which is handing the suspect URL its own alibi.
pub fn publish_destination(
    repo: &crate::domain::repo::Repo,
    agent: &str,
    include_tags: bool,
) -> PublishDestination {
    let unknown = || PublishDestination {
        scan: secrets::Destination::Unknown,
        tags: Default::default(),
        heads: Default::default(),
        identity: None,
    };
    let Some(url) = repo.remote_url() else {
        return unknown();
    };
    let base = crate::infra::config::hub_url();
    let me = crate::infra::credentials::current_user();
    if !lands_on(&url, &base, me.as_deref(), agent) {
        return unknown();
    }
    let Some(owner) = me.as_deref() else {
        return unknown();
    };
    let client = crate::hub::Client::from_env();
    let Ok(remote) = crate::hub::identity::verify_slug(repo, &client, owner, agent) else {
        return unknown();
    };
    let Ok(identity) = crate::hub::identity::RemoteIdentity::new(client.base(), &remote.agent_id)
    else {
        return unknown();
    };
    let Some(refs) = crate::hub::git::ls_remote_refs(repo.root(), &url, include_tags) else {
        return unknown();
    };
    let heads = refs
        .refs
        .iter()
        .filter(|(name, _)| name.starts_with("refs/heads/"))
        .map(|(name, oid)| (name.clone(), oid.clone()))
        .collect();
    PublishDestination {
        scan: secrets::Destination::advertised(repo, refs.heads)
            .unwrap_or(secrets::Destination::Unknown),
        tags: refs.tags,
        heads,
        identity: Some(identity),
    }
}

pub struct PublishDestination {
    pub identity: Option<crate::hub::identity::RemoteIdentity>,
    pub scan: secrets::Destination,
    pub tags: std::collections::BTreeMap<String, String>,
    /// The destination's branches by name; empty when it wasn't asked.
    pub heads: std::collections::BTreeMap<String, String>,
}

/// Whether this push really lands on `remote_url`.
///
/// The destination identity is the `(hub, owner, name)` **triple**; all three segments are
/// necessary, and the only safe direction to be wrong in is "no". Saying yes means asking the far
/// side "what do you already have" and subtracting that from the scan surface — the cost of
/// asking the wrong party is a whole stretch of history silently escaping the scan.
///
/// Each of the three catches a shape that **exists normally in the product**:
///
/// * **hub**: `AGIT_HUB_URL=… agit push` switches hubs ([`crate::hub`] recommends that usage) and
///   `origin` still points at the one before.
/// * **owner**: the read-only checkout `agit clone alice/photo` leaves behind, whose `origin`
///   points at the original author.
/// * **name**: another agent under the same account. Skipping this half on the grounds that
///   pointing at the wrong agent is a misconfiguration caught by the re-check after `agit push`
///   writes does not hold — that re-check is step 6b of [`crate::commands::push`], and
///   `agit scan` and `agit push --dry-run` **both return before it**. Two of the three gates
///   cannot reach that backstop at all, so the cost of the misconfiguration is not borne by
///   whoever misconfigured it; it is those two silently reporting a false clean.
fn lands_on(remote_url: &str, hub: &str, me: Option<&str>, agent: &str) -> bool {
    // Not signed in means there is no "my namespace" — the destination is unanswerable, so scan
    // everything.
    let Some(me) = me else { return false };
    same_hub(remote_url, hub)
        && remote_slug(remote_url) == Some((me.to_string(), agent.to_string()))
}

/// The account signed in to `hub`, which a printed session page link names as its sharer so the
/// Hub can credit visits that arrive through a pasted link. An expired sign-in names nobody.
pub(crate) fn link_sharer(hub: &str) -> Option<String> {
    crate::infra::credentials::load(hub)
        .filter(|credential| credential.renewable())
        .map(|credential| credential.username)
}

/// Appends `sharer` as one more query parameter. A name outside the Hub's username alphabet is
/// left off rather than escaped: it could otherwise add parameters of its own, and the Hub
/// ignores a sharer it cannot resolve anyway.
pub(crate) fn with_sharer(mut url: String, sharer: Option<&str>) -> String {
    let valid = |name: &&str| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    };
    if let Some(sharer) = sharer.filter(valid) {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str("sharer=");
        url.push_str(sharer);
    }
    url
}

/// The `(owner, name)` inside a hub address: the last two segments of `<hub>/<owner>/<name>.git`.
///
/// Clone / push addresses are assembled by the server (`<public_url>/<owner>/<name>.git`) and the
/// hub itself may sit under a subpath, so this counts the **last** two segments, not the first
/// two. Unrecognized gives `None`, and the caller falls back to the full history.
///
/// Both segments are parsed together rather than split into two functions: they come out of one
/// split of one URL, and two functions means the same parsing written twice — with no symptom at
/// all on the day they drift, since `lands_on` would simply compare one segment fewer.
fn remote_slug(url: &str) -> Option<(String, String)> {
    let after_scheme = url.split_once("://")?.1;
    let path = after_scheme.split(['?', '#']).next()?;
    let mut segs = path.split('/').filter(|s| !s.is_empty());
    segs.next()?; // host[:port]
    let segs: Vec<&str> = segs.collect();
    // Without at least the `<owner>/<name>` segments this address is not an agent address at all.
    if segs.len() < 2 {
        return None;
    }
    let owner = segs[segs.len() - 2].to_string();
    // `.git` is the suffix the server appends when it assembles the address, not part of the
    // name. When it is absent, do not strip anyway (`strip_suffix` leaves the string unchanged
    // when it does not match), so an agent genuinely named `x.git` is not parsed as `x`.
    let name = segs[segs.len() - 1];
    let name = name.strip_suffix(".git").unwrap_or(name).to_string();
    (!owner.is_empty() && !name.is_empty()).then_some((owner, name))
}

/// Whether this remote address sits on the hub this run uses.
///
/// It compares the authority after the scheme (host + port), not the whole URL: clone addresses
/// are assembled by the server (`<public_url>/<owner>/<name>.git`), so the path part is supposed
/// to differ.
///
/// When in doubt, return false — the two errors differ by an order of magnitude: scanning the
/// full history again is only slow, while treating another hub's tracking refs as this
/// destination drops a whole stretch of history outright.
fn same_hub(remote_url: &str, hub: &str) -> bool {
    let authority = |u: &str| -> Option<String> {
        let rest = u.split_once("://")?.1;
        let host = rest.split(['/', '?', '#']).next()?;
        // The address may have been configured by hand with credentials; in `user:pass@host`
        // only the host half counts.
        Some(host.rsplit('@').next()?.to_ascii_lowercase())
    };
    match (authority(remote_url), authority(hub)) {
        (Some(a), Some(b)) => !a.is_empty() && a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    /// A write-access question asked through a bounded client gives up when the Hub stops
    /// answering after it has named the repository, and the timeout is an error rather than an
    /// answer. A check that builds its own unbounded client waits out the idle timeout instead,
    /// and one that reads the failure as an answer continues a branch it may not write.
    #[test]
    fn a_write_access_question_through_a_bounded_client_fails_closed_in_time() {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let hub = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut header = String::new();
                while reader.read_line(&mut header).unwrap_or(0) > 0 && header != "\r\n" {
                    header.clear();
                }
                if request.starts_with("GET /api/agents/alice/qa ") {
                    let body = r#"{"agent_id":"aaaaaaaa-0000-4000-8000-000000000183","owner":"alice","name":"qa","visibility":"private","clone_url":"x"}"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                } else {
                    held.push(stream);
                }
            }
        });
        let client = crate::hub::Client::for_hub_with_token_and_timeout(
            &hub,
            "test-only",
            std::time::Duration::from_secs(1),
        );
        let started = std::time::Instant::now();
        let answer = super::writability_with(&client, "bob", "alice", "qa");
        let error = format!("{:#}", answer.unwrap_err());
        assert!(error.contains("did not answer"), "{error}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    /// A push probe has exactly three answers; any other status code is not an answer. An
    /// implementation reading a 5xx as "no permission" offers to copy the repo whenever the hub
    /// wobbles.
    #[test]
    fn a_push_probe_has_exactly_three_answers() {
        use crate::hub::PushAccess;
        assert_eq!(PushAccess::from_status(200), Some(PushAccess::Writable));
        assert_eq!(PushAccess::from_status(403), Some(PushAccess::ReadOnly));
        assert_eq!(PushAccess::from_status(404), Some(PushAccess::Missing));
        assert_eq!(PushAccess::from_status(500), None);
        assert_eq!(PushAccess::from_status(302), None);
    }

    /// An owner typed in any case is the hub's lowercase owner, and a name typed in another case
    /// than its only local checkout takes the checkout's spelling, so the local directory, the
    /// remote path and every record spell a repository one way. A resolver that kept the typed
    /// spelling would open a second, empty checkout on a disk that keeps case.
    #[test]
    fn a_typed_repository_takes_the_spelling_it_has() {
        assert_eq!(
            super::parse_slug("Einsia/Payments").unwrap(),
            ("einsia".to_owned(), "Payments".to_owned())
        );
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("repos/alice/Notes")).unwrap();
        let _env = crate::infra::config::env_lock();
        let old_home = std::env::var_os("AGIT_HOME");
        unsafe {
            std::env::set_var("AGIT_HOME", home.path());
        }
        let resolved = (
            super::checkout_spelling("alice", "notes"),
            super::checkout_spelling("alice", "NOTES"),
            super::checkout_spelling("alice", "Notes"),
        );
        unsafe {
            match old_home {
                Some(value) => std::env::set_var("AGIT_HOME", value),
                None => std::env::remove_var("AGIT_HOME"),
            }
        }
        let notes = Some("Notes".to_owned());
        assert_eq!(resolved, (notes.clone(), notes.clone(), notes));
    }

    use super::{SecretRemedy, secret_remedies};
    use crate::domain::secrets;
    use crate::domain::secrets::Source;

    /// Once the hub changes, the old `origin` is no longer the destination.
    ///
    /// `AGIT_HUB_URL=… agit push` is the usage the product docs recommend, and this test is the
    /// only thing separating it from "the tracking refs describe the remote before it".
    #[test]
    fn a_remote_on_another_hub_is_not_this_push_target() {
        assert!(super::same_hub(
            "https://hub.corp.com/me/photo.git",
            "https://hub.corp.com"
        ));
        assert!(super::same_hub(
            "http://127.0.0.1:8177/me/photo.git",
            "http://127.0.0.1:8177/"
        ));
        // The credentials segment takes no part in the comparison; the port does.
        assert!(super::same_hub(
            "https://x:tok@hub.corp.com/me/p.git",
            "https://hub.corp.com"
        ));
        assert!(!super::same_hub(
            "http://127.0.0.1:8177/me/photo.git",
            "http://127.0.0.1:9999"
        ));
        assert!(!super::same_hub(
            "https://hub.corp.com/me/photo.git",
            "https://hub.example.org"
        ));
        // An unrecognized address (ssh shorthand, a local path) is never the same hub: better to
        // scan everything.
        assert!(!super::same_hub(
            "git@github.com:me/p.git",
            "https://github.com"
        ));
        assert!(!super::same_hub("/tmp/hub.git", "https://hub.corp.com"));
    }

    /// A read-only checkout's `origin` is **not** this push's destination.
    ///
    /// The checkout `agit clone alice/photo` (without `--mine`) leaves behind has an `origin`
    /// pointing, by repo contract, at alice's copy; `agit push` always publishes under your name
    /// (after promotion `ensure_remote` takes `me`). A mismatched owner is asking the wrong
    /// party, and the scan surface must not shrink by it.
    #[test]
    fn a_read_only_checkout_is_not_this_push_target() {
        const HUB: &str = "https://hub.corp.com";
        // Your own copy, with the name matching too: this is the destination, and shrinking the
        // scan surface is right. A promoted copy has the same shape (`origin` points at your
        // copy, `upstream` is the one pointing at alice), so it still shrinks — otherwise every
        // push would rescan the full history for nothing.
        assert!(super::lands_on(
            &format!("{HUB}/me/photo.git"),
            HUB,
            Some("me"),
            "photo"
        ));
        // Read-only checkout: `origin` points at the original author.
        assert!(!super::lands_on(
            &format!("{HUB}/alice/photo.git"),
            HUB,
            Some("me"),
            "photo"
        ));
        // Another agent under the same account: a matching owner is not enough, see
        // `another_agent_on_the_same_account_is_not_this_push_target`.
        assert!(!super::lands_on(
            &format!("{HUB}/me/other.git"),
            HUB,
            Some("me"),
            "photo"
        ));
        // Not signed in: no "my namespace", so the destination is unanswerable.
        assert!(!super::lands_on(
            &format!("{HUB}/me/photo.git"),
            HUB,
            None,
            "photo"
        ));
        // Hub changed: matching owner and name is not enough, all three must hold.
        assert!(!super::lands_on(
            &format!("{HUB}/me/photo.git"),
            "https://other.corp.com",
            Some("me"),
            "photo"
        ));

        // With the hub under a subpath, `(owner, name)` is still the **last** two segments.
        assert_eq!(
            super::remote_slug("https://hub.corp.com/git/alice/photo.git"),
            Some(("alice".into(), "photo".into()))
        );
        // `.git` is the suffix the server appends; it is not part of the name, and the address
        // parses without it.
        assert_eq!(
            super::remote_slug("https://hub.corp.com/alice/photo"),
            Some(("alice".into(), "photo".into()))
        );
        // An unrecognized address is always None, and the caller falls back to the full history.
        assert_eq!(super::remote_slug("https://hub.corp.com/photo.git"), None);
        assert_eq!(super::remote_slug("git@github.com:me/p.git"), None);
    }

    /// In a read-only checkout, `agit scan` / `agit push --dry-run` must scan the **full
    /// history**.
    ///
    /// # What this pins
    ///
    /// In a read-only checkout `agit push` **promotes** first: it creates an empty agent under
    /// your namespace and pushes the whole history to it. What goes out is therefore **all** of
    /// the history, and not one object may be subtracted.
    ///
    /// The scan asks "what does the current `origin` already have", and a read-only checkout's
    /// `origin` points at the original author's copy — which has **everything**. So the whole
    /// history is subtracted by `--not`, the scan surface collapses to the empty set, both local
    /// gates report clean, and the secret is refused only by the server's full rescan after a real
    /// push. Handing back that verdict early is the one thing the two local gates are for, and
    /// they hand back exactly the opposite one.
    ///
    /// `--dry-run` least of all can escape it: it returns **before** the read-only promotion, so
    /// the `origin` it sees is necessarily the original author's.
    #[test]
    fn a_read_only_checkout_scans_the_full_history() {
        const AWS: &str = "AKIA4X7QZ2M5RT6VW3JH";
        const HUB: &str = "http://127.0.0.1:8177";

        let d = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(d.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "commit.gpgsign", "false"]);

        // The secret is **only in history**: written, committed, then deleted and committed
        // again. The working-tree pass therefore cannot see it; the only pass that can is the
        // reachable-object pass — the one `--not` subtracts from.
        std::fs::write(d.path().join("config.env"), format!("AWS_KEY={AWS}\n")).unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "settings"]);
        std::fs::remove_file(d.path().join("config.env")).unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "drop settings"]);
        let tip = run(&["rev-parse", "HEAD"]);

        let repo = crate::domain::repo::Repo::at(d.path());
        let verdict = |dest| {
            secrets::scan_agent_repo(&repo, &secrets::ScanPlan::to(dest))
                .expect("valid repo")
                .hits
        };

        // The real-push side: after promotion the destination is the **empty** copy under your
        // name, so the whole history goes out.
        let real_push = verdict(secrets::Destination::Unknown);
        assert!(
            !real_push.is_empty(),
            "precondition: this history must contain a secret, or the test proves nothing"
        );
        // Precondition: with the source repo's tip as `--not` the whole history really is
        // subtracted away — that is the mechanism of the bug.
        assert!(
            verdict(
                secrets::Destination::advertised(&repo, vec![tip.clone()]).expect("valid repo")
            )
            .is_empty(),
            "precondition: the source repo's tip must empty the scan surface, or the test cannot reach the bug"
        );

        // The scan surface the two local gates get in a read-only checkout — this is how
        // `publish_destination` computes it.
        let read_only_origin = format!("{HUB}/alice/photo.git");
        let dest = if super::lands_on(&read_only_origin, HUB, Some("me"), "photo") {
            secrets::Destination::advertised(&repo, vec![tip]).expect("valid repo")
        } else {
            secrets::Destination::Unknown
        };
        assert_eq!(
            verdict(dest),
            real_push,
            "in a read-only checkout the verdict of `agit scan` / `agit push --dry-run` must match a real push (both refuse): \
             origin points at the original author, not at this destination"
        );
    }

    /// The `origin` of **another** agent under the same account is not this publish's
    /// destination.
    ///
    /// # What this pins
    ///
    /// Comparing hub and owner alone, and deliberately not the name half, on the grounds that an
    /// `origin` pointing at another agent of your own is a misconfiguration rather than a shape to
    /// defend against, does not cost whoever misconfigured it — it makes **the gate fail
    /// silently**: the current checkout publishes to `me/target` while `origin` points at
    /// `…/me/other.git`, and as soon as `other` already owns this history the tips `ls-remote`
    /// reports are subtracted wholesale by `--not`, collapsing the scan surface to the empty set.
    ///
    /// The backstop re-check cannot reach here: a real push notices after `ensure_remote` that
    /// the destination changed and rescans everything (see step 6b of
    /// [`crate::commands::push`]), while `agit scan` and `agit push --dry-run` **both return
    /// before that**. So the two local gates report clean and the real push is refused by the
    /// server — handing back that verdict early is the one thing the two gates are for, and they
    /// hand back exactly the opposite one.
    ///
    /// Hence the destination identity is the `(hub, owner, name)` triple: three gates, one
    /// verdict, and one place where the test has to be right.
    #[test]
    fn another_agent_on_the_same_account_is_not_this_push_target() {
        const AWS: &str = "AKIA4X7QZ2M5RT6VW3JH";
        const HUB: &str = "http://127.0.0.1:8177";

        let d = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| -> String {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(d.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["config", "commit.gpgsign", "false"]);

        // The secret is **only in history**: the working-tree pass cannot see it, the only pass
        // that can is the reachable-object pass — the one `--not` subtracts from.
        std::fs::write(d.path().join("config.env"), format!("AWS_KEY={AWS}\n")).unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "settings"]);
        std::fs::remove_file(d.path().join("config.env")).unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "drop settings"]);
        let tip = run(&["rev-parse", "HEAD"]);

        let repo = crate::domain::repo::Repo::at(d.path());
        let verdict = |dest| {
            secrets::scan_agent_repo(&repo, &secrets::ScanPlan::to(dest))
                .expect("valid repo")
                .hits
        };

        // The real-push side: this publishes to `me/target`, and that copy does not have this
        // history yet.
        let real_push = verdict(secrets::Destination::Unknown);
        assert!(
            !real_push.is_empty(),
            "precondition: this history must contain a secret, or the test proves nothing"
        );
        // Precondition: with `other`'s tip as `--not` the whole history really is subtracted
        // away — that is the mechanism of the bug. `other` is another agent under the same
        // account, and "already owns this history" is everyday in this product (the same session
        // was forked out of it).
        assert!(
            verdict(
                secrets::Destination::advertised(&repo, vec![tip.clone()]).expect("valid repo")
            )
            .is_empty(),
            "precondition: those tips must empty the scan surface, or the test cannot reach the bug"
        );

        // The scan surface the two local gates get — this is how `publish_destination` computes
        // it, except that "ask the far side for its tips" is fed in locally here.
        let stale_origin = format!("{HUB}/me/other.git");
        let dest = if super::lands_on(&stale_origin, HUB, Some("me"), "target") {
            secrets::Destination::advertised(&repo, vec![tip]).expect("valid repo")
        } else {
            secrets::Destination::Unknown
        };
        assert_eq!(
            verdict(dest),
            real_push,
            "`origin` points at **another** agent under the same account (me/other) while this publishes to me/target: \
             history the far side already has must not be subtracted from the scan surface, or `agit scan` / `--dry-run` report clean while the real push is refused"
        );
    }

    /// **Exactly one** place may narrow the scan surface — [`super::publish_destination`].
    ///
    /// # What this pins
    ///
    /// Not "it is written correctly now" — **the next person**. This gate is broken open the same
    /// way every time: the boundary is added only in the layer being looked at (`push` gets it,
    /// `scan` does not, or the other way round), and the path that was missed has no symptom at
    /// all — it quietly scans one stretch of history less, then prints "clean scan".
    ///
    /// "The destination was computed wrong" and "the destination was never asked" differ by an
    /// order of magnitude: the latter only scans more, the former moves a whole stretch of
    /// secret-bearing history out of the scan surface. So producing a **narrowed** scan surface
    /// must have a single entry point, and then the test has one place to be right in.
    ///
    /// Scanning source for the same reason as `every_git_subprocess_disables_replace_resolution`:
    /// the contract it really states ("only this function may construct `Advertised`") cannot be
    /// stated in the type system, since anyone can build an enum variant. The cost is that it
    /// matches **text** — so it recognizes this one spelling only, and a re-spelling turns it red
    /// rather than green, which is the right direction.
    #[test]
    fn only_one_place_can_narrow_the_scan_surface() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sites: Vec<String> = vec![];
        for entry in walkdir::WalkDir::new(&root)
            .into_iter()
            .filter_map(std::result::Result::ok)
        {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let rel = path
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            // The module that defines it of course names its own variant (`advertised` /
            // `narrows` / `revs` all live there). This counts **everywhere else**.
            if rel.starts_with("domain/secrets/") {
                continue;
            }
            let src = std::fs::read_to_string(path).unwrap();
            // Only the half before `#[cfg(test)]`: tests set up destinations of their own, which
            // is the scenario under test, and it also keeps this file's own literals from
            // counting themselves.
            let prod = src
                .split_once("\n#[cfg(test)]")
                .map_or(src.as_str(), |(p, _)| p);
            let n = prod.matches("Destination::advertised(").count()
                + prod.matches("Destination::Advertised(").count();
            for _ in 0..n {
                sites.push(rel.clone());
            }
        }
        assert_eq!(
            sites,
            vec!["commands/mod.rs".to_string()],
            "the places producing a scan surface narrowed by the destination must be exactly one (`publish_destination`), got {sites:?}\n\
             a second entry point means the test \"is `origin` this destination\" has to be right in both places, and the one\n\
             that is missed has no symptom at all — it only scans one stretch of history less, then prints \"clean scan\""
        );

        // "In this file" is not enough, it has to be in that function: the test and what it
        // produces must sit next to each other; one layer between them and it is back to
        // "remember to run the test in both places".
        let me = include_str!("mod.rs");
        let body = me
            .split_once("pub fn publish_destination")
            .expect("this file defines publish_destination")
            .1
            .split_once("\n}\n")
            .expect("the function body has a closing brace")
            .0;
        assert!(
            body.contains("Destination::advertised(") && body.contains("lands_on("),
            "the single production site must sit inside `publish_destination`, with the test (`lands_on`) right beside it"
        );
    }

    #[test]
    fn slug_parsing() {
        assert_eq!(
            super::parse_slug("einsia/payments").unwrap(),
            ("einsia".into(), "payments".into())
        );
        for bad in ["payments", "/x", "x/", "a/b/c", ""] {
            assert!(super::parse_slug(bad).is_err(), "`{bad}` must be rejected");
        }
    }

    /// When every hit is inside an object, an inline annotation **must not** be promised.
    ///
    /// That line is not in the working tree and the user has nowhere to write it. The blob one
    /// needs the most watching: its payload **looks** most like a working-tree file (the report
    /// carries a path), while the file at that path may have been deleted long ago.
    #[test]
    fn hits_that_are_all_inside_objects_get_no_inline_annotation_advice() {
        for source in [Source::CommitObject, Source::BlobObject, Source::TagObject] {
            assert_eq!(
                secret_remedies([source, source]),
                vec![SecretRemedy::AgentHistory],
                "a hit inside {source:?} has no line to annotate"
            );
        }
        assert_eq!(
            secret_remedies([Source::CommitObject, Source::File, Source::BlobObject]),
            vec![SecretRemedy::InlineAnnotation, SecretRemedy::AgentHistory],
            "mixed in, the annotation is still given for the working-tree hits among them"
        );
    }

    /// The history advice must not contradict the agit rules every Agent repo carries ("Never
    /// rebase or force-push AgentGit history"), and it says what to do instead. Advice naming
    /// `--amend`, `rebase` or `filter-repo` would send a user to break the session they are
    /// reviewing; advice that drops "LOG and Git history keep it" lets a revert pass for a fix; advice
    /// without "don't publish" and "a new session" leaves publishing the branch as the next step.
    #[test]
    fn the_history_advice_never_names_a_rewrite() {
        let advice = super::remedy_hint(SecretRemedy::AgentHistory);
        for rewrite in ["amend", "rebase", "filter-repo", "git tag -d", "force"] {
            assert!(!advice.contains(rewrite), "{rewrite}: {advice}");
        }
        assert!(advice.contains("agit revert"), "{advice}");
        assert!(advice.contains("LOG and Git history keep it"), "{advice}");
        assert!(advice.contains("don't publish this branch"), "{advice}");
        assert!(advice.contains("start a new session"), "{advice}");
    }
}

// ────────────────────── CLI definition (shared by main and setup --completions) ──────────────────────

use clap::{Parser, Subcommand};

/// The top-level command line.
///
/// Defined **here** and not in main.rs: `setup --completions` needs the same definition to
/// generate completion scripts, and main.rs is only a shell.
#[derive(Parser)]
#[command(
    name = "agit",
    version = crate::infra::config::BUILD_VERSION,
    about = "git for agent sessions",
    long_about = "agit is git for agent sessions: a repo holds one agent's sessions plus shared \
                  memory/skills, a branch is one session, a commit is one user turn.\n\n\
                  Start with `agit` to choose a session. Use `new` for a fresh conversation, \
                  `resume` to continue one, and `run <ref>` to start from a saved source.\n\n\
                  Capture sessions from Claude Code, Codex, or Antigravity CLI (agy), among others.\n\n\
                  Daily commands: import, log, commit, push, share.",
    propagate_version = true
)]
pub struct Cli {
    /// No subcommand = `agit resume` — **but only when someone is sitting at a terminal**.
    ///
    /// Every other shape (a pipe, CI, inside an agent session) still prints help, which is
    /// `arg_required_else_help`'s own behavior. The arbitration is in main.rs, because only there
    /// is it known whether to print help or open the TUI.
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Disable colored output (auto-off in pipes and CI; this forces it).
    #[arg(long, global = true)]
    pub no_color: bool,

    /// Emit one machine-readable JSON document for the command.
    #[arg(long, global = true)]
    pub json: bool,

    /// Select the JSON contract version (default: 2; 1 preserves the legacy envelope).
    #[arg(long, global = true, value_enum)]
    pub json_version: Option<json::Version>,

    /// Skip confirmations (equivalent to answering “yes” to every prompt).
    #[arg(short = 'y', long, global = true)]
    pub yes: bool,

    /// Quiet mode.
    #[arg(short, long, global = true)]
    pub quiet: bool,

    /// Act as if run in this directory.
    #[arg(short = 'C', long, global = true, value_name = "dir")]
    pub directory: Option<std::path::PathBuf>,

    /// Open the full-screen interface even inside an agent session (needs a terminal).
    #[arg(long, global = true, conflicts_with = "no_tui")]
    pub tui: bool,

    /// Never open the full-screen interface; print the usual text.
    #[arg(long = "no-tui", global = true)]
    pub no_tui: bool,
}

/// The command set. Adding a command touches four places: this enum, the mod declaration, the
/// main.rs dispatch, and the module file.
#[derive(Subcommand)]
pub enum Commands {
    // ── Everyday ────────────────────────────────────────────────────
    /// Save and upload this folder's sessions automatically from now on
    On(front::on::OnArgs),
    /// Stop saving this folder's new sessions (nothing is deleted)
    Off(front::on::OffArgs),
    /// Upload now: this conversation, this folder's unsaved sessions, or --today / --all
    Save(front::save::SaveArgs),
    /// (hidden) bare `agit`: what is saved here and the next step
    #[command(hide = true)]
    Overview,

    // ── Authentication ──────────────────────────────────────────────
    /// Sign in to the hub (interactive on a TTY; CI uses --with-token reading a PAT from stdin)
    Login(login::Args),
    /// Sign out (revokes the server session, deletes local credentials; the store and repos are untouched)
    Logout(logout::Args),
    /// Current identity: hub, account, email, credential expiry (offline by default)
    Whoami(whoami::Args),
    /// Global config: hub.url / runtime.default / push.visibility / commit.auto
    Config(config::Args),

    // ── Repositories ────────────────────────────────────────────────
    /// Create an agent repo: the main file line + scaffolding (memory/ skills/ AGENTS.md), bound to this directory
    Init(init::Args),
    /// Fetch a repo locally; use run or resume to start a session
    Clone(clone::Args),
    /// Open a saved source: continue a writable session or fork a new one when needed
    #[command(name = "run")]
    Run(run::Args),
    /// Repo administration: create/list/info/visibility/collab/invite/rename/delete/path
    Repo(repo::Args),
    /// Organization membership invitations (owners only)
    Org(org::Args),

    // ── Adoption and status ─────────────────────────────────────────
    /// Adopt a running session; import settles immediately (cursor picker; --link-only works offline)
    Import(import::Args),
    /// Bind project directories, sync their sessions, or pause automatic capture
    Project(project::Args),
    /// Who am I, adopted sessions, sync state (instant, offline)
    Status(status::Args),
    /// List, rename, remove, or seal session branches
    Branch(branch::Args),

    // ── Recording ───────────────────────────────────────────────────
    /// Settle: new content since the last settlement becomes one turn commit per user turn
    Commit(commit::Args),
    /// Manage ordinary session files: cwd / add / status / diff / commit / list / get / rm / mv
    File(file::Args),
    /// Name milestones / release versions (pushed tags are immutable)
    Tag(tag::Args),
    /// Memory between the runtime directory, this session branch and main: status / diff / distill / sync
    Memory(memory::Args),
    /// Carry memory files from this session branch into its own repository's main (alias of
    /// `memory distill`)
    Distill(memory::DistillArgs),

    // ── Inspection ──────────────────────────────────────────────────
    /// Turn-by-turn history: #n ordinals, short shas, kinds, messages, code anchors, tags
    Log(log::Args),
    /// Render the VIEW as a readable conversation (what the agent sees on resume)
    Show(show::Args),
    /// Between two points: new turns (default) / VIEW diff / shared-file diff
    Diff(diff::Args),
    /// plumbing: print a point's VIEW composition (the merge agent's recon command)
    View(view::Args),

    // ── Forking and continuing ──────────────────────────────────────
    /// Fork a new session off any ref — the only form of “check out an old state”
    Fork(fork::Args),
    /// Start a fresh session (empty VIEW, shared files inherited from main)
    New(new::Args),
    /// Continue an existing local session; never create a fork (no target opens the picker)
    Resume(resume::Args),

    // ── Merging ─────────────────────────────────────────────────────
    /// Merge driven by a merge agent (--manual drives the same plumbing by hand)
    Merge(merge::Args),
    /// Agent-free picking: lift turns/events from other branches into the target VIEW
    ///
    /// Copied events add context without creating new `agit activity` contributions. Original
    /// contributions remain eligible in their source repository when available and selected by
    /// the query.
    CherryPick(cherry_pick::Args),
    /// Drop events from the VIEW (the evidence log never moves)
    Revert(revert::Args),

    // ── Remote ──────────────────────────────────────────────────────
    /// Publish to the hub (visibility set once at first push; no --force)
    Push(push::Args),
    /// fetch: objects and remote refs only — local branches never move
    Fetch(fetch::Args),
    /// fetch + fast-forward only; a real fork offers merge / fork as the two exits
    Pull(pull::Args),
    /// List the Hubs that hold this repository (offline; -v adds address, account, upstream)
    Remote(remote::Args),

    // ── Discovery and sharing ───────────────────────────────────────
    /// Find matching sessions, repositories, pull requests, or people
    Search(Box<search::Args>),
    /// Query a person's saved conversations by account and time.
    Activity(Box<activity::Args>),
    /// Write your month in an organization with your own agent and put it on the Hub
    Month(month::Args),
    /// Create a read-only copy anyone with its link can read without an account, until it expires
    ///
    /// Create a read-only copy of a conversation: one version, readable without an account by
    /// anyone with its link, until it expires (in 7 days unless --expire says otherwise) or you
    /// revoke it
    Share(share::Args),
    /// Choose session publication modes, manage original access, and configure privacy policy
    Privacy(privacy::Args),
    /// Pull requests: create / list / show / fetch / merge
    Pr(pr::Args),

    // ── Export and diagnostics ──────────────────────────────────────
    /// Export a branch or a range: jsonl / ir / markdown / claude-code / codex
    Export(export::Args),
    /// Pre-flight scan before publishing: --secrets (default) / --sensitive (local review agent)
    Scan(scan::Args),
    /// Register low-entropy literal secrets in the device-local encrypted vault
    Secrets(secret_vault::Args),
    /// Put back values an earlier agit replaced with placeholders: `agit repair placeholders <owner/repo>`
    Repair(repair::Args),
    /// Install all integrations at once: hooks + skill + mcp + AGENTS.md (idempotent)
    Setup(setup::Args),
    /// Export an AgentGit Skill archive for manual client upload
    Skill(skill::Args),
    /// Upgrade to the latest version the hub announces (--check only reports)
    Upgrade(upgrade::Args),
    /// Integrity check: VIEW self-consistency + append-only transcripts (--check-backend goes online)
    Doctor(doctor::Args),

    // ── Hidden: runtime and MCP, not shown in help ───
    /// (hidden) an automatic publication, as background spawners run it (`auto_push::automatic_push`)
    #[command(name = "__push-automatic", hide = true)]
    PushAutomatic(push::Args),
    /// (hidden) runtime hook entry point
    #[command(hide = true)]
    Hooks(hooks::Args),
    /// (hidden) stdio MCP server
    #[command(hide = true)]
    Mcp(mcp::Args),

    /// Remote control for Claude Code, Codex, OpenCode and Antigravity CLI (agy).
    ///
    /// Run `agit rc start --detach` on the device, then choose a runtime in Hub Workspaces
    /// or send `/run` to your personal Feishu bot. Open Hub to approve or deny tool requests.
    Rc(rc::Args),
}

/// Stable command identifier used in machine-readable output.
pub fn command_name(command: &Commands) -> &'static str {
    match command {
        Commands::On(_) => "on",
        Commands::Off(_) => "off",
        Commands::Save(_) => "save",
        Commands::Overview => "overview",
        Commands::Login(_) => "login",
        Commands::Logout(_) => "logout",
        Commands::Whoami(_) => "whoami",
        Commands::Config(_) => "config",
        Commands::Init(_) => "init",
        Commands::Clone(_) => "clone",
        Commands::Run(_) => "run",
        Commands::Repo(_) => "repo",
        Commands::Org(_) => "org",
        Commands::Import(_) => "import",
        Commands::Project(_) => "project",
        Commands::Status(_) => "status",
        Commands::Branch(_) => "branch",
        Commands::Commit(_) => "commit",
        Commands::File(_) => "file",
        Commands::Tag(_) => "tag",
        Commands::Memory(_) => "memory",
        Commands::Distill(_) => "distill",
        Commands::Log(_) => "log",
        Commands::Show(_) => "show",
        Commands::Diff(_) => "diff",
        Commands::View(_) => "view",
        Commands::Fork(_) => "fork",
        Commands::New(_) => "new",
        Commands::Resume(_) => "resume",
        Commands::Merge(_) => "merge",
        Commands::CherryPick(_) => "cherry-pick",
        Commands::Revert(_) => "revert",
        Commands::Push(_) | Commands::PushAutomatic(_) => "push",
        Commands::Fetch(_) => "fetch",
        Commands::Pull(_) => "pull",
        Commands::Remote(_) => "remote",
        Commands::Search(_) => "search",
        Commands::Activity(_) => "activity",
        Commands::Month(_) => "month",
        Commands::Share(_) => "share",
        Commands::Privacy(_) => "privacy",
        Commands::Pr(_) => "pr",
        Commands::Export(_) => "export",
        Commands::Scan(_) => "scan",
        Commands::Secrets(_) => "secrets",
        Commands::Repair(_) => "repair",
        Commands::Setup(_) => "setup",
        Commands::Skill(_) => "skill",
        Commands::Upgrade(_) => "upgrade",
        Commands::Doctor(_) => "doctor",
        Commands::Hooks(_) => "hooks",
        Commands::Mcp(_) => "mcp",
        Commands::Rc(_) => "rc",
    }
}

/// `scan` and `view` predate the global switch and keep a local spelling for
/// compatibility.  Treat either spelling as a request for the same envelope.
pub fn json_requested(cli_json: bool, command: &Commands) -> bool {
    // These two hidden commands speak a line-oriented protocol on stdio.  An
    // outer envelope would corrupt the stream (and make the next request
    // impossible to parse), so their protocol remains authoritative even when
    // a caller happens to pass the global flag.
    if matches!(command, Commands::Hooks(_) | Commands::Mcp(_)) {
        return false;
    }
    cli_json
        || matches!(command, Commands::Scan(args) if args.json)
        || matches!(command, Commands::View(args) if args.json)
}

/// The command-definition entry point `setup --completions` needs.
pub fn cli_def() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}

#[cfg(test)]
mod json_cli_tests {
    use super::*;

    /// Parse one test command line and take out its subcommand.
    ///
    /// `Cli::command` is an `Option` (a bare `agit` falls through to the TUI/help path, see
    /// `main.rs`), while every command line in this group carries a subcommand — failing to get
    /// one means the case itself is written wrong.
    fn command_of(argv: Vec<&str>) -> Commands {
        Cli::try_parse_from(&argv)
            .unwrap_or_else(|e| panic!("{argv:?} should parse: {e}"))
            .command
            .unwrap_or_else(|| panic!("{argv:?} names no subcommand"))
    }

    #[test]
    fn global_json_is_accepted_before_and_after_a_command() {
        for argv in [
            vec!["agit", "--json", "status"],
            vec!["agit", "status", "--json"],
        ] {
            let json = Cli::try_parse_from(&argv)
                .expect("--json should parse")
                .json;
            assert!(json_requested(json, &command_of(argv)));
        }
    }

    #[test]
    fn run_is_the_only_saved_source_command() {
        let command = command_of(vec!["agit", "run", "me/repo@v1", "--no-launch"]);
        assert!(matches!(command, Commands::Run(_)));
        assert_eq!(command_name(&command), "run");
        assert_eq!(
            json::command_from_argv(&["agit".into(), "run".into()]),
            "run"
        );
        assert!(Cli::try_parse_from(["agit", "open", "me/repo@v1"]).is_err());
        let names: Vec<_> = cli_def()
            .get_subcommands()
            .filter(|command| !command.is_hide_set())
            .map(|command| command.get_name().to_string())
            .collect();
        assert!(names.iter().any(|name| name == "run"));
        assert!(!names.iter().any(|name| name == "open" || name == "switch"));
    }

    #[test]
    fn protocol_commands_keep_their_stdio_contract() {
        for argv in [vec!["agit", "hooks"], vec!["agit", "mcp"]] {
            assert!(!json_requested(true, &command_of(argv)));
        }
    }

    #[test]
    fn json_rejects_lifecycles_that_cannot_return_one_document() {
        for (argv, expected) in [
            (
                vec!["agit", "--json", "login", "--device"],
                "waiting device-code flow",
            ),
            (
                vec!["agit", "--json", "rc", "start"],
                "foreground RC daemon",
            ),
            (vec!["agit", "--json", "show", "--tui"], "show --tui"),
            (vec!["agit", "--json", "resume", "main"], "launched runtime"),
        ] {
            let reason = json::incompatible(&command_of(argv)).unwrap_or("");
            assert!(reason.contains(expected), "{reason}");
        }
    }

    #[test]
    fn json_allows_preparation_only_lifecycles() {
        for argv in [
            vec!["agit", "--json", "login"],
            vec!["agit", "--json", "login", "--complete", "SYNTHETIC-state"],
            vec!["agit", "--json", "rc", "start", "--detach"],
            vec!["agit", "--json", "run", "main", "--no-launch"],
            vec!["agit", "--json", "new", "--no-launch"],
            vec![
                "agit",
                "--json",
                "fork",
                "main",
                "-b",
                "copy",
                "--resume",
                "--no-launch",
            ],
            vec!["agit", "--json", "merge", "source", "--manual"],
            vec!["agit", "--json", "merge", "source", "--dry-run"],
        ] {
            assert!(
                json::incompatible(&command_of(argv)).is_none(),
                "unexpected rejection"
            );
        }
    }
}

#[cfg(test)]
mod terminal_error_tests {
    use super::{LoginRequired, terminal_error_code};
    use crate::ExitCode;
    use crate::domain::refs::NotFound;

    #[test]
    fn input_classification_retains_diagnostics_and_neutral_parsers() {
        for raw in [
            "",
            "alice/qa@main~bad",
            "alice/qa@main#0",
            "alice/qa@main#1.bad",
        ] {
            let neutral = crate::domain::refs::parse(raw).unwrap_err();
            let message = neutral.to_string();
            let chain = format!("{neutral:#}");
            assert_eq!(
                terminal_error_code(&neutral, ExitCode::Failure),
                ExitCode::Failure
            );
            let typed = crate::input_argument::<()>(Err(neutral)).unwrap_err();
            assert_eq!(typed.to_string(), message);
            assert_eq!(super::terminal_error_message(&typed), chain);
            let typed = crate::input_argument::<()>(Err(typed))
                .unwrap_err()
                .context("selected argument");
            assert_eq!(
                super::terminal_error_message(&typed),
                format!("selected argument: {chain}")
            );
            assert_eq!(
                terminal_error_code(&typed, ExitCode::Failure),
                ExitCode::Usage
            );
        }
        let error = crate::domain::repo::valid_name("not/a/name").unwrap_err();
        assert_eq!(
            terminal_error_code(&error, ExitCode::Precondition),
            ExitCode::Precondition
        );
        let error = crate::adapter::normalize("not-a-runtime").unwrap_err();
        assert_eq!(
            terminal_error_code(&error, ExitCode::Failure),
            ExitCode::Failure
        );
        let error = super::parse_slug("bad-slug").unwrap_err();
        assert_eq!(
            terminal_error_code(&error, ExitCode::Precondition),
            ExitCode::Precondition
        );
    }

    #[test]
    fn explicit_input_keeps_stronger_causes_and_request_configuration_keeps_usage() {
        for (error, code) in [
            (
                anyhow::Error::new(LoginRequired {
                    hub: "https://hub.example.test".into(),
                    pending: false,
                }),
                ExitCode::Auth,
            ),
            (anyhow::Error::new(NotFound("absent".into())), ExitCode::Ref),
            (
                anyhow::Error::new(super::InteractionRequired("select a candidate".into())),
                ExitCode::Interactive,
            ),
        ] {
            let error = crate::input_argument::<()>(Err(error))
                .unwrap_err()
                .context("input context");
            assert_eq!(terminal_error_code(&error, ExitCode::Failure), code);
        }
        let io = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "owned local I/O failure",
        );
        let error = crate::input_argument::<()>(Err(anyhow::Error::new(io))).unwrap_err();
        assert!(error.downcast_ref::<std::io::Error>().is_some());
        let configuration = anyhow::anyhow!("invalid owned Hub configuration")
            .context(crate::hub::client::RequestConfiguration);
        let configuration = super::remote_request::<()>(Err(configuration)).unwrap_err();
        assert_eq!(
            terminal_error_code(&configuration, ExitCode::Failure),
            ExitCode::Usage
        );
        assert!(!configuration.is::<super::RemoteRequest>());
        let auth = anyhow::Error::new(LoginRequired {
            hub: "https://hub.example.test".into(),
            pending: false,
        })
        .context(crate::hub::client::RequestConfiguration);
        assert_eq!(
            terminal_error_code(&auth, ExitCode::Failure),
            ExitCode::Auth
        );
        for message in [
            "invalid argument",
            "HTTP 401",
            "cannot open file",
            "ref is missing",
        ] {
            let error = anyhow::anyhow!(message).context("operation failed");
            assert_eq!(
                terminal_error_code(&error, ExitCode::Failure),
                ExitCode::Failure
            );
            assert_eq!(super::terminal_error_message(&error), format!("{error:#}"));
        }
    }

    #[test]
    fn remote_request_context_preserves_authentication_and_does_not_classify_by_words() {
        let mut busy =
            crate::hub::client::ApiError::for_test(503, "resource temporarily unavailable");
        busy.kind = "repository_unavailable".into();
        assert_eq!(
            terminal_error_code(&busy.into(), ExitCode::Failure),
            ExitCode::Network
        );
        let error = super::remote_request::<()>(Err(anyhow::Error::new(LoginRequired {
            hub: "https://hub.example.test".into(),
            pending: false,
        })))
        .unwrap_err();
        assert_eq!(terminal_error_code(&error, ExitCode::Usage), ExitCode::Auth);
        for message in ["HTTP 401", "Authentication failed", "remote request failed"] {
            let error = anyhow::Error::msg(message);
            assert_eq!(
                terminal_error_code(&error, ExitCode::Usage),
                ExitCode::Usage
            );
            let error = super::remote_request::<()>(Err(error)).unwrap_err();
            assert_eq!(
                terminal_error_code(&error, ExitCode::Usage),
                ExitCode::Network
            );
        }
    }

    #[test]
    fn missing_refs_keep_their_category_through_context() {
        for fallback in [ExitCode::Usage, ExitCode::Failure, ExitCode::Precondition] {
            let error = anyhow::Error::new(NotFound("absent".into()));
            assert_eq!(terminal_error_code(&error, fallback), ExitCode::Ref);
            let error = error
                .context("selecting a tag target")
                .context("tag failed");
            assert_eq!(terminal_error_code(&error, fallback), ExitCode::Ref);
        }
    }

    #[test]
    fn reference_wording_and_unknown_errors_keep_the_callers_fallback() {
        for fallback in [ExitCode::Usage, ExitCode::Failure, ExitCode::Network] {
            for message in [
                NotFound("absent".into()).to_string(),
                "unknown failure".into(),
            ] {
                let error = anyhow::Error::msg(message).context("selecting a tag target");
                assert_eq!(terminal_error_code(&error, fallback), fallback);
            }
        }
    }

    #[test]
    fn authentication_takes_precedence_over_a_reference_context() {
        let error = anyhow::Error::new(LoginRequired {
            hub: "https://hub.example.test".into(),
            pending: false,
        })
        .context(NotFound("absent".into()))
        .context("selecting a tag target");
        assert!(crate::domain::refs::is_not_found(&error));
        assert_eq!(terminal_error_code(&error, ExitCode::Usage), ExitCode::Auth);
    }
}
