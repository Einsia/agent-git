//! AgentGit hub HTTP client.
//!
//! # The hub address
//!
//! The default is the public hub (`config::DEFAULT_HUB_URL`): it works as soon as it is
//! installed, with no environment variable to set first. A self-hosted instance or local
//! development overrides it with `AGIT_HUB_URL`:
//!
//! ```bash
//! AGIT_HUB_URL=http://127.0.0.1:8177 agit push    # a hub started locally
//! AGIT_HUB_URL=https://hub.corp.com  agit push    # self-hosted
//! ```
//!
//! Credentials are stored per address, so moving between hubs does not mean signing in again.
//!
//! # The server answers "which agent this repo picks up"
//!
//! No file in the code repo records the binding. `agit clone` with no argument calls
//! `/api/agents/for-repo` and lets the server look it up in reverse; the server intersects that
//! against **the scope the current user may access** and returns a candidate list.

pub(crate) mod activity;
pub mod catalog;
pub mod client;
/// The git subprocesses that talk to the hub (`clone` / `fetch` / `push`): they inject the
/// bearer token.
pub mod git;
/// The repo-local, immutable pin of the remote identity.
pub mod identity;
mod json_response;
pub mod privacy;
pub(crate) mod project_publication;
pub(crate) mod rc_projects;
/// Session reuse receipts that `agit run` sends when it starts from a session.
pub mod reuse;
pub(crate) mod transport;
/// The device's workspace and its folder projects, for `agit rc start --here`.
pub(crate) mod workspaces;

pub use client::Client;

use serde::{Deserialize, Serialize};

/// One PR.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pr {
    pub id: u64,
    /// `owner/repo:branch`.
    pub source: String,
    pub target_branch: String,
    /// open / merged / stale / closed.
    pub state: String,
    #[serde(default)]
    pub title: Option<String>,
    /// The merge_summary on the proposing commit, if there is one.
    #[serde(default)]
    pub summary: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PrMergeResponse {
    /// fast-forward / mechanical-merge / adopt.
    pub mode: String,
}

/// My identity inside an org (`GET /api/orgs/{org}`; the hub answers 404 when I am not a member).
#[derive(Debug, Clone, Deserialize)]
pub struct OrgView {
    pub name: String,
    /// `owner` / `member`.
    #[serde(default)]
    pub role: String,
    /// Whether I may create a private repository under the org; members may while its owners
    /// allow it. A Hub that predates member privileges omits it, and there only an owner creates.
    #[serde(default)]
    pub can_create_private_repositories: Option<bool>,
    /// What every member may do in every repository of the org: `none`, `read` or `write`. A Hub
    /// without the base permission omits it, and there membership alone reads nothing.
    #[serde(default)]
    pub base_permission: Option<String>,
}

impl OrgView {
    pub fn creates_repositories(&self) -> bool {
        self.can_create_private_repositories
            .unwrap_or(self.role == "owner")
    }

    /// Whether every member reads the org's private repositories.
    pub fn members_read(&self) -> bool {
        matches!(self.base_permission.as_deref(), Some("read" | "write"))
    }
}

/// A pending username invitation grants membership only after the recipient accepts it.
#[derive(Debug, Deserialize, Serialize)]
pub struct OrgInvitation {
    pub org: String,
    pub username: String,
    pub role: String,
    pub expires_at: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct OrgInvitationResult {
    pub invitation: OrgInvitation,
    pub created: bool,
}

/// A team in an organization, as `GET /api/orgs/{org}/teams` shows it to a member.
#[derive(Debug, Clone, Deserialize)]
pub struct TeamView {
    pub name: String,
    #[serde(default)]
    pub members: Vec<TeamMember>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TeamMember {
    pub username: String,
}

/// The answer to one push-permission probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushAccess {
    Writable,
    ReadOnly,
    Missing,
}

impl PushAccess {
    /// How to read the status code of `info/refs?service=git-receive-pack`: 200 passed the write
    /// gate; 403 knows who you are but does not let you write; 404 means there is no such agent,
    /// **or there is one and you may not write to it** — the hub's write gate deliberately
    /// answers both cases with the same sentence, so that it does not leak whether an agent
    /// exists.
    /// `Missing` therefore says only "this step did not allow it"; whether the agent exists has to
    /// be asked separately. Any other status code is none of these three answers and is left to
    /// the caller as an error.
    pub fn from_status(status: u16) -> Option<PushAccess> {
        match status {
            200 => Some(PushAccess::Writable),
            403 => Some(PushAccess::ReadOnly),
            404 => Some(PushAccess::Missing),
            _ => None,
        }
    }
}

/// The push-access probe refused writing to a destination: [`PushAccess::ReadOnly`] (403) or
/// [`PushAccess::Missing`] (404). The refusal stays a value, so a caller can still tell the two
/// apart once the status is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteRefused(pub PushAccess);

impl std::fmt::Display for WriteRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("publication write authority is unavailable")
    }
}

impl std::error::Error for WriteRefused {}

/// One agent on the hub.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteAgent {
    /// The remote identity, unchanged by a rename or by a delete and a rebuild under the same
    /// name.
    pub agent_id: String,
    pub owner: String,
    pub name: String,
    /// The git clone URL.
    pub clone_url: String,
    #[serde(default)]
    pub visibility: String,
    #[serde(default)]
    pub session_count: usize,
    #[serde(default)]
    pub updated_at: Option<String>,
    /// The opening prompt of the most recent session, for telling candidates apart in a list.
    #[serde(default)]
    pub last_gist: Option<String>,
}

impl RemoteAgent {
    /// The `<owner>/<name>` form.
    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    pub fn is_public(&self) -> bool {
        self.visibility == "public"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SecretRuleFinding {
    pub id: String,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublicationFindings {
    pub suspected_secrets: u64,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub rules: Vec<SecretRuleFinding>,
    pub complete: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SecretFindingLocation {
    pub rule: String,
    pub file: String,
    pub line: usize,
    pub redacted: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PublicationSnapshot {
    pub refs_digest: String,
    pub ruleset_digest: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PreparePublicResponse {
    pub intent_id: String,
    pub expires_at: String,
    pub confirmation_phrase: String,
    pub snapshot: PublicationSnapshot,
    pub findings: PublicationFindings,
    #[serde(default)]
    pub finding_locations: Vec<SecretFindingLocation>,
    pub warning: String,
}

/// A sign-in request.
#[derive(Debug, Serialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

/// The sign-in response: a token pair plus the account.
#[derive(Debug, Deserialize)]
pub struct LoginResponse {
    #[serde(default)]
    pub account_id: Option<String>,
    pub username: String,
    #[serde(default)]
    pub email: Option<String>,
    pub access_token: String,
    pub access_expires_at: String,
    pub refresh_token: String,
    pub refresh_expires_at: String,
}

/// The refresh response (no username).
#[derive(Debug, Deserialize)]
pub struct TokenPair {
    pub access_token: String,
    pub access_expires_at: String,
    pub refresh_token: String,
    pub refresh_expires_at: String,
}

/// Publish an agent (it is named at the first publish).
#[derive(Debug, Serialize)]
pub struct PublishRequest {
    /// The agent name. **This is the only moment the user has to name anything** — the name means
    /// something only here.
    pub name: String,
    /// Which namespace to create it under. `None` is the caller themself; an org repo carries the
    /// org name, and the server decides from membership whether it may be created.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Visibility is sent explicitly so server defaults cannot widen the audience chosen locally.
    pub public: bool,
    /// The code repo origins these sessions touch, for the server to build its reverse-lookup
    /// index on.
    #[serde(default)]
    pub repo_origins: Vec<String>,
    /// Refuse a repository that already has this name instead of answering with it (409): sent
    /// when the caller decided to create the repository, so that decision never publishes into
    /// one that exists by the time it is carried out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub expect_new: bool,
}

#[derive(Debug, Deserialize)]
pub struct PublishResponse {
    /// The immutable remote identity of the new copy.
    pub agent_id: String,
    /// Immutable source identity for copy responses. A fresh publish has no
    /// source; copy callers must require this to match what they fenced.
    #[serde(default)]
    pub forked_from: Option<String>,
    pub owner: String,
    pub name: String,
    /// The git URL to push to.
    pub push_url: String,
    /// The web link, the one shown to the user.
    pub web_url: String,
}
/// Share a session.
#[derive(Debug, Serialize)]
pub struct ShareRequest {
    pub format_version: u32,
    /// Sanitized selected records, optionally encrypted with a key in the link fragment.
    pub payload: String,
    #[serde(default)]
    pub encrypted: bool,
    pub expire_seconds: i64,
    #[serde(default)]
    pub max_views: Option<u32>,
    /// Password protection (the server stores the hash, never the plaintext).
    #[serde(default)]
    pub password_hash: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ShareResponse {
    #[serde(default)]
    pub format_version: Option<u32>,
    pub slug: String,
    pub url: String,
    #[serde(default)]
    pub expires_at: Option<String>,
}

/// One repository invitation link as the hub describes it. The token is never part of it.
#[derive(Debug, Deserialize)]
pub struct RepositoryInvitation {
    pub id: String,
    pub role: String,
    #[serde(default)]
    pub created_by: String,
    #[serde(default)]
    pub created_at: String,
}

/// A freshly minted invitation. The hub stores only the token's digest, so this answer is the
/// only place the token ever appears; losing it means minting another link.
#[derive(Debug, Deserialize)]
pub struct CreatedInvitation {
    pub invitation: RepositoryInvitation,
    pub token: String,
}

/// How many sessions a repository holds, by who started them (`GET .../sessions/authors`): what a
/// session link opens is said with these counts before the link is made.
#[derive(Debug, Deserialize)]
pub struct SessionAuthors {
    pub authors: Vec<SessionAuthor>,
    /// Sessions nobody is recorded as starting; they count as someone else's.
    pub unattributed: u64,
    /// The listing stopped short, so the counts are a lower bound.
    pub truncated: bool,
}

#[derive(Debug, Deserialize)]
pub struct SessionAuthor {
    pub username: String,
    pub count: u64,
}

/// One session hit. The fields correspond to `SessionHit` in the hub's `search/scan.rs`.
///
/// **One row per session**, not one per event: the same word can occur dozens of times inside one
/// session, and returning each occurrence turns a search into a screenful of the same session.
/// `other_hits` is how many more there are in this session.
#[derive(Debug, Deserialize)]
pub struct SearchHit {
    pub agent: String,
    pub session_id: String,
    /// The excerpt the hit landed in.
    pub excerpt: String,
    #[serde(default)]
    pub url: Option<String>,
    /// Quality signal: whether this attempt looks like it worked.
    ///
    /// `worked` / `failed` / `unknown`, and **`unknown` is the normal case** — the verdict is a
    /// heuristic read off the shape of the transcript (was the same question asked again, did it
    /// end in a change that landed), and with no signal it honestly says it does not know instead
    /// of guessing one: the user would go and act on an approach that in fact failed.
    ///
    /// An old hub returns `null`, so the type stays `Option`.
    #[serde(default)]
    pub outcome: Option<String>,
    /// How hard that verdict is: `low` / `medium` / `high`. `high` never occurs.
    #[serde(default)]
    pub confidence: Option<String>,
    /// The test, in plain words. **Whatever shows `outcome` must be able to show this next to
    /// it** — a worked-or-failed label with no grounds behind it makes the user act on a guess.
    #[serde(default)]
    pub outcome_reason: Option<String>,

    // ── The fields below exist only in the newer protocol. An old hub does not return them, so
    //    they are all `default`: a missing field must not become a parse failure when a new CLI
    //    talks to an old hub.
    /// Which kind of event the hit landed on: prompt / reply / tool / edit / summary.
    ///
    /// This is where this search differs from grep — "someone asked about it" and "someone
    /// actually ran it" are two different things.
    #[serde(default)]
    pub scope: Option<String>,
    /// The hit comes from a compact summary: that sentence is the compactor's paraphrase, not
    /// something anyone actually said.
    #[serde(default)]
    pub secondhand: bool,
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub turns: usize,
    /// How many more hits in this session are not shown.
    #[serde(default)]
    pub other_hits: usize,
    #[serde(default)]
    pub timestamp: Option<String>,
    /// The line number of the hit event in the raw transcript, for going back to the original for
    /// detail — the intermediate representation (IR) is a lossy projection.
    #[serde(default)]
    pub line: Option<usize>,
    /// How many sessions this row stands for, itself included. `1` or `0` (an old hub) = nothing
    /// was collapsed.
    ///
    /// When several people fall into the same pit the hub converges them into one row, so one
    /// result can stand for several sessions.
    #[serde(default)]
    pub group_size: usize,
    /// The sessions that were collapsed away, in `<agent>/<session_id>` form.
    #[serde(default)]
    pub grouped: Vec<String>,
}

/// The paged search envelope (`GET /api/search/{kind}`).
///
/// Generic rather than one struct per category: `total` / `page` / `per` / `incomplete` /
/// `unknown` mean the same thing for every category, and copying them out once per category only
/// makes "changed one, forgot the others" possible.
#[derive(Debug, Deserialize)]
// `#[serde(default)]` on `items` makes the derive infer a `T: Default` bound (it propagates
// conservatively from the field type `Vec<T>`), and a hit type has no reason to be `Default`.
// This hard-codes the bound to the one actually needed.
#[serde(bound(deserialize = "T: serde::de::DeserializeOwned"))]
pub struct SearchPage<T> {
    /// A server-confirmed corpus predicate; absence cannot acknowledge a requested restriction.
    #[serde(default)]
    pub applied_scope: Option<String>,
    /// The category in effect. From it the client confirms that the word it asked for was
    /// recognized.
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub applied_filters: SearchFilters,
    /// Total hits. **For the sessions category this can be a lower bound**; see `incomplete`.
    pub total: usize,
    #[serde(default)]
    pub page: usize,
    #[serde(default)]
    pub per: usize,
    #[serde(default)]
    pub items: Vec<T>,
    /// The server returned a partial result without identifying the cause.
    ///
    /// This must be passed on to the user, never swallowed: silently handing back a truncated
    /// number reads as "searched, nothing there" — and what this feature is for is deciding from
    /// it whether a piece of work has to be redone.
    #[serde(default)]
    pub incomplete: bool,
    /// Qualifiers that were not recognized. `runtim:codex` (one letter mistyped) shows up here
    /// and is still searched as an ordinary word — it is reported so the user sees it, not to
    /// fail the query.
    #[serde(default)]
    pub unknown: Vec<String>,
    /// The body terms parsed out, with the qualifiers stripped.
    #[serde(default)]
    pub terms: Vec<String>,
}

/// Filters over the selected saved session version, independently of transcript event time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchFilters {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
}

impl SearchFilters {
    pub fn active(&self) -> bool {
        self.code_origin.is_some()
            || self.author.is_some()
            || self.since.is_some()
            || self.before.is_some()
    }

    pub fn normalized(&self) -> crate::Result<Self> {
        anyhow::ensure!(
            self.code_origin.as_deref().is_none_or(valid_code_origin),
            "code origin must be credential-free with an explicit host and path"
        );
        use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
        let time = |raw: &str| -> crate::Result<DateTime<Utc>> {
            DateTime::parse_from_rfc3339(raw)
                .map(|t| t.with_timezone(&Utc))
                .or_else(|_| {
                    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
                        .map(|d| d.and_hms_opt(0, 0, 0).expect("midnight exists").and_utc())
                })
                .map_err(|_| {
                    anyhow::anyhow!(
                        "time filters require YYYY-MM-DD (UTC) or RFC3339 with a timezone"
                    )
                })
        };
        let author = self.author.as_ref().map(|s| s.trim().to_lowercase());
        anyhow::ensure!(
            !author
                .as_ref()
                .is_some_and(|s| s.is_empty() || s.len() > 512 || s.chars().any(char::is_control)),
            "--author requires a name or email without control characters (at most 512 bytes)"
        );
        let since = self.since.as_deref().map(time).transpose()?;
        let before = self.before.as_deref().map(time).transpose()?;
        anyhow::ensure!(
            since.zip(before).is_none_or(|(start, end)| start < end),
            "--since must be earlier than --before"
        );
        Ok(Self {
            code_origin: self.code_origin.clone(),
            author,
            since: since.map(|t| t.to_rfc3339_opts(SecondsFormat::AutoSi, true)),
            before: before.map(|t| t.to_rfc3339_opts(SecondsFormat::AutoSi, true)),
        })
    }
}

/// One agent hit.
#[derive(Debug, Deserialize)]
pub struct AgentHit {
    pub owner: String,
    pub name: String,
    pub slug: String,
    pub visibility: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub fork: bool,
    #[serde(default)]
    pub size_bytes: i64,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub url: Option<String>,
}

/// One PR hit.
#[derive(Debug, Deserialize)]
pub struct PrHit {
    pub number: i64,
    pub agent: String,
    #[serde(default)]
    pub title: Option<String>,
    pub state: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub target_branch: String,
    #[serde(default)]
    pub created_by: String,
    #[serde(default)]
    pub updated_at: String,
    /// Which field the hit landed in: title / message / summary. `summary` is agent-generated.
    #[serde(default)]
    pub matched_in: Vec<String>,
    #[serde(default)]
    pub url: Option<String>,
}

/// One people hit. Users and orgs are merged into one category — someone searching for a name
/// does not have to know first which of the two it is.
#[derive(Debug, Deserialize)]
pub struct PersonHit {
    pub name: String,
    /// `user` or `org`.
    pub kind: String,
    /// The number of agents **visible to the current caller**, not the total.
    #[serde(default)]
    pub agents: i64,
    #[serde(default)]
    pub url: Option<String>,
}

/// How many hits each category has (`GET /api/search/counts`).
#[derive(Debug, Deserialize)]
pub struct SearchCounts {
    pub sessions: usize,
    pub agents: i64,
    pub prs: i64,
    pub people: i64,
    /// Whether the sessions number is a lower bound.
    #[serde(default)]
    pub sessions_incomplete: bool,
}

/// `GET /api/auth/me`: the current account as the server sees it.
#[derive(Debug, Clone, Deserialize)]
pub struct Me {
    #[serde(default)]
    pub account_id: Option<String>,
    pub username: String,
    #[serde(default)]
    pub email: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Health {
    pub status: String,
    #[serde(default)]
    pub version: Option<String>,
}

/// What one Git push request may carry, as the Hub publishes it at `GET /api/hub/config`.
///
/// The Hub refuses a request past either bound, so a publication larger than them is delivered in
/// several fast-forward requests. A Hub that publishes no limits is planned for with the bounds it
/// enforced by default before it published them; planning by a larger bound would make the first
/// request of a long session fail there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushLimits {
    /// Commits one request may introduce that the Hub has not accepted before.
    pub max_new_commits: usize,
    /// Largest body one Git smart HTTP request may carry.
    pub max_request_bytes: u64,
}

impl PushLimits {
    /// The bounds of a Hub that publishes none.
    pub const UNPUBLISHED: Self = Self {
        max_new_commits: 512,
        max_request_bytes: 128 * 1024 * 1024,
    };
}

#[derive(Deserialize)]
pub(crate) struct HubConfig {
    #[serde(default)]
    limits: Option<PublishedLimits>,
    #[serde(default)]
    capabilities: Option<PublishedCapabilities>,
}

#[derive(Deserialize)]
struct PublishedCapabilities {
    #[serde(default)]
    git_fetch_scope: Vec<u32>,
    #[serde(default)]
    git_fetch_version: Vec<u32>,
    #[serde(default)]
    publication_planned_refs: bool,
    /// Versions of the carried-record proof the Hub accepts a declaration of.
    #[serde(default)]
    carried_records_proof: Vec<String>,
}

/// The header with which a client declares it ran the carried-record proof on what it publishes.
pub(crate) const CARRIED_RECORDS_PROOF_HEADER: &str = "x-agentgit-carried-records-proof";

/// The proof this client runs, as declared in [`CARRIED_RECORDS_PROOF_HEADER`].
pub(crate) const CARRIED_RECORDS_PROOF: &str = "v1";

#[derive(Deserialize)]
struct PublishedLimits {
    #[serde(default)]
    push: Option<PublishedPushLimits>,
}

#[derive(Deserialize)]
struct PublishedPushLimits {
    max_new_commits: u64,
    max_request_bytes: u64,
}

impl HubConfig {
    pub(crate) fn accepts_fetch_version(&self) -> bool {
        self.accepts_fetch_scope()
            && self
                .capabilities
                .as_ref()
                .is_some_and(|capabilities| capabilities.git_fetch_version.contains(&1))
    }

    pub(crate) fn accepts_fetch_scope(&self) -> bool {
        self.capabilities
            .as_ref()
            .is_some_and(|capabilities| capabilities.git_fetch_scope.contains(&1))
    }

    pub(crate) fn accepts_planned_refs(&self) -> bool {
        self.capabilities
            .as_ref()
            .is_some_and(|capabilities| capabilities.publication_planned_refs)
    }

    pub(crate) fn accepts_carried_records_proof(&self) -> bool {
        self.capabilities.as_ref().is_some_and(|capabilities| {
            capabilities
                .carried_records_proof
                .iter()
                .any(|version| version == CARRIED_RECORDS_PROOF)
        })
    }

    pub(crate) fn push_limits(&self) -> anyhow::Result<PushLimits> {
        let Some(push) = self.limits.as_ref().and_then(|limits| limits.push.as_ref()) else {
            return Ok(PushLimits::UNPUBLISHED);
        };
        anyhow::ensure!(
            push.max_new_commits > 0 && push.max_request_bytes > 0,
            "the hub publishes an empty push limit"
        );
        Ok(PushLimits {
            max_new_commits: usize::try_from(push.max_new_commits).unwrap_or(usize::MAX),
            max_request_bytes: push.max_request_bytes,
        })
    }
}

/// The latest CLI version the hub hands down (`GET /api/cli/version`).
///
/// `version` takes part in the semver comparison and answers "is this the one I should upgrade
/// to"; `commit` is the identity underneath that tag; `repo` builds the release asset URL.
/// A hub old enough to lack this endpoint gives the caller an ApiError(404) — self-upgrade being
/// silently absent against an old self-hosted hub is the right shape.
#[derive(Debug, Clone, Deserialize)]
pub struct CliVersion {
    pub version: String,
    pub tag: String,
    #[serde(default)]
    pub commit: String,
    #[serde(default)]
    pub repo: String,
    /// The release / tag page URL.
    #[serde(default)]
    pub url: String,
    /// Non-empty = upgrade through the npm registry (platform subpackage + SRI check); empty =
    /// GitHub release.
    #[serde(default)]
    pub npm_package: String,
    #[serde(default)]
    pub stale: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_api_shapes_require_the_immutable_id() {
        let agent: RemoteAgent = serde_json::from_str(
            r#"{"agent_id":"00000000-0000-0000-0000-000000000001","owner":"me","name":"photo","clone_url":"https://hub/me/photo.git"}"#,
        )
        .unwrap();
        assert_eq!(agent.agent_id, "00000000-0000-0000-0000-000000000001");
        assert!(
            serde_json::from_str::<RemoteAgent>(
                r#"{"owner":"me","name":"photo","clone_url":"https://hub/me/photo.git"}"#
            )
            .is_err(),
            "old slug-only responses must not silently become trusted identities"
        );

        let created: PublishResponse = serde_json::from_str(
            r#"{"agent_id":"00000000-0000-0000-0000-000000000002","owner":"me","name":"photo","push_url":"https://hub/me/photo.git","web_url":"https://hub/@me/photo"}"#,
        )
        .unwrap();
        assert_eq!(created.agent_id, "00000000-0000-0000-0000-000000000002");
        assert!(created.forked_from.is_none());

        let copy: PublishResponse = serde_json::from_str(
            r#"{"agent_id":"00000000-0000-0000-0000-000000000002","forked_from":"00000000-0000-0000-0000-000000000001","owner":"me","name":"photo","push_url":"https://hub/me/photo.git","web_url":"https://hub/@me/photo"}"#,
        )
        .unwrap();
        assert_eq!(
            copy.forked_from.as_deref(),
            Some("00000000-0000-0000-0000-000000000001")
        );
    }
}

#[derive(Debug, thiserror::Error)]
#[error(
    "the Hub did not confirm --here; search results were withheld. Upgrade the Hub before relying on code-origin search"
)]
pub(crate) struct CodeOriginNotConfirmed;

pub(crate) fn valid_code_origin(value: &str) -> bool {
    if value.is_empty()
        || value.len() > 4096
        || !value.is_ascii()
        || value
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || b"?#%\\".contains(&b))
    {
        return false;
    }
    let (authority, path, ssh, uri) = if let Some((scheme, rest)) = value.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git") {
            return false;
        }
        let Some((authority, path)) = rest.split_once('/') else {
            return false;
        };
        (authority, path, scheme == "ssh", true)
    } else {
        let Some((authority, path)) = value.split_once(':') else {
            return false;
        };
        if authority.len() == 1 {
            return false;
        }
        (authority, path, true, false)
    };
    if path.is_empty()
        || path.split('/').any(|part| matches!(part, "." | ".."))
        || !path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-~@".contains(&b))
    {
        return false;
    }
    let host = if let Some((user, host)) = authority.split_once('@') {
        if !ssh
            || user.is_empty()
            || user.len() > 64
            || !user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return false;
        }
        host
    } else {
        authority
    };
    let (hostname, port) = if let Some(bracketed) = host.strip_prefix('[').filter(|_| uri) {
        let Some((ip, suffix)) = bracketed.split_once(']') else {
            return false;
        };
        if ip.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        let port = if suffix.is_empty() {
            None
        } else {
            let Some(port) = suffix.strip_prefix(':') else {
                return false;
            };
            Some(port)
        };
        (ip, port)
    } else {
        let (name, port) = if uri {
            host.split_once(':')
                .map_or((host, None), |(name, port)| (name, Some(port)))
        } else {
            (host, None)
        };
        if !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        {
            return false;
        }
        (name, port)
    };
    !hostname.is_empty()
        && port.is_none_or(|port| {
            !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && port.parse::<u16>().is_ok_and(|port| port > 0)
        })
}
