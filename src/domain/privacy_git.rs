//! Public Git history is built in an object store with no source-object alternates.
//!
//! Private cache keys bind original snapshots, projected bytes, policy, recipients and parents.
//! Initial plain selection normalizes source privacy metadata; accepted objects keep their bytes.

use super::{
    meta::{self, Meta},
    privacy::PrivacyPolicy,
    privacy_envelope::{PrivacyEnvelope, digest_json},
    privacy_paths::PathAliasStore,
    privacy_publication::{ProjectionReport, PublicationSnapshot},
    redact::Redactor,
    repo::{
        Repo,
        publication::{PublicationPlan, commit_parents},
    },
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Seek, Write},
    path::{Path, PathBuf},
};

const MAX_COMMIT: usize = 1024 * 1024;
#[cfg(test)]
const LEGACY_COMMIT_SUFFIX: &str = "author AgentGit Privacy <privacy@agentgit.local> 0 +0000\ncommitter AgentGit Privacy <privacy@agentgit.local> 0 +0000\n\nPrivacy-projected snapshot\n";

mod accepted;
#[cfg(test)]
mod accepted_tests;
#[cfg(test)]
mod commit_tests;
mod delivery;
pub(crate) mod local_prepare;
pub use local_prepare::entry as local_preparation_entry;
pub(crate) use local_prepare::reference as local_preparation_reference;
mod frozen;
pub(crate) mod hub_turns;
pub(crate) mod modes;
mod published;
#[cfg(test)]
mod published_events_tests;
#[cfg(test)]
mod receipt_tests;
pub mod sessions;
mod state;

#[derive(Debug, thiserror::Error)]
#[error(
    "accepted published commit {published} on branch {branch} is unavailable in this checkout's retained object cache"
)]
pub(crate) struct MissingAcceptedObjects {
    pub branch: String,
    pub published: String,
}

/// The accepted ledger is local bookkeeping that only agit writes, so no user command repairs
/// it; deleting it or publishing again could republish commits under new public ids. Its
/// refusal therefore asks for a report instead of naming a recovery.
#[derive(Debug, thiserror::Error)]
#[error(
    "this checkout's record of what it already published to the Hub is missing or does not match its commits, so agit cannot tell which commits are already public. Your local commits are unchanged. This is most likely a bug in agit, not something you did, and running the command again will not fix it. Keep this checkout as it is and report the problem with this message and the output of `agit status`"
)]
pub(crate) struct InconsistentAcceptedMapping;

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cache {
    version: u32,
    sessions: BTreeMap<String, String>,
    commits: BTreeMap<String, String>,
}

pub struct ProjectedHistory {
    repo: Repo,
    /// The repository whose privacy rules the publication was prepared under; [`Self::repo`] is a
    /// working copy of what is sent.
    source_root: std::path::PathBuf,
    source: PublicationPlan,
    branches: Vec<String>,
    plan: PublicationPlan,
    policy_digest: String,
    additional_policies: Vec<super::privacy::mandatory::MandatoryPolicy>,
    reports: Vec<ProjectionReport>,
    /// How many records this publication adds that keep parts the privacy check left out.
    left_out: usize,
    accepted_ledger: accepted::Ledger,
    candidates: BTreeMap<String, accepted::Candidate>,
    /// Boundary commits mapped under their own ids because the destination's advertisement
    /// reaches them; only these may leave their ancestry out of a candidate.
    held_boundary: BTreeSet<String>,
    /// [`super::privacy_receipt::tag_listing`] of the source's tags, read before `source` was
    /// frozen.
    source_tags: String,
    /// Local tags on session turns this publication does not send, each with why.
    left_out_tags: Vec<sessions::LeftOutTag>,
    /// The tags this publication sends on another commit than the local tag of the same name.
    published_tags: Vec<super::privacy_receipt::PublishedTag>,
    session_manifest: super::session_privacy::SessionPublicationManifest,
    #[cfg(test)]
    preparations: usize,
    _lock: crate::infra::local_state::HeldLock,
}

pub(crate) enum PreviewEntry<'a> {
    Snapshot(&'a serde_json::Value),
    File(&'a serde_json::Value),
}

impl ProjectedHistory {
    /// How many records this publication adds that keep parts the privacy check left out: too
    /// large to divide, or too many findings to finish.
    pub fn left_out_records(&self) -> usize {
        self.left_out
    }

    pub fn repo(&self) -> &Repo {
        &self.repo
    }
    pub fn plan(&self) -> &PublicationPlan {
        &self.plan
    }
    pub fn reports(&self) -> &[ProjectionReport] {
        &self.reports
    }

    pub fn policy_digest(&self) -> &str {
        &self.policy_digest
    }

    /// The source's tag listing this publication may be acknowledged with; see
    /// [`super::privacy_receipt::save_acknowledged_tags`].
    pub(crate) fn source_tags(&self) -> &str {
        &self.source_tags
    }

    /// Local tags on session turns this publication leaves out, with why.
    pub(crate) fn left_out_tags(&self) -> &[sessions::LeftOutTag] {
        &self.left_out_tags
    }

    /// The tags this publication sends on another commit than the local tag of the same name; see
    /// [`super::privacy_receipt::record_published_tags`].
    pub(crate) fn published_tags(&self) -> &[super::privacy_receipt::PublishedTag] {
        &self.published_tags
    }

    pub fn session_manifest(&self) -> &super::session_privacy::SessionPublicationManifest {
        &self.session_manifest
    }

    /// The local commit this publication sends as `branch`, as frozen before it was projected:
    /// what the Hub holds of the branch once it acknowledges it, whichever public commit stands
    /// for it there.
    pub(crate) fn source_head(&self, branch: &str) -> Option<&str> {
        let name = format!("refs/heads/{branch}");
        self.source
            .heads()
            .iter()
            .find(|head| head.name() == name)
            .map(|head| head.oid())
    }

    pub(crate) fn prepare_acceptance(&mut self) -> Result<()> {
        self.accepted_ledger
            .prepare(&self.candidates, &self.held_boundary)
    }

    pub(crate) fn confirm_acceptance(
        &mut self,
        report: &crate::hub::git::PublicationReport,
    ) -> Result<()> {
        self.accepted_ledger.confirm(&self.candidates, report)
    }

    /// Digest the public projections in publication order without incorporating private layers.
    pub fn public_digest(&self) -> Result<String> {
        self.public_digest_of(&self.session_preview()?)
    }

    fn public_digest_of(&self, snapshots: &[serde_json::Value]) -> Result<String> {
        let manifest = &self.session_manifest;
        digest_json(&json!({"manifest":manifest,"snapshots":snapshots}))
    }

    /// Save the actual public contents reviewed by the CLI; the private envelope stays ciphertext.
    pub fn write_preview(
        &self,
        destination: &serde_json::Value,
        source: &Repo,
        captured: &crate::hub::git::CapturedPublication,
    ) -> Result<std::path::PathBuf> {
        self.write_preview_with(destination, source, captured, |_| Ok(()))
    }

    pub(crate) fn write_preview_with(
        &self,
        destination: &serde_json::Value,
        source: &Repo,
        captured: &crate::hub::git::CapturedPublication,
        mut emit: impl FnMut(PreviewEntry<'_>) -> Result<()>,
    ) -> Result<std::path::PathBuf> {
        self.verify_source(source)?;
        let policy = effective_policy(source, &self.additional_policies)?;
        let snapshots = self.session_preview()?;
        for snapshot in &snapshots {
            emit(PreviewEntry::Snapshot(snapshot))?;
        }
        let path = self.repo.root().join(".git/publication-preview.json");
        let public_digest = self.public_digest_of(&snapshots)?;
        let summary = serde_json::to_string_pretty(
            &json!({"destination":destination,"policy":policy,"plan":self.plan,"public_digest":public_digest,"snapshots":snapshots,"session_manifest":self.session_manifest}),
        )?;
        // File entries stream after the summary, so the document never has to fit in memory.
        let body = summary
            .strip_suffix("\n}")
            .context("preview summary is not an object")?;
        let mut output = std::io::BufWriter::new(fs::File::create(&path)?);
        write!(output, "{body},\n  \"files\": [")?;
        let mut first = true;
        self.plain_file_preview(captured, |file| {
            output.write_all(if first { b"\n    " } else { b",\n    " })?;
            first = false;
            serde_json::to_writer(&mut output, &file)?;
            emit(PreviewEntry::File(&file))?;
            Ok(())
        })?;
        output.write_all(b"\n  ]\n}\n")?;
        output
            .into_inner()
            .map_err(|error| error.into_error())?
            .sync_all()?;
        Ok(path)
    }

    pub fn verify_source(&self, source: &Repo) -> Result<()> {
        self.source.verify(source, &self.branches)?;
        self.policy_check().verify()?;
        self.plan.verify(&self.repo, &self.branches)
    }

    /// What tells, just before each receive, whether this computer's privacy rules for the
    /// repository are still the ones this publication was prepared under.
    pub(crate) fn policy_check(&self) -> PolicyCheck {
        PolicyCheck {
            source_root: self.source_root.clone(),
            additional: self.additional_policies.clone(),
            digest: self.policy_digest.clone(),
        }
    }
}

/// Said when this computer's privacy rules for a repository changed after an upload was
/// prepared under them; a caller that sees it may prepare the whole upload again.
pub(crate) const POLICY_CHANGED: &str =
    "this computer's privacy settings for the repository changed while this was uploading";

/// The privacy rules a publication was prepared under. A receive sent after they changed would
/// carry content protected by rules the person has since replaced, so each receive checks them
/// first; the Hub cannot, since what it holds is whichever device declared last.
#[derive(Clone)]
pub(crate) struct PolicyCheck {
    source_root: std::path::PathBuf,
    additional: Vec<super::privacy::mandatory::MandatoryPolicy>,
    digest: String,
}

impl PolicyCheck {
    /// The rules of the repository at `source_root` as they stand now.
    #[cfg(test)]
    pub(crate) fn current(source_root: &std::path::Path) -> Result<Self> {
        Ok(Self {
            source_root: source_root.to_owned(),
            additional: Vec::new(),
            digest: effective_policy(&Repo::at(source_root), &[])?.digest()?,
        })
    }

    pub(crate) fn verify(&self) -> Result<()> {
        ensure!(
            effective_policy(&Repo::at(&self.source_root), &self.additional)?.digest()?
                == self.digest,
            "{POLICY_CHANGED}"
        );
        Ok(())
    }
}

/// Whether the Hub holds this checkout's head of `branch`: its copy, as this checkout last fetched
/// it, is the head or the public commit the Hub accepted for it; or, with no fetched copy, the
/// accepted publication record says the Hub acknowledged publishing the head. A push records that
/// acknowledgement and fetches nothing, so after the person's own push of a branch only the record
/// says the Hub holds it; read from a fetched copy alone, a branch the Hub took reads as never
/// uploaded and is pushed again. A fetched copy that is another commit says the Hub moved since.
pub fn hub_holds_head(repo: &Repo, branch: &str) -> bool {
    let tip = |reference: String| repo.git_opt(&["rev-parse", "--verify", "--quiet", &reference]);
    let local = tip(format!("refs/heads/{branch}"));
    let remote = tip(format!("refs/remotes/origin/{branch}"));
    if local == remote {
        return true;
    }
    let Some(local) = local else {
        return false;
    };
    let Ok(Some(identity)) = crate::hub::identity::read(repo) else {
        return false;
    };
    accepted::Ledger::open(repo, &identity)
        .ok()
        .is_some_and(|ledger| {
            ledger
                .get(branch, &local)
                .is_some_and(|entry| remote.as_ref().is_none_or(|remote| &entry.public == remote))
        })
}

/// Whether this checkout's accepted publication record names `commit`, as a local commit it
/// published or as a published one, on any branch. A checkout with no Hub identity has published
/// nothing.
pub fn ever_published(repo: &Repo, commit: &str) -> Result<bool> {
    let Some(identity) = crate::hub::identity::read(repo)? else {
        return Ok(false);
    };
    Ok(accepted::Ledger::open(repo, &identity)?
        .every_accepted()
        .any(|entry| entry.source == commit || entry.public == commit))
}

/// A checkout's accepted publication record, read once to answer for each of its branches. Read
/// per branch instead, a repository with many published sessions costs a Hub identity lookup and a
/// record read for every one of them. The second field says whether the record was read. A
/// checkout without its Hub identity pin has no record to read, and that says nothing about what
/// was published: the pin is optional, so it counts as unread, as a record that can't be read does.
pub struct Projections(Option<accepted::Ledger>, bool);

impl Projections {
    pub fn open(repo: &Repo) -> Self {
        match crate::hub::identity::read(repo) {
            Ok(Some(identity)) => match accepted::Ledger::open(repo, &identity) {
                Ok(ledger) => Self(Some(ledger), true),
                Err(_) => Self(None, false),
            },
            Ok(None) | Err(_) => Self(None, false),
        }
    }

    /// [`Projections::open`], with every Git read within `deadline`: `agit status` reads the
    /// record this way and must not wait on Git. Empty once the deadline has passed.
    #[cfg(feature = "cli")]
    pub(crate) fn open_within(repo: &Repo, deadline: crate::infra::local_git::Deadline) -> Self {
        match crate::hub::identity::read_within(repo, deadline) {
            Ok(Some(identity)) => match accepted::Ledger::open_within(repo, &identity, deadline) {
                Ok(ledger) => Self(Some(ledger), true),
                Err(_) => Self(None, false),
            },
            Ok(None) | Err(_) => Self(None, false),
        }
    }

    /// The local commits of `branch` the Hub accepted publications of, in no order; `None` when
    /// the record couldn't be read.
    #[cfg(feature = "cli")]
    pub(crate) fn accepted_sources(&self, branch: &str) -> Option<BTreeSet<String>> {
        if !self.1 {
            return None;
        }
        Some(
            self.0
                .as_ref()
                .map(|ledger| ledger.accepted_sources(&[branch.to_owned()]))
                .unwrap_or_default(),
        )
    }

    /// The local commit that the Hub's `public` commit on `branch` is the published projection
    /// of, from the accepted publication record. `None` when `public` is no projection of a local
    /// commit.
    pub fn source(&self, branch: &str, public: &str) -> Option<String> {
        self.0
            .as_ref()?
            .accepted(branch)
            .find(|entry| entry.public == public && entry.source != entry.public)
            .map(|entry| entry.source.clone())
    }

    /// Whether the Hub acknowledged publishing the local commit `head` on `branch`, as
    /// [`hub_holds_head`] counts it where this checkout fetched no copy of the branch.
    pub fn acknowledged(&self, branch: &str, head: &str) -> bool {
        self.0
            .as_ref()
            .is_some_and(|ledger| ledger.get(branch, head).is_some())
    }
}

/// Whether an accepted record is a plain publication anyone reading the branch sees, as a
/// bring-over of the Hub's turns records it too: no recipient's copy, no delivery.
fn plain_copy(entry: &accepted::Mapping) -> bool {
    entry.plain && entry.recipient.is_none() && !entry.delivered
}

/// The Hub commits the accepted record names as plain publications of `branch`'s local commits, each
/// as (public commit, local commit).
pub fn published_copies(repo: &Repo, branch: &str) -> Vec<(String, String)> {
    let Some(identity) = crate::hub::identity::read(repo).ok().flatten() else {
        return Vec::new();
    };
    let Ok(ledger) = accepted::Ledger::open(repo, &identity) else {
        return Vec::new();
    };
    ledger
        .accepted(branch)
        .filter(|entry| plain_copy(entry) && entry.public != entry.source)
        .map(|entry| (entry.public.clone(), entry.source.clone()))
        .collect()
}

/// The events the Hub's `public` commit on `branch` publishes, as (public event id, local event id)
/// pairs in LOG order, from the accepted publication record of a plain publication.
///
/// A plain publication keeps each record its rule keeps, in order, and leaves the others out; a
/// record it changes (protected text, a placeholder) keeps its place under another id. So the
/// public LOG names the source LOG's kept records one for one, and each pair is checked: the same
/// event, or the same record as its runtime names it, which protection never rewrites. `None`
/// when no accepted plain publication names `public`, or when any pair fails: then nothing says
/// which record a public event stands for, and nothing is guessed.
pub fn published_events(
    repo: &Repo,
    branch: &str,
    public: &str,
) -> Result<Option<Vec<(String, String)>>> {
    published_events_from(repo, &[repo], branch, public)
}

/// [`published_events`] with the Hub's commit `public` read from the first of `holders` that has
/// it: a merge source that grew from the Hub's copy holds that copy before the target has fetched
/// it. The accepted record and the local commit it names are `repo`'s.
pub fn published_events_from(
    repo: &Repo,
    holders: &[&Repo],
    branch: &str,
    public: &str,
) -> Result<Option<Vec<(String, String)>>> {
    use super::{publication_records, storage};
    let Some(identity) = crate::hub::identity::read(repo).ok().flatten() else {
        return Ok(None);
    };
    let ledger = accepted::Ledger::open(repo, &identity)?;
    let Some(source) = ledger
        .accepted(branch)
        .find(|entry| entry.public == public && plain_copy(entry))
        .map(|entry| entry.source.clone())
    else {
        return Ok(None);
    };
    let records = |holder: &Repo,
                   commit: &str|
     -> Result<Vec<(String, crate::domain::transcript::Envelope)>> {
        frozen::record_lines(&storage::materialize_at(
            holder.root(),
            commit,
            meta::LOG_FILE,
        )?)
        .into_iter()
        .map(|line| {
            let envelope = storage::parse_legacy_envelope_line(&line)?;
            Ok((storage::canonical_event_id(&line), envelope))
        })
        .collect()
    };
    let local = records(repo, &source)?;
    let Some(holder) = holders.iter().find(|holder| {
        holder
            .git_opt(&["cat-file", "-e", &format!("{public}^{{commit}}")])
            .is_some()
    }) else {
        return Ok(None);
    };
    let published = records(holder, public)?;
    let kept = publication_records::published_sequence(local.iter().map(|(_, envelope)| {
        (
            envelope.source.as_str(),
            envelope.session_id.as_str(),
            &envelope.content,
        )
    }));
    let kept = local
        .into_iter()
        .zip(&kept)
        .filter(|(_, kept)| kept.is_some())
        .map(|(record, _)| record)
        .collect::<Vec<_>>();
    Ok(paired(&kept, &published))
}

/// Each published event with the kept record it stands for, when every pair checks: the same
/// event, or the same record as its runtime names it. Equal counts alone prove nothing: a rule that
/// keeps one record more and another less shifts every pair after them.
fn paired(
    kept: &[(String, crate::domain::transcript::Envelope)],
    published: &[(String, crate::domain::transcript::Envelope)],
) -> Option<Vec<(String, String)>> {
    (kept.len() == published.len()
        && kept
            .iter()
            .zip(published)
            .all(|((local_id, local), (public_id, public))| {
                local_id == public_id || same_record(local, public)
            }))
    .then(|| {
        published
            .iter()
            .zip(kept)
            .map(|((public, _), (local, _))| (public.clone(), local.clone()))
            .collect()
    })
}

/// Whether two envelopes carry the same record as its runtime names it: a Claude Code record by
/// its `uuid` and `type`. Other runtimes name no record apart from its text, so only the same
/// event matches.
fn same_record(
    local: &crate::domain::transcript::Envelope,
    public: &crate::domain::transcript::Envelope,
) -> bool {
    fn named(envelope: &crate::domain::transcript::Envelope) -> Option<(&str, &str)> {
        Some((
            envelope.content["uuid"]
                .as_str()
                .filter(|uuid| !uuid.is_empty())?,
            envelope.content["type"].as_str()?,
        ))
    }
    local.source == "claude-code"
        && local.source == public.source
        && local.session_id == public.session_id
        && named(local).is_some()
        && named(local) == named(public)
}

/// Destination refs publications to `identity` leave out because the Hub refused them as
/// withdrawn (see `accepted::Ledger::withheld`).
pub(crate) fn withheld_refs(
    source: &Repo,
    identity: &crate::hub::identity::RemoteIdentity,
) -> Result<BTreeSet<String>> {
    Ok(accepted::Ledger::open(source, identity)?.withheld().clone())
}

/// Record refs the Hub refused as withdrawn, so later publications to `identity` leave them out.
pub(crate) fn withhold_refs(
    source: &Repo,
    identity: &crate::hub::identity::RemoteIdentity,
    refs: &[String],
) -> Result<()> {
    accepted::Ledger::open(source, identity)?.withhold(refs)
}

/// Destination refs automatic publications to `identity` leave out because the Hub refused a
/// snapshot of theirs for holding more event entries than it reads, each with the limit the Hub
/// named (see `accepted::Ledger::oversized`).
pub(crate) fn oversized_refs(
    source: &Repo,
    identity: &crate::hub::identity::RemoteIdentity,
) -> Result<BTreeMap<String, u64>> {
    Ok(accepted::Ledger::open(source, identity)?
        .oversized()
        .clone())
}

/// Record refs the Hub refused for holding more than `limit` event entries in a snapshot.
pub(crate) fn mark_oversized(
    source: &Repo,
    identity: &crate::hub::identity::RemoteIdentity,
    refs: &[String],
    limit: u64,
) -> Result<()> {
    accepted::Ledger::open(source, identity)?.mark_oversized(refs, limit)
}

/// Forget that the Hub refused these refs as oversized, once it has accepted them.
pub(crate) fn clear_oversized(
    source: &Repo,
    identity: &crate::hub::identity::RemoteIdentity,
    refs: &[String],
) -> Result<()> {
    accepted::Ledger::open(source, identity)?.clear_oversized(refs)
}

/// Whether the snapshot at `commit` holds more than `limit` entries under `events/`, counted as
/// the Hub counts them: every tree and every blob below it.
pub(crate) fn event_entries_exceed(repo: &Repo, commit: &str, limit: u64) -> Result<bool> {
    let events = format!("{commit}:{}", meta::EVENTS_DIR);
    if repo
        .git_opt(&["cat-file", "-t", &events])
        .is_none_or(|kind| kind.trim() != "tree")
    {
        return Ok(false);
    }
    let listing = repo.git_bytes_result(&["ls-tree", "-r", "-t", "-z", &events])?;
    let entries = listing.iter().filter(|byte| **byte == 0).count();
    Ok(u64::try_from(entries).unwrap_or(u64::MAX) > limit)
}

/// Let publications to `identity` plan these refs again, as when the person names one explicitly.
pub(crate) fn release_refs(
    source: &Repo,
    identity: &crate::hub::identity::RemoteIdentity,
    refs: &[String],
) -> Result<()> {
    accepted::Ledger::open(source, identity)?.release(refs)
}

/// A retained receipt selects an immutable generated snapshot, independently of current refs.
pub(crate) fn receipt_session_id(
    source: &Repo,
    receipt: &super::privacy_receipt::PublicationReceipt,
) -> Result<String> {
    let (repo, _lock) = receipt_cache(source, receipt)?;
    if receipt.mode == super::privacy_receipt::PublicationMode::SessionPlain {
        let metadata = super::storage::metadata_local(repo.root(), &receipt.published)?;
        ensure!(
            metadata.is_session_line()
                && Some(&metadata.session) == receipt.projected_session_id.as_ref()
                && metadata.session_privacy.as_ref().is_none_or(
                    |privacy| privacy.scheme == super::session_privacy::SessionScheme::Plain
                ),
            "plain session receipt differs from its accepted metadata"
        );
        return Ok(metadata.session);
    }
    let commit = read(
        &repo,
        &["cat-file", "commit", &receipt.published],
        MAX_COMMIT,
    )?;
    let parents = commit_parents(&commit)?;
    let snapshot = published::reuse(&repo, &repo, &receipt.published, &parents)?;
    ensure!(
        Some(snapshot.policy_digest.as_str()) == receipt.policy_digest.as_deref()
            && meta::is_bare_id(&snapshot.session_id),
        "retained publication policy or session identity is invalid"
    );
    Ok(snapshot.session_id)
}

/// The store holding the generated history a receipt names, with its shared lock.
pub(crate) fn receipt_store(
    source: &Repo,
    receipt: &super::privacy_receipt::PublicationReceipt,
) -> Result<(Repo, crate::infra::local_state::HeldLock)> {
    receipt_cache(source, receipt)
}

/// Only authenticated, accepted mappings may translate private points for Hub bookkeeping.
/// Prepared candidates and ambiguous cross-branch projections cannot authorize disclosure.
pub(crate) fn accepted_session_identity(
    source: &Repo,
    branch: Option<&str>,
    commit: &str,
    identity: &crate::hub::identity::RemoteIdentity,
) -> Result<Option<(String, String)>> {
    let ledger = accepted::Ledger::open(source, identity)?;
    Ok(ledger
        .selected(branch, commit)?
        .map(|mapping| (mapping.public_session.clone(), mapping.public.clone())))
}

/// The repository's publication lock, by the name an error gives it when it stays held past the
/// wait. An upload holds it exclusively while it prepares its snapshots, for as long as its
/// sessions take, and readers of a publication store hold it shared. Every taker waits a bounded
/// time ([`crate::infra::local_state::LOCK_WAIT`]): one that only tried it would fail whenever
/// another upload of the repository was preparing, however soon that upload let go.
pub(crate) const PUBLICATION_LOCK: &str = "this repository's publication lock";

pub(crate) fn publication_envelope(
    source: &Repo,
    branch: Option<&str>,
    commit: &str,
    identity: &crate::hub::identity::RemoteIdentity,
) -> Result<(String, Option<Vec<u8>>)> {
    super::session_privacy::validate_oid(commit)?;
    let parent = source.common_dir()?.join("agit/privacy-publication");
    let lock_path = parent.join("lock");
    let lock = crate::infra::config::state_file_options()
        .read(true)
        .open(&lock_path);
    let _lock = match lock {
        Ok(lock) => Some(crate::infra::local_state::HeldLock::shared(
            lock,
            &lock_path,
            PUBLICATION_LOCK,
        )?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let ledger = accepted::Ledger::open(source, identity)?;
    let mapping = ledger.selected(branch, commit)?;
    let (repo, public) = if let Some(mapping) = mapping {
        (
            mapping.object_source(source, &parent, branch.unwrap_or("selected history"))?,
            mapping.public.as_str(),
        )
    } else {
        (source.clone().local_objects_only(), commit)
    };
    let entry = repo.git_bytes_result(&[
        "ls-tree",
        "-z",
        "--full-name",
        public,
        "--",
        "privacy/envelope.json",
    ])?;
    if entry.is_empty() {
        return Ok((public.to_owned(), None));
    }
    ensure!(
        entry.starts_with(b"100644 blob "),
        "privacy envelope must be a regular file"
    );
    let raw = read(&repo, &["cat-file", "blob", &format!("{public}:privacy/envelope.json")], super::privacy_envelope::MAX_ENVELOPE_BYTES)
        .context("this snapshot has no verified publication envelope; publish or fetch its accepted snapshot first")?;
    Ok((public.to_owned(), Some(raw)))
}

fn receipt_cache(
    source: &Repo,
    receipt: &super::privacy_receipt::PublicationReceipt,
) -> Result<(Repo, crate::infra::local_state::HeldLock)> {
    receipt.validate()?;
    ensure!(
        receipt.mode.uses_generated_history(),
        "ordinary publication does not use generated history"
    );
    let parent = source.common_dir()?.join("agit/privacy-publication");
    let lock_path = parent.join("lock");
    let lock = crate::infra::config::state_file_options()
        .read(true)
        .open(&lock_path)?;
    let lock = crate::infra::local_state::HeldLock::shared(lock, &lock_path, PUBLICATION_LOCK)?;
    let ledger = accepted::Ledger::open(source, &receipt.destination)?;
    let store = ledger
        .receipt_store(receipt)?
        .context("retained session publication has no authenticated mapping")?;
    let root = parent.join(store);
    ensure!(
        root.join(".git/config").is_file() && !root.join(".git/objects/info/alternates").exists(),
        "retained privacy publication storage is unavailable or not isolated"
    );
    let repo = Repo::at(root).local_objects_only();
    if let Some(snapshot) = &receipt.session_snapshot {
        let bytes = read(
            &repo,
            &[
                "cat-file",
                "blob",
                &format!("{}:privacy/envelope.json", receipt.published),
            ],
            super::privacy_envelope::MAX_ENVELOPE_BYTES,
        )?;
        let envelope = PrivacyEnvelope::parse(&bytes)?;
        ensure!(
            super::privacy_envelope::digest_bytes(&bytes) == snapshot.envelope_digest
                && envelope.session_binding.as_ref() == Some(&snapshot.binding)
                && Some(&envelope.policy_digest) == receipt.policy_digest.as_ref(),
            "retained session envelope differs from its accepted receipt"
        );
    }
    Ok((repo, lock))
}

fn effective_policy(
    source: &Repo,
    additional: &[super::privacy::mandatory::MandatoryPolicy],
) -> Result<PrivacyPolicy> {
    let mut policy = PrivacyPolicy::load(source).unwrap_or_default();
    policy.mandatory.extend_from_slice(additional);
    policy.validate()?;
    Ok(policy)
}

/// Identity, dates, encoding and message belong to the source commit. Signatures and merge
/// attestations cannot survive replacing its tree or parents, so only descriptive headers carry over.
fn commit_body(tree: &str, parents: &[String], original: &[u8]) -> Result<Vec<u8>> {
    let boundary = original
        .windows(2)
        .position(|bytes| bytes == b"\n\n")
        .context("publication source commit has no header boundary")?;
    let mut author = None;
    let mut committer = None;
    let mut encoding = None;
    let mut retained_header = false;
    for line in original[..boundary].split(|byte| *byte == b'\n') {
        if line.starts_with(b" ") {
            ensure!(
                !retained_header,
                "publication commit identity or encoding has a continuation"
            );
            continue;
        }
        retained_header = false;
        let (field, value) = if let Some(value) = line.strip_prefix(b"author ") {
            (&mut author, value)
        } else if let Some(value) = line.strip_prefix(b"committer ") {
            (&mut committer, value)
        } else if let Some(value) = line.strip_prefix(b"encoding ") {
            (&mut encoding, value)
        } else {
            continue;
        };
        ensure!(
            !value.is_empty() && !value.contains(&0) && !value.contains(&b'\r'),
            "publication commit identity or encoding is malformed"
        );
        ensure!(
            field.replace(line).is_none(),
            "publication commit has duplicate identity or encoding headers"
        );
        retained_header = true;
    }
    let author = author.context("publication source commit has no author")?;
    let committer = committer.context("publication source commit has no committer")?;
    let mut body = format!("tree {tree}\n").into_bytes();
    for parent in parents {
        body.extend_from_slice(format!("parent {parent}\n").as_bytes());
    }
    for line in [Some(author), Some(committer), encoding]
        .into_iter()
        .flatten()
    {
        body.extend_from_slice(line);
        body.push(b'\n');
    }
    body.push(b'\n');
    body.extend_from_slice(&original[boundary + 2..]);
    Ok(body)
}

/// Review uses published object bytes; non-UTF-8 fields remain lossless as escaped bytes.
fn commit_preview(bytes: &[u8]) -> Result<serde_json::Value> {
    let boundary = bytes
        .windows(2)
        .position(|bytes| bytes == b"\n\n")
        .context("publication preview commit has no header boundary")?;
    let text = |value: &[u8]| match std::str::from_utf8(value) {
        Ok(value) => json!(value),
        Err(_) => json!({"escaped_bytes": value.escape_ascii().to_string()}),
    };
    let mut preview = json!({"encoding": null, "message": text(&bytes[boundary + 2..])});
    for line in bytes[..boundary].split(|byte| *byte == b'\n') {
        for field in ["author", "committer", "encoding"] {
            if let Some(value) = line
                .strip_prefix(field.as_bytes())
                .and_then(|value| value.strip_prefix(b" "))
            {
                preview[field] = text(value);
            }
        }
    }
    Ok(preview)
}

/// Packs, and loose objects, past which a publication store is compacted: the thresholds of Git's
/// own automatic maintenance (`gc.autoPackLimit`, `gc.auto`).
const COMPACT_PACKS: u64 = 50;
const COMPACT_LOOSE: u64 = 6700;

/// The hidden entry that compacts one publication store in the background.
pub const COMPACT: &str = "__privacy-compact-v1";

fn store_counts(repo: &Repo) -> Result<impl Fn(&str) -> u64> {
    let counts = repo.git(&["count-objects", "-v"])?;
    Ok(move |name: &str| {
        counts
            .lines()
            .find_map(|line| line.strip_prefix(name)?.trim().parse::<u64>().ok())
            .unwrap_or(0)
    })
}

fn needs_compaction(repo: &Repo) -> Result<bool> {
    let field = store_counts(repo)?;
    Ok(field("packs:") > COMPACT_PACKS || field("count:") > COMPACT_LOOSE)
}

/// Start compacting the store at `root` in a detached process once it needs it.
///
/// A repack takes as long as the store is large, and a publication that waited for it would hold
/// every caller for that long. The publication never depends on the result, so a store that cannot
/// be compacted, or a process that cannot start, still publishes and is compacted at a later push.
pub(crate) fn schedule_compaction(root: &Path) {
    if !needs_compaction(&Repo::at(root)).unwrap_or(false) && stale_temporary_packs(root).is_empty()
    {
        return;
    }
    let Ok(mut command) = crate::infra::own_image::command() else {
        return;
    };
    command
        .arg(COMPACT)
        .arg(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let _ = command.spawn();
}

/// Whether `root` is a repository [`COMPACT`] may compact: a publication store, or a checkout in
/// agit's own repositories directory, each judged by its real path. The argument comes from this
/// binary, but the entry must not become a way to repack, or to delete leftovers in, an arbitrary
/// repository, a symbolic link to one included, whether the link is the repository or its `.git`.
fn compactable(root: &Path) -> bool {
    let Ok(real) = root.canonicalize() else {
        return false;
    };
    if !root.is_absolute()
        || !real
            .join(".git")
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir())
    {
        return false;
    }
    let store = real
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "privacy-publication");
    let checkout = crate::infra::config::repos_dir()
        .and_then(|repos| Ok(repos.canonicalize()?))
        .is_ok_and(|repos| real.starts_with(&repos) && real != repos);
    store || checkout
}

/// How old a temporary pack must be before it counts as left over: Git writes one as it packs and
/// renames it once done, so a younger one may still be written.
const STALE_TEMPORARY_PACK: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// The temporary packs in `root`'s pack directory that an interrupted repack left: named
/// `tmp_pack_*` and older than [`STALE_TEMPORARY_PACK`]. Git deletes such files itself only when
/// it prunes, after two weeks, and a repack that ran out of room leaves one the size of the store.
pub(crate) fn stale_temporary_packs(root: &Path) -> Vec<PathBuf> {
    let now = std::time::SystemTime::now();
    fs::read_dir(root.join(".git/objects/pack"))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("tmp_pack_"))
        })
        .filter(|entry| {
            entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > STALE_TEMPORARY_PACK)
        })
        .map(|entry| entry.path())
        .collect()
}

/// Run [`COMPACT`]: `None` when `args` name another command.
pub fn compaction_entry(args: &[std::ffi::OsString]) -> Option<i32> {
    if args.get(1)?.to_str()? != COMPACT {
        return None;
    }
    let [_, _, root] = args else {
        return Some(4);
    };
    let root = Path::new(root);
    if !compactable(root) || crate::infra::git_runtime::initialize().is_err() {
        return Some(4);
    }
    let compacted = (|| -> Result<()> {
        let lock_path = root.join(".git/agit-compact.lock");
        let lock = crate::infra::config::state_file_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        // Another compaction of this store is already running; one is enough.
        let Ok(_lock) = crate::infra::local_state::HeldLock::try_exclusive(
            lock,
            &lock_path,
            "the store is being compacted",
        ) else {
            return Ok(());
        };
        // Before this repack writes a temporary pack of its own, so none of its own is taken.
        for leftover in stale_temporary_packs(root) {
            let _ = fs::remove_file(leftover);
        }
        compact_store(root)?;
        Ok(())
    })();
    Some(if compacted.is_ok() { 0 } else { 4 })
}

/// Compact the publication store or agit checkout at `root` once it holds many packs or loose
/// objects, and say whether it did. Every publication imports into a store and nothing else packs
/// it, and Git's own maintenance stays off for the fetches agit runs into a checkout, so each
/// would keep every pack and loose object it is given for good.
///
/// Packs are rolled up geometrically (`--geometric=2`): the small packs and the loose objects go
/// into one new pack, and a pack holding at least twice the objects of everything smaller stays as
/// it is. A full repack (`-a`) rewrites the whole store, its largest pack included, each time
/// small packs pile up, and needs the store's size free again on its disk while it runs. A
/// roll-up keeps every object of the packs it rolls up and every loose one, reachable or not:
/// what pending candidates and outbox receipts name is not always reachable from the store's refs,
/// and a publication running alongside may still write objects no ref names yet. Because nothing
/// is pruned, it needs no publication lock: Git's own repack leaves every object either in a pack
/// or loose. Only the store's own packs are rolled up (`-l`): were it ever to gain an alternate,
/// packing everything would copy the source's private objects into the publication store.
pub(crate) fn compact_store(root: &Path) -> Result<bool> {
    let repo = Repo::at(root);
    if !needs_compaction(&repo)? {
        return Ok(false);
    }
    let field = store_counts(&repo)?;
    // The new pack is written before the packs it replaces are removed, so everything the roll-up
    // may rewrite must fit free beside it; starting without that room would fill the disk and then
    // fail.
    let needed = ((field("size:") + field("size-pack:")) * 1024)
        .saturating_sub(kept_pack_bytes(&store_packs(root)));
    let available = fs2::available_space(root)?;
    ensure!(
        available >= needed,
        "compacting it needs about {} MiB free on its disk and {} MiB are free",
        needed >> 20,
        available >> 20
    );
    repo.git(&["repack", "--geometric=2", "-d", "-l", "-q"])?;
    Ok(true)
}

/// The store's packs, each as its bytes on disk and the objects it holds. A pack whose index
/// can't be read counts as holding none.
fn store_packs(root: &Path) -> Vec<(u64, u64)> {
    fs::read_dir(root.join(".git/objects/pack"))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "pack")
        })
        .filter_map(|path| {
            let bytes = fs::metadata(&path).ok()?.len();
            Some((
                bytes,
                pack_objects(&path.with_extension("idx")).unwrap_or(0),
            ))
        })
        .collect()
}

/// The objects a pack index lists: the last entry of its fan-out table, which follows the
/// version 2 header or starts a version 1 index.
fn pack_objects(index: &Path) -> Option<u64> {
    use std::io::Read as _;
    let mut head = [0u8; 8 + 256 * 4];
    fs::File::open(index).ok()?.read_exact(&mut head).ok()?;
    let fanout = if head[..4] == [0xff, b't', b'O', b'c'] {
        &head[8..]
    } else {
        &head[..256 * 4]
    };
    Some(u32::from_be_bytes(fanout[255 * 4..].try_into().ok()?).into())
}

/// The bytes of the pack a geometric roll-up surely leaves alone: one holding at least twice the
/// objects of every other pack together. Git keeps or rolls up packs by their objects, not their
/// bytes, so a pack that is only the largest on disk may be rewritten, and when no pack dominates
/// any of them may be; then nothing is left out of the room needed.
fn kept_pack_bytes(packs: &[(u64, u64)]) -> u64 {
    let total: u64 = packs.iter().map(|(_, objects)| objects).sum();
    packs
        .iter()
        .max_by_key(|(_, objects)| *objects)
        .filter(|(_, objects)| *objects >= 2 * (total - objects))
        .map_or(0, |(bytes, _)| *bytes)
}

/// The publication stores kept for the repository whose common Git directory is `common`, each
/// with the bytes it occupies.
pub(crate) fn publication_stores(common: &Path) -> Vec<(PathBuf, u64)> {
    let Ok(entries) = fs::read_dir(common.join("agit/privacy-publication")) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.join(".git").is_dir())
        .map(|path| {
            let bytes = directory_bytes(&path);
            (path, bytes)
        })
        .collect()
}

fn directory_bytes(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .filter_map(|entry| entry.ok())
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => directory_bytes(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map_or(0, |meta| meta.len()),
            _ => 0,
        })
        .sum()
}

fn initialize_with_format(root: &Path, oid_length: usize) -> Result<()> {
    ensure!(
        matches!(oid_length, 40 | 64),
        "unsupported publication object format"
    );
    if root.exists() {
        ensure!(
            root.join(".git/config").is_file()
                && !root.join(".git/objects/info/alternates").exists(),
            "privacy publication storage is not isolated"
        );
        let expected = if oid_length == 64 { "sha256" } else { "sha1" };
        ensure!(
            Repo::at(root)
                .local_objects_only()
                .git(&["rev-parse", "--show-object-format"])?
                == expected,
            "privacy publication storage uses another object format"
        );
        return Ok(());
    }
    let parent = root
        .parent()
        .context("privacy publication storage has no parent")?;
    let staging = tempfile::tempdir_in(parent)?;
    for directory in [
        "objects/info",
        "objects/pack",
        "refs/heads",
        "refs/tags",
        "hooks",
    ] {
        fs::create_dir_all(staging.path().join(".git").join(directory))?;
    }
    let format = if oid_length == 64 { "1" } else { "0" };
    let mut config = format!(
        "[core]\nrepositoryformatversion = {format}\nbare = false\nlogallrefupdates = false\nhooksPath =\n"
    );
    if oid_length == 64 {
        config.push_str("[extensions]\nobjectFormat = sha256\n");
    }
    fs::write(staging.path().join(".git/config"), config)?;
    fs::write(staging.path().join(".git/HEAD"), "ref: refs/heads/main\n")?;
    fs::rename(staging.path(), root)?;
    Ok(())
}

fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The largest `privacy` directory [`enveloped_commits`] reads; a larger one is refused.
const MAX_PRIVACY_TREE: u64 = 1024 * 1024;

/// Commits whose tree has an entry at `privacy/envelope.json`, whatever its type, read from local
/// objects through at most two batch processes. The `privacy` directory is read rather than the
/// whole path resolved: Git versions differ in whether a submodule at that path is reported or
/// reported missing, and a missing report would let the entry through as absent. A commit that is
/// not available locally is an error, never a commit without an envelope.
pub(crate) fn enveloped_commits(repo: &Repo, commits: &[String]) -> Result<BTreeSet<String>> {
    let mut specs = Vec::with_capacity(commits.len() * 2);
    for commit in commits {
        ensure!(
            valid_oid(commit),
            "privacy envelope lookup needs commit ids"
        );
        specs.push(commit.clone());
        specs.push(format!("{commit}:privacy"));
    }
    let mut answers = Vec::with_capacity(specs.len());
    repo.git_cat_file_batch_check_with_policy(
        specs,
        super::repo::ReadPolicy::LocalOnly,
        |oid, kind, size| {
            answers.push((oid.to_owned(), kind.to_owned(), size));
            Ok(())
        },
    )?;
    ensure!(
        answers.len() == commits.len() * 2,
        "privacy envelope lookup is incomplete"
    );
    // A `privacy` that is absent, a file or a submodule has nothing below it.
    let mut directories = BTreeMap::<String, Vec<&String>>::new();
    for (commit, answer) in commits.iter().zip(answers.chunks(2)) {
        ensure!(
            answer[0].1 == "commit",
            "privacy source object is unavailable"
        );
        let (tree, kind, size) = &answer[1];
        if kind == "tree" {
            ensure!(
                *size <= MAX_PRIVACY_TREE,
                "privacy directory exceeds the size limit"
            );
            directories.entry(tree.clone()).or_default().push(commit);
        }
    }
    let trees: Vec<String> = directories.keys().cloned().collect();
    let oid_bytes = commits.first().map_or(0, |commit| commit.len() / 2);
    let mut found = BTreeSet::new();
    let mut answered = 0;
    // The sizes are checked above; a cap here would start another check process.
    repo.git_cat_file_batch_with_policy(
        trees.clone(),
        usize::MAX,
        super::repo::ReadPolicy::LocalOnly,
        |_, kind, body| {
            let tree = trees
                .get(answered)
                .context("privacy envelope lookup returned extra answers")?;
            answered += 1;
            let super::repo::ObjectBody::Read(bytes) = body else {
                anyhow::bail!("privacy source object is unavailable");
            };
            ensure!(kind == "tree", "privacy source object is unavailable");
            if tree_has_entry(bytes, b"envelope.json", oid_bytes)? {
                found.extend(directories[tree].iter().map(|commit| (*commit).clone()));
            }
            Ok(())
        },
    )?;
    ensure!(
        answered == trees.len(),
        "privacy envelope lookup is incomplete"
    );
    Ok(found)
}

/// Whether a raw tree object has an entry called `name`, of any mode.
fn tree_has_entry(mut tree: &[u8], name: &[u8], oid_bytes: usize) -> Result<bool> {
    while !tree.is_empty() {
        let space = tree.iter().position(|byte| *byte == b' ');
        let nul = tree.iter().position(|byte| *byte == 0);
        let (Some(space), Some(nul)) = (space, nul) else {
            anyhow::bail!("privacy directory is malformed");
        };
        ensure!(
            space < nul && tree.len() >= nul + 1 + oid_bytes,
            "privacy directory is malformed"
        );
        if &tree[space + 1..nul] == name {
            return Ok(true);
        }
        tree = &tree[nul + 1 + oid_bytes..];
    }
    Ok(false)
}

/// Raw parent lists of local commits, read through one batch process.
fn commit_parent_map(repo: &Repo, commits: &[String]) -> Result<BTreeMap<String, Vec<String>>> {
    let mut parents = BTreeMap::new();
    repo.git_cat_file_batch_with_policy(
        commits.to_vec(),
        MAX_COMMIT,
        super::repo::ReadPolicy::LocalOnly,
        |oid, kind, body| {
            let super::repo::ObjectBody::Read(bytes) = body else {
                anyhow::bail!("privacy source object is unavailable");
            };
            ensure!(kind == "commit", "privacy source object is unavailable");
            parents.insert(oid.to_owned(), commit_parents(bytes)?);
            Ok(())
        },
    )?;
    ensure!(
        commits.iter().all(|oid| parents.contains_key(oid)),
        "privacy source object is unavailable"
    );
    Ok(parents)
}

fn read(repo: &Repo, args: &[&str], limit: usize) -> Result<Vec<u8>> {
    let output = repo.inspection_output(args, limit)?;
    ensure!(
        output.status.success() && output.stderr.is_empty(),
        "privacy source object is unavailable"
    );
    Ok(output.stdout)
}

fn input(repo: &Repo, args: &[&str], bytes: &[u8]) -> Result<String> {
    let mut file = tempfile::tempfile()?;
    file.write_all(bytes)?;
    file.rewind()?;
    repo.git_with_stdin_file(args, file)
}

fn write_object(repo: &Repo, kind: &str, bytes: &[u8]) -> Result<String> {
    let oid = input(repo, &["hash-object", "-t", kind, "-w", "--stdin"], bytes)?;
    ensure!(
        valid_oid(&oid),
        "Git returned an invalid projected object ID"
    );
    Ok(oid)
}

#[derive(Default)]
struct Tree {
    files: BTreeMap<String, Vec<u8>>,
    directories: BTreeMap<String, Tree>,
}

fn write_tree(repo: &Repo, files: BTreeMap<String, Vec<u8>>) -> Result<String> {
    let mut tree = Tree::default();
    for (path, bytes) in files {
        let mut parts = path.split('/').peekable();
        let mut node = &mut tree;
        while let Some(part) = parts.next() {
            ensure!(
                !matches!(part, "" | "." | ".." | ".git") && !part.chars().any(char::is_control),
                "invalid projected tree path"
            );
            if parts.peek().is_some() {
                node = node.directories.entry(part.into()).or_default();
            } else {
                node.files.insert(part.into(), bytes);
                break;
            }
        }
    }
    // Objects are written one tree depth at a time, each depth in one Git process: a tree names
    // its entries by object ID, so a depth can be written only once the one below it has been.
    // One process per object makes a snapshot cost as many processes as it has files and
    // directories, and a publication pays that for every snapshot it projects, reused or not.
    struct Node {
        files: Vec<(String, usize)>,
        directories: Vec<(String, usize)>,
        height: usize,
    }
    fn flatten(tree: Tree, blobs: &mut Vec<Vec<u8>>, nodes: &mut Vec<Node>) -> usize {
        let files = tree
            .files
            .into_iter()
            .map(|(name, bytes)| {
                blobs.push(bytes);
                (name, blobs.len() - 1)
            })
            .collect();
        let directories: Vec<(String, usize)> = tree
            .directories
            .into_iter()
            .map(|(name, subtree)| (name, flatten(subtree, blobs, nodes)))
            .collect();
        let height = directories
            .iter()
            .map(|(_, child)| nodes[*child].height + 1)
            .max()
            .unwrap_or(0);
        nodes.push(Node {
            files,
            directories,
            height,
        });
        nodes.len() - 1
    }
    let mut blobs = Vec::new();
    let mut nodes = Vec::new();
    let root = flatten(tree, &mut blobs, &mut nodes);
    let blob_ids = write_objects(repo, "blob", &blobs)?;
    let mut tree_ids: Vec<Option<String>> = vec![None; nodes.len()];
    for height in 0..=nodes[root].height {
        let level = (0..nodes.len())
            .filter(|index| nodes[*index].height == height)
            .collect::<Vec<_>>();
        let mut contents = Vec::with_capacity(level.len());
        for index in &level {
            let node = &nodes[*index];
            let mut entries = Vec::new();
            for (name, blob) in &node.files {
                entries.push((name.as_bytes().to_vec(), "100644", &blob_ids[*blob]));
            }
            for (name, child) in &node.directories {
                let mut key = name.as_bytes().to_vec();
                // Git orders a directory as though its name ended in a slash.
                key.push(b'/');
                let id = tree_ids[*child]
                    .as_ref()
                    .context("projected subtree was not written")?;
                entries.push((key, "40000", id));
            }
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            let mut bytes = Vec::new();
            for (key, mode, id) in entries {
                let name = if mode == "40000" {
                    &key[..key.len() - 1]
                } else {
                    &key[..]
                };
                bytes.extend_from_slice(mode.as_bytes());
                bytes.push(b' ');
                bytes.extend_from_slice(name);
                bytes.push(0);
                bytes.extend_from_slice(&hex::decode(id)?);
            }
            contents.push(bytes);
        }
        for (index, id) in level
            .into_iter()
            .zip(write_objects(repo, "tree", &contents)?)
        {
            tree_ids[index] = Some(id);
        }
    }
    tree_ids[root]
        .take()
        .context("projected tree was not written")
}

/// Write `contents` as objects of `kind` in one Git process, returning their IDs in order.
fn write_objects(repo: &Repo, kind: &str, contents: &[Vec<u8>]) -> Result<Vec<String>> {
    if contents.is_empty() {
        return Ok(Vec::new());
    }
    let directory = tempfile::tempdir()?;
    let mut paths = String::new();
    for (index, bytes) in contents.iter().enumerate() {
        let path = directory.path().join(index.to_string());
        std::fs::write(&path, bytes)?;
        let path = path
            .to_str()
            .filter(|path| !path.contains(['\n', '\r']))
            .context("projected object path cannot be listed")?;
        paths.push_str(path);
        paths.push('\n');
    }
    // Content is written as given: path attributes must not filter what the projection decided.
    let ids = input(
        repo,
        &[
            "hash-object",
            "-t",
            kind,
            "-w",
            "--no-filters",
            "--stdin-paths",
        ],
        paths.as_bytes(),
    )?;
    let ids = ids.lines().map(str::to_owned).collect::<Vec<_>>();
    ensure!(
        ids.len() == contents.len() && ids.iter().all(|id| valid_oid(id)),
        "Git returned an invalid projected object ID"
    );
    Ok(ids)
}

fn ancestors(head: &str, parents: &BTreeMap<String, Vec<String>>) -> Result<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    let mut pending = vec![head.to_owned()];
    while let Some(oid) = pending.pop() {
        if found.insert(oid.clone()) {
            pending.extend(
                parents
                    .get(&oid)
                    .context("source parent is outside the frozen plan")?
                    .iter()
                    .cloned(),
            );
        }
    }
    Ok(found)
}

fn parent_first(parents: &BTreeMap<String, Vec<String>>) -> Result<Vec<String>> {
    let mut pending = parents.keys().cloned().collect::<BTreeSet<_>>();
    let mut done = BTreeSet::new();
    let mut order = Vec::new();
    while !pending.is_empty() {
        let ready = pending
            .iter()
            .filter(|oid| parents[*oid].iter().all(|parent| done.contains(parent)))
            .cloned()
            .collect::<Vec<_>>();
        ensure!(
            !ready.is_empty(),
            "source history has an unavailable or cyclic parent"
        );
        for oid in ready {
            pending.remove(&oid);
            done.insert(oid.clone());
            order.push(oid);
        }
    }
    Ok(order)
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use crate::infra::local_git::Deadline;

    /// The bounded record read opens what `open` opens while its deadline holds, and nothing
    /// once it has passed, its Git reads included: `agit status` must not wait on Git.
    #[test]
    fn the_bounded_record_read_opens_only_within_its_deadline() {
        let d = tempfile::tempdir().unwrap();
        let repo = Repo::init(d.path()).unwrap();
        let identity = crate::hub::identity::RemoteIdentity::new(
            "https://hub.test",
            &uuid::Uuid::from_u128(1).to_string(),
        )
        .unwrap();
        crate::hub::identity::pin(&repo, &identity).unwrap();
        let inspection = repo.clone().exact_root_inspection();
        assert!(Projections::open(&inspection).0.is_some());
        assert!(
            Projections::open_within(&inspection, Deadline::new())
                .0
                .is_some()
        );
        let passed = Deadline::at(std::time::Instant::now());
        let late = Projections::open_within(&inspection, passed);
        assert!(late.0.is_none() && !late.1);
        assert!(accepted::Ledger::open_within(&inspection, &identity, passed).is_err());
    }
}

#[cfg(test)]
mod store_tests {
    use super::*;

    /// Runs Git the way agit does for the store, so the fixture and the compaction share one Git.
    fn git(root: &Path, args: &[&str]) -> String {
        let identity = [
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ];
        Repo::at(root)
            .git(&[&identity[..], args].concat())
            .unwrap_or_else(|error| panic!("git {args:?}: {error:#}"))
    }

    fn packs(root: &Path) -> usize {
        fs::read_dir(root.join(".git/objects/pack"))
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "pack")
            })
            .count()
    }

    /// Projected trees keep the object IDs `git mktree` gives the same entries, in both object
    /// formats: cached snapshots and published commits are identified by them. A writer that
    /// sorted directories by bare name (`a` before `a-b`), or wrote a directory mode as `040000`,
    /// produces another tree for the same files and the cache rejects its own candidates.
    #[test]
    fn projected_trees_match_mktree() {
        for format in ["sha1", "sha256"] {
            let root = tempfile::tempdir().unwrap();
            git(
                root.path(),
                &["init", "-q", &format!("--object-format={format}")],
            );
            let repo = Repo::at(root.path());
            let files: BTreeMap<String, Vec<u8>> = [
                "a-b",
                "a.b",
                "a/x",
                "a/y/z",
                "a0",
                "b/c/d/e",
                "privacy/envelope.json",
                "ab",
            ]
            .into_iter()
            .map(|path| (path.to_owned(), format!("{path}\n").into_bytes()))
            .collect();
            fn mktree(repo: &Repo, entries: &[(&str, &str, String)]) -> String {
                let mut records = String::new();
                for (mode, name, id) in entries {
                    let kind = if *mode == "040000" { "tree" } else { "blob" };
                    records.push_str(&format!("{mode} {kind} {id}\t{name}\0"));
                }
                input(repo, &["mktree", "-z"], records.as_bytes()).unwrap()
            }
            let blob = |path: &str| {
                input(
                    &repo,
                    &["hash-object", "-w", "--stdin"],
                    format!("{path}\n").as_bytes(),
                )
                .unwrap()
            };
            let y = mktree(&repo, &[("100644", "z", blob("a/y/z"))]);
            let a = mktree(&repo, &[("100644", "x", blob("a/x")), ("040000", "y", y)]);
            let d = mktree(&repo, &[("100644", "e", blob("b/c/d/e"))]);
            let c = mktree(&repo, &[("040000", "d", d)]);
            let b = mktree(&repo, &[("040000", "c", c)]);
            let privacy = mktree(
                &repo,
                &[("100644", "envelope.json", blob("privacy/envelope.json"))],
            );
            let expected = mktree(
                &repo,
                &[
                    ("100644", "a-b", blob("a-b")),
                    ("100644", "a.b", blob("a.b")),
                    ("040000", "a", a),
                    ("100644", "a0", blob("a0")),
                    ("100644", "ab", blob("ab")),
                    ("040000", "b", b),
                    ("040000", "privacy", privacy),
                ],
            );
            assert_eq!(write_tree(&repo, files).unwrap(), expected, "{format}");
        }
    }

    /// A store past Git's own maintenance thresholds rolls its small packs into one without
    /// rewriting its large pack, and without losing an object that no ref reaches any more, since
    /// pending candidates and receipts can name such objects; below the thresholds it is left
    /// alone. A compaction that pruned (`gc`) or dropped unreachable packed objects (`repack -a -d`
    /// without `-k`) loses the orphaned blob; a full repack rewrites the large pack, needing the
    /// whole store's size free on its disk each time.
    /// The compaction entry takes only a publication store or a checkout in agit's own
    /// repositories directory, judged by its real path, and in one it deletes the temporary packs
    /// an interrupted repack left more than a day ago, never a younger one, which a repack may still
    /// be writing. An entry that followed a symbolic link out of agit's directory, at the
    /// repository or at its `.git`, would repack, and delete files in, a repository that isn't
    /// agit's.
    #[cfg(unix)]
    #[test]
    fn compaction_clears_old_leftovers_only_in_agits_own_repositories() {
        const CHILD: &str = "AGIT_COMPACTION_ENTRY_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "domain::privacy_git::store_tests::compaction_clears_old_leftovers_only_in_agits_own_repositories",
                ])
                .env(CHILD, "1")
                .env("AGIT_HOME", home.path())
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let home = crate::infra::config::agit_home().unwrap();
        let repos = crate::infra::config::repos_dir().unwrap();
        let repository = |root: &Path| -> (PathBuf, PathBuf) {
            fs::create_dir_all(root).unwrap();
            git(root, &["init", "-q", "-b", "main"]);
            let pack = root.join(".git/objects/pack");
            fs::create_dir_all(&pack).unwrap();
            let old = pack.join("tmp_pack_left");
            let young = pack.join("tmp_pack_writing");
            fs::write(&old, "left over").unwrap();
            fs::write(&young, "being written").unwrap();
            fs::File::options()
                .write(true)
                .open(&old)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - 2 * STALE_TEMPORARY_PACK)
                .unwrap();
            (old, young)
        };
        let entry = |root: &Path| {
            compaction_entry(&["agit".into(), COMPACT.into(), root.as_os_str().to_owned()])
        };

        let checkout = repos.join("alice/app");
        let (old, young) = repository(&checkout);
        assert_eq!(entry(&checkout), Some(0));
        assert!(!old.exists() && young.exists());

        let elsewhere = home.join("elsewhere");
        let (old, young) = repository(&elsewhere);
        let linked = repos.join("alice/linked");
        std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();
        assert_eq!(entry(&linked), Some(4));
        assert!(old.exists() && young.exists());

        let outside = home.join("outside");
        let (old, young) = repository(&outside);
        let gitlinked = repos.join("alice/gitlinked");
        fs::create_dir_all(&gitlinked).unwrap();
        std::os::unix::fs::symlink(outside.join(".git"), gitlinked.join(".git")).unwrap();
        assert_eq!(entry(&gitlinked), Some(4));
        assert!(old.exists() && young.exists());
    }

    /// The room a roll-up needs leaves out only a pack Git surely keeps: the one with at least
    /// twice the objects of all the others. A budget that left out the largest pack on disk lets a
    /// roll-up start that rewrites it after all, filling the disk: a pack of a few large blobs is
    /// rolled up into the small ones when it holds fewer objects than they do.
    #[test]
    fn a_roll_up_counts_room_for_every_pack_it_may_rewrite() {
        // (bytes, objects)
        assert_eq!(
            kept_pack_bytes(&[(4 << 30, 400), (1 << 20, 100), (1 << 20, 100)]),
            4 << 30
        );
        assert_eq!(
            kept_pack_bytes(&[(4 << 30, 2), (1 << 20, 100), (1 << 20, 100)]),
            0
        );
        assert_eq!(
            kept_pack_bytes(&[(1 << 20, 100), (1 << 20, 100), (1 << 20, 100)]),
            0
        );
        assert_eq!(kept_pack_bytes(&[]), 0);
    }

    #[test]
    fn a_crowded_store_is_compacted_without_losing_unreachable_objects() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["config", "core.logAllRefUpdates", "false"]);
        // `git commit` past the pack threshold would start Git's own background gc, which deletes
        // packs while this test reads them. agit writes a store only with plumbing commands.
        git(root, &["config", "gc.auto", "0"]);
        git(root, &["config", "maintenance.auto", "false"]);
        git(root, &["switch", "-q", "-c", "candidate"]);
        fs::write(
            root.join("candidate.txt"),
            "only a pending candidate names this\n",
        )
        .unwrap();
        git(root, &["add", "candidate.txt"]);
        git(root, &["commit", "-qm", "candidate"]);
        let orphan = git(root, &["rev-parse", "HEAD:candidate.txt"]);
        git(root, &["repack", "-q"]);
        git(root, &["switch", "-q", "--orphan", "main"]);
        git(root, &["branch", "-q", "-D", "candidate"]);
        // The store's history so far, in one pack that holds more objects than all the small packs
        // after it put together, twice over.
        for index in 0..400 {
            fs::write(
                root.join(format!("history-{index}.txt")),
                format!("{index}\n"),
            )
            .unwrap();
        }
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "history"]);
        git(root, &["repack", "-q"]);
        let large = fs::read_dir(root.join(".git/objects/pack"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "pack")
            })
            .max_by_key(|path| fs::metadata(path).unwrap().len())
            .unwrap();
        let written = fs::metadata(&large).unwrap().modified().unwrap();
        for index in 0..=COMPACT_PACKS {
            fs::write(root.join("turn.txt"), format!("turn {index}\n")).unwrap();
            git(root, &["add", "turn.txt"]);
            git(root, &["commit", "-qm", "turn"]);
            git(root, &["repack", "-q"]);
        }
        assert!(packs(root) as u64 > COMPACT_PACKS);

        assert!(compact_store(root).unwrap());
        assert_eq!(packs(root), 2);
        assert_eq!(fs::metadata(&large).unwrap().modified().unwrap(), written);
        git(root, &["cat-file", "-e", &orphan]);
        assert!(!compact_store(root).unwrap());
    }
}
