//! Frozen session projection shared by privacy-aware publication entry points.
//!
//! Native records are inputs, never public output. Public records use recognized message fields;
//! unsupported records and tool results without verifiable call provenance remain private.

use super::{
    meta::{self, Meta},
    privacy::{AttachmentMode, CandidateAction, PrivacyPolicy},
    privacy_envelope::{PrivacyEnvelope, ViewingRecipient},
    privacy_layer::{EVIDENCE_FIELD, EVIDENCE_PREFIX, EvidenceReference, PrivateLayer},
    privacy_metadata,
    privacy_paths::{PathAliasStore, decode_file_uri, normalize_path},
    redact::Redactor,
    storage,
    transcript::{self, Envelope},
};
use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
use zeroize::Zeroizing;

use super::privacy::omission::Omission;

pub(crate) mod delivery_worker;
mod snapshot;
pub(crate) use snapshot::PublicationSnapshot;

/// Why sharing or exporting with `--redact` refuses a Gemini CLI conversation.
pub const GEMINI_NOT_PROJECTED: &str =
    "sharing a Gemini CLI conversation, or exporting one with --redact, isn't supported yet";

const PUBLIC_SESSION: &str = "agit-0000000000000000000000000000000000000001";

/// Per-sequence source admission budget, before secret hydration and private-layer encoding.
/// Why a projection refuses a LOG that holds one record twice, projected two ways.
pub const REPEATED_EVENT: &str = "repeated event has ambiguous privacy provenance";

pub const MAX_INPUT_BYTES: usize = 32 * 1024 * 1024;

/// Admission bounds the source before JSON parsing, hydration and publication copies.
pub(crate) fn check_input(log: &str, view: &str) -> Result<()> {
    ensure!(
        log.len() <= MAX_INPUT_BYTES && view.len() <= MAX_INPUT_BYTES,
        "session exceeds the privacy preparation input budget"
    );
    Ok(())
}

#[cfg(feature = "cli")]
pub(crate) fn wrap_native(text: &str, runtime: &str, session: &str) -> Result<String> {
    check_input(text, "")?;
    let mut wrapped = String::new();
    for line in text.lines() {
        let record = transcript::wrap_lines(line, runtime, session);
        ensure!(
            record.len() <= MAX_INPUT_BYTES.saturating_sub(wrapped.len()),
            "session exceeds the privacy preparation input budget"
        );
        wrapped.push_str(&record);
    }
    Ok(wrapped)
}

/// Both sequences come from the same immutable local commit under the publication input budget.
pub(crate) fn read_snapshot(
    repo: &super::repo::Repo,
    commit: &str,
) -> Result<(Meta, String, String)> {
    let metadata = storage::metadata_local(repo.root(), commit)?;
    ensure!(
        metadata.is_session_line(),
        "privacy publication requires a session snapshot"
    );
    let (log, view) =
        storage::materialize_pair_local(repo.root(), commit, MAX_INPUT_BYTES, MAX_INPUT_BYTES)
            .context("cannot read session within the privacy preparation input budget")?;
    Ok((metadata, log, view))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectionNotice {
    /// Position in the complete source LOG, independent of the selected VIEW.
    pub record: usize,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectionReport {
    pub records: usize,
    pub omissions: Vec<ProjectionNotice>,
    pub replacements: usize,
    pub secret_matches: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<ProjectionDetails>,
}

impl ProjectionReport {
    pub fn validate(&self, policy_digest: &str) -> Result<()> {
        ensure!(
            self.omissions
                .iter()
                .all(|notice| notice.record < self.records),
            "invalid omission record"
        );
        if let Some(details) = &self.details {
            ensure!(
                details.policy_version == super::privacy::POLICY_VERSION
                    && details.policy_digest == policy_digest,
                "processing report policy binding differs from publication"
            );
            ensure!(
                details.decisions.iter().all(|decision| decision
                    .record
                    .is_none_or(|record| record < self.records)
                    && decision.matches > 0),
                "invalid processing decision position or count"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectionDetails {
    pub policy_version: u32,
    pub policy_digest: String,
    pub decisions: Vec<ProjectionDecision>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectionDecision {
    /// A source LOG position, or metadata when absent.
    pub record: Option<usize>,
    pub path: Option<String>,
    pub rule: String,
    pub action: ProjectionAction,
    pub matches: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionAction {
    AllowPath,
    ExcludeSource,
    RewriteText,
    MaskSecret,
}

type DecisionKey = (Option<usize>, Option<String>, String, ProjectionAction);

/// The whole records a projection left out, by what they are.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LeftOut {
    /// Records a runtime keeps for itself, which no publication carries: each native kind with
    /// its count, most first.
    pub bookkeeping: Vec<(String, usize)>,
    /// The runtimes those records come from.
    pub runtimes: BTreeSet<String>,
    /// Conversation records the projection could not show: source LOG position, native kind.
    pub conversation: BTreeMap<usize, String>,
}

/// A native record's own name for its kind: its type, with the kind the runtime nests in it, as
/// `attachment (environment)`. A name that is not a plain identifier is not shown.
fn native_kind(content: &Value) -> String {
    let plain = |name: &&str| {
        (1..=48).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
    };
    let Some(kind) = [&content["type"], &content["kind"]]
        .into_iter()
        .find_map(Value::as_str)
    else {
        return "untyped".into();
    };
    if !plain(&kind) {
        return "other".into();
    }
    let nested = [
        &content["subtype"],
        &content["attachment"]["type"],
        &content["payload"]["type"],
        &content["data"]["type"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .filter(plain)
    .or_else(|| (content["isMeta"] == true).then_some("isMeta"));
    match nested {
        Some(nested) => format!("{kind} ({nested})"),
        None => kind.into(),
    }
}

/// The public and private halves are produced together from the same validated snapshot.
#[derive(Serialize, Deserialize)]
pub struct SessionProjection {
    #[serde(with = "private_text")]
    source_log: Zeroizing<String>,
    log: String,
    view: String,
    metadata: Value,
    report: ProjectionReport,
    policy_digest: String,
    private: PrivateLayer,
    /// Only metadata changes after validation. Deserialization cannot carry this proof.
    #[serde(skip)]
    private_session_validated: bool,
}

mod private_text {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        value: &Zeroizing<String>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        value.as_str().serialize(serializer)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Zeroizing<String>, D::Error> {
        String::deserialize(deserializer).map(Zeroizing::new)
    }
}

#[derive(Serialize, Deserialize)]
struct FrozenInput {
    branch: Option<String>,
    log: String,
    view: String,
    metadata: Meta,
    additional: Vec<super::privacy::mandatory::MandatoryPolicy>,
}

pub(crate) fn project_worker(
    root: Option<&Path>,
    text: &str,
) -> Result<super::privacy::projector::Outcome> {
    let input: FrozenInput = serde_json::from_str(text)?;
    let repo = root.map(super::repo::Repo::at);
    let projection = project_frozen_local(
        repo.as_ref(),
        input.branch.as_deref(),
        &input.log,
        &input.view,
        &input.metadata,
        &input.additional,
    )?;
    Ok(super::privacy::projector::Outcome {
        content: serde_json::to_string(&projection)?,
        status: super::privacy::projector::Status::Complete,
        replacements: projection.report.replacements,
        unresolved: 0,
        consumed: None,
        unprocessed: 0,
        omitted: 0,
        reason: None,
        protocol: None,
    })
}

impl SessionProjection {
    fn validate_private(&mut self) -> Result<()> {
        if self.private_session_validated {
            self.private.validate_metadata()
        } else {
            self.private.validate()?;
            self.private_session_validated = true;
            Ok(())
        }
    }

    pub(crate) fn retain_committer(
        &mut self,
        source: super::session_privacy::SourceCommitter,
    ) -> Result<()> {
        self.private.source_committer = Some(source);
        self.validate_private()
    }

    pub fn log(&self) -> &str {
        &self.log
    }

    pub fn view(&self) -> &str {
        &self.view
    }

    pub fn report(&self) -> &ProjectionReport {
        &self.report
    }

    /// What the whole records the report omits as [`Omission::NativeRecord`] are. Read from the
    /// private source LOG, for the person's own preview; nothing of it is published.
    pub fn left_out(&self) -> Result<LeftOut> {
        let records = storage::parse_envelopes(&self.source_log)?;
        let published =
            crate::domain::publication_records::published_sequence(records.iter().map(|record| {
                (
                    record.source.as_str(),
                    record.session_id.as_str(),
                    &record.content,
                )
            }));
        let reason = Omission::NativeRecord.reason();
        let mut left_out = LeftOut::default();
        let mut kinds = BTreeMap::<String, usize>::new();
        for notice in self.report.omissions.iter().filter(|n| n.reason == reason) {
            let Some(record) = records.get(notice.record) else {
                continue;
            };
            let kind = native_kind(&record.content);
            if published[notice.record].is_none() {
                left_out.runtimes.insert(record.source.clone());
                *kinds.entry(kind).or_default() += 1;
            } else {
                left_out.conversation.insert(notice.record, kind);
            }
        }
        left_out.bookkeeping = kinds.into_iter().collect();
        left_out
            .bookkeeping
            .sort_by(|(a, m), (b, n)| n.cmp(m).then_with(|| a.cmp(b)));
        Ok(left_out)
    }

    /// Generated identities are not content. The scanner still sees every message body
    /// and public metadata field, while ciphertext remains a separately validated carrier.
    #[cfg(test)]
    pub(crate) fn inspection_text(&self) -> Result<String> {
        public_inspection_text(
            self.public_value(),
            &self.log,
            &self.view,
            &self.policy_digest,
        )
    }

    /// Select public events by their original coordinates, so rewritten omission markers cannot
    /// change the meaning of a user's turn range or widen a VIEW-only export.
    pub fn select(&self, original: &str) -> Result<String> {
        let mapped = self
            .source_log
            .split_inclusive('\n')
            .zip(self.log.split_inclusive('\n'))
            .collect::<BTreeMap<_, _>>();
        let mut selected = String::new();
        for line in original.split_inclusive('\n') {
            selected.push_str(
                mapped
                    .get(line)
                    .context("selection is outside the frozen LOG")?,
            );
        }
        Ok(selected)
    }

    pub fn public_value(&self) -> Value {
        json!({
            "version": 1,
            "session": {"log": self.log, "view": self.view},
            "metadata": self.metadata,
            "report": self.report,
        })
    }

    pub fn share_public_value(&self, protected: &str, presentation: &str) -> Value {
        json!({
            "version": 1,
            "kind": "share",
            "session": {"log": protected, "view": protected},
            "metadata": self.metadata,
            "presentation": presentation,
        })
    }

    /// Encode a public Git snapshot without native identities or unprojected metadata.
    /// The caller allocates the public session identity once in device-local publication state.
    pub(crate) fn prepare_git(&mut self, session: &str) -> Result<BTreeMap<String, Vec<u8>>> {
        let original: Meta = serde_json::from_value(self.private.metadata.clone())?;
        let public = if original.is_file_line() {
            Meta::new_file_line()
        } else {
            ensure!(meta::is_bare_id(session), "invalid public session identity");
            let rebind = |text: &str| -> Result<String> {
                Ok(storage::parse_envelopes(text)?
                    .into_iter()
                    .map(|mut envelope| {
                        envelope.session_id = session.into();
                        storage::envelope_line(&envelope)
                    })
                    .collect())
            };
            self.log = rebind(&self.log)?;
            self.view = rebind(&self.view)?;
            let mut public = Meta::new(session.into(), "claude-code".into(), String::new());
            public.kind = original.kind;
            public.turn = original.turn;
            public
        };
        let (metadata, text) = privacy_metadata::git_metadata(&public, Some(&self.metadata))?;
        self.metadata = metadata;
        let mut files = if public.is_file_line() {
            BTreeMap::new()
        } else {
            storage::snapshot_files(&self.log, &self.view)?
        };
        files.insert(meta::FILE.into(), text.into_bytes());
        Ok(files)
    }

    /// This fingerprint stays local: hashing original content into a public identifier would
    /// let someone test guesses against private bytes.
    pub(crate) fn private_fingerprint(&self) -> Result<String> {
        use zeroize::Zeroizing;
        let bytes = Zeroizing::new(serde_json::to_vec(&self.private)?);
        Ok(super::privacy_envelope::digest_bytes(&bytes))
    }

    /// Registration and source evidence determine authority before any ciphertext is created.
    pub fn seal_session(
        &self,
        recipient: &ViewingRecipient,
        config: &super::session_privacy::SessionPrivacyConfig,
        binding: super::session_privacy::SessionSnapshotBinding,
    ) -> Result<PrivacyEnvelope> {
        binding.verify_config(config)?;
        let source = self
            .private
            .source_committer
            .as_ref()
            .context("session publication has no original committer evidence")?;
        ensure!(
            binding.committer
                == source.attribution(
                    config
                        .privacy
                        .hub
                        .as_deref()
                        .context("registered session has no Hub")?
                )?
                && self.private.metadata.get("session").and_then(Value::as_str)
                    == Some(&binding.session_id)
                && self.metadata.get("session").and_then(Value::as_str)
                    == Some(&binding.published_session_id),
            "session projection differs from its immutable source binding"
        );
        let mut private: PrivateLayer =
            serde_json::from_slice(&Zeroizing::new(serde_json::to_vec(&self.private)?))?;
        if let Some(local) = private.metadata.get("session_privacy") {
            let mut local: super::session_privacy::SessionPrivacy =
                serde_json::from_value(local.clone())?;
            local.scheme = config.privacy.scheme;
            config.verify_registration(&binding.repository_id, &binding.session_id, &local)?;
        }
        private.metadata["session_privacy"] = serde_json::to_value(&config.privacy)?;
        if self.private_session_validated {
            private.validate_metadata()?;
        } else {
            private.validate()?;
        }
        PrivacyEnvelope::seal_session(
            self.policy_digest.clone(),
            self.public_value(),
            &Zeroizing::new(serde_json::to_vec(&private)?),
            recipient,
            binding,
        )
    }
}

pub(crate) fn public_inspection_text(
    mut public: Value,
    log: &str,
    view: &str,
    policy_digest: &str,
) -> Result<String> {
    let report: ProjectionReport = serde_json::from_value(public["report"].clone())?;
    report.validate(policy_digest)?;
    // Only the verified generated binding is omitted from content scanning; decision paths remain.
    if let Some(details) = public["report"]["details"].as_object_mut() {
        details.remove("policy_digest");
    }
    if let Some(metadata) = public["metadata"].as_object_mut() {
        metadata.remove("session");
    }
    for (name, text) in [("log", log), ("view", view)] {
        let records = storage::parse_envelopes(text)?
            .into_iter()
            .map(|record| json!({"source":record.source,"content":record.content}))
            .collect::<Vec<_>>();
        public["session"][name] = json!(records);
    }
    Ok(serde_json::to_string(&public)?)
}

/// Read one immutable local snapshot and apply the device's repository policy and secret rules.
pub fn project_at(
    repo: &super::repo::Repo,
    commit: &str,
    branch: Option<&str>,
) -> Result<SessionProjection> {
    ensure!(
        matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "privacy projection requires an immutable commit ID"
    );
    let repo = repo.clone().local_objects_only();
    let (metadata, log, view) = read_snapshot(&repo, commit)?;
    project_frozen(Some(&repo), branch, &log, &view, &metadata)
}

/// Process captured session bytes under the selected repository's local policy. Unclaimed
/// sessions use the default exclusions and have no authorized workspace or external roots.
pub fn project_frozen(
    repo: Option<&super::repo::Repo>,
    branch: Option<&str>,
    log: &str,
    view: &str,
    metadata: &Meta,
) -> Result<SessionProjection> {
    project_frozen_with_sources(repo, branch, log, view, metadata, &[])
}

/// Authenticated exclusions narrow the same local policy used by offline projection.
pub fn project_frozen_with_sources(
    repo: Option<&super::repo::Repo>,
    branch: Option<&str>,
    log: &str,
    view: &str,
    metadata: &Meta,
    additional: &[super::privacy::mandatory::MandatoryPolicy],
) -> Result<SessionProjection> {
    // This projection judges each record alone, and Gemini CLI writes a message again whole at
    // each change: an earlier copy holding only part of a value would go out with the value
    // unrecognised. Until it publishes each part of a message once, it takes no such record.
    ensure!(
        !storage::parse_envelopes(log)?
            .iter()
            .any(|record| record.source == "gemini-cli"),
        GEMINI_NOT_PROJECTED
    );
    let input = FrozenInput {
        branch: branch.map(str::to_owned),
        log: log.into(),
        view: view.into(),
        metadata: metadata.clone(),
        additional: additional.to_vec(),
    };
    if let Ok(text) = serde_json::to_string(&input) {
        let outcome = super::privacy::service::transform(
            repo.map(|repo| repo.root()),
            &text,
            super::privacy::projector::Mode::ProjectPublication,
        );
        // A worker that ran out of time is still projecting, holding the repository's path alias
        // lock that the projection below takes too; nobody reads its result, so it ends first.
        if outcome.reason == Some(super::privacy::projector::Reason::Deadline) {
            super::privacy::service::invalidate();
        }
        if outcome.status == super::privacy::projector::Status::Complete
            && let Ok(mut projection) = serde_json::from_str::<SessionProjection>(&outcome.content)
            && projection.source_log.as_str() == log
            && projection.validate_private().is_ok()
            && storage::snapshot_files(&projection.log, &projection.view).is_ok()
            && projection
                .report
                .validate(&projection.policy_digest)
                .is_ok()
        {
            return Ok(projection);
        }
    }
    // A worker budget cannot weaken repository or mandatory policy. Local evaluation keeps the
    // same authority and exposes a persistent refusal instead of publishing under defaults.
    project_frozen_local(repo, branch, log, view, metadata, additional)
}

fn project_frozen_local(
    repo: Option<&super::repo::Repo>,
    branch: Option<&str>,
    log: &str,
    view: &str,
    metadata: &Meta,
    additional: &[super::privacy::mandatory::MandatoryPolicy],
) -> Result<SessionProjection> {
    let mut policy = repo.map_or_else(PrivacyPolicy::load_default, PrivacyPolicy::load)?;
    policy.mandatory.extend_from_slice(additional);
    policy.validate()?;
    if branch.is_none() {
        // Detached content has no branch authority and must retain every narrowing rule.
        for restriction in policy.branches.values() {
            policy.exclude.extend(restriction.exclude.iter().cloned());
        }
    }
    let redactor = Redactor::try_this_machine()?;
    if let Some(repo) = repo {
        let redactor = redactor.with_repository(repo.root())?;
        let snapshot = PublicationSnapshot::capture(repo, log, view, metadata)?;
        PathAliasStore::transact(repo, |aliases| {
            // A debug build lets a test make the privacy worker's projection outlast its caller's
            // deadline while it holds the alias lock; a release build ignores the variable.
            #[cfg(debug_assertions)]
            if std::env::args().nth(1).as_deref() == Some(super::privacy::worker::WORKER)
                && let Some(delay) = std::env::var("AGIT_TEST_PRIVACY_PROJECTION_DELAY_MS")
                    .ok()
                    .and_then(|ms| ms.parse().ok())
            {
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            snapshot.project(&policy, aliases, branch, &redactor)
        })
    } else {
        project_session(
            &policy,
            &mut PathAliasStore::default(),
            branch,
            log,
            view,
            metadata,
            &redactor,
        )
    }
}

#[derive(Clone)]
struct ToolCall {
    id: String,
    omission: Option<Omission>,
    ambiguous: bool,
}

struct Projector<'a> {
    policy: &'a PrivacyPolicy,
    aliases: &'a mut PathAliasStore,
    branch: Option<&'a str>,
    redactor: &'a Redactor,
    replacements: Vec<Regex>,
    path_tokens: Regex,
    report: ProjectionReport,
    record: Option<usize>,
    decisions: BTreeMap<DecisionKey, usize>,
    reporting: bool,
    used_aliases: BTreeSet<String>,
    /// OpenCode emits parts separately from their parent message.  Keep the native role
    /// association so a reasoning part cannot create a synthetic user turn.
    message_roles: BTreeMap<(String, String, String), String>,
    codex_agents: BTreeMap<String, Option<String>>,
}

/// Freeze and project a complete LOG/VIEW pair. VIEW membership is preserved by transforming
/// each LOG event once, then selecting those exact public bytes for the VIEW.
pub fn project_session(
    policy: &PrivacyPolicy,
    aliases: &mut PathAliasStore,
    branch: Option<&str>,
    log: &str,
    view: &str,
    metadata: &Meta,
    redactor: &Redactor,
) -> Result<SessionProjection> {
    project_session_internal(policy, aliases, branch, log, view, metadata, redactor, true)
}

#[allow(clippy::too_many_arguments)]
fn project_session_internal(
    policy: &PrivacyPolicy,
    aliases: &mut PathAliasStore,
    branch: Option<&str>,
    log: &str,
    view: &str,
    metadata: &Meta,
    redactor: &Redactor,
    retain_private: bool,
) -> Result<SessionProjection> {
    if retain_private {
        check_input(log, view)?;
        PrivateLayer::check_session_size(log.len(), view.len())?;
    } else {
        ensure!(
            log.len() <= super::storage::MAX_MATERIALIZED_BYTES
                && view.len() <= super::storage::MAX_MATERIALIZED_BYTES,
            "delivery snapshot exceeds input budget"
        );
    }
    policy.validate()?;
    meta::validate(metadata)?;
    storage::snapshot_files(log, view)?;
    aliases.reserve_aliases(log)?;
    let records = storage::parse_envelopes(log)?;
    // The public projection carries conversation records only; the private layer keeps them all.
    // A quote is projected as the record it quotes, so it carries no more than that record does.
    let public_records: Vec<Option<Envelope>> =
        crate::domain::publication_records::published_sequence(records.iter().map(|record| {
            (
                record.source.as_str(),
                record.session_id.as_str(),
                &record.content,
            )
        }))
        .into_iter()
        .zip(&records)
        .map(|(kept, record)| {
            // A quote of an earlier record is replaced below by that record's own projection.
            if evidence_reference(record).is_some() {
                return Some(record.clone());
            }
            kept.map(|content| Envelope {
                source: record.source.clone(),
                session_id: record.session_id.clone(),
                object_hash: transcript::object_hash(&content),
                content,
            })
        })
        .collect();
    let mut projector = Projector::new(policy, aliases, branch, redactor, records.len())?;
    for record in public_records.iter().flatten() {
        projector.remember_native_role(record);
    }
    // Native IDs are scoped by runtime and source session. Ambiguous reuse cannot authorize
    // either output, even when one of the calls names an allowed file.
    let mut calls: BTreeMap<(String, String, String), ToolCall> = BTreeMap::new();
    let mut contexts = BTreeMap::<(String, String), String>::new();
    let mut cwd_at = Vec::with_capacity(records.len());
    for (index, record) in records.iter().enumerate() {
        projector.record = Some(index);
        let group = (record.source.clone(), record.session_id.clone());
        if let Some(cwd) = record_cwd(record) {
            contexts.insert(group.clone(), cwd.to_owned());
        }
        let cwd = contexts.get(&group).cloned();
        let Some(record) = &public_records[index] else {
            cwd_at.push(cwd);
            continue;
        };
        let calls_in_record = projector
            .native_message(record)
            .filter(|(role, _)| role == "assistant")
            .map(|(_, blocks)| blocks)
            .unwrap_or_default();
        for block in calls_in_record
            .into_iter()
            .filter(|block| block["type"] == "tool_use")
        {
            let Some(id) = block["id"].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            let name = block["name"].as_str().unwrap_or_default();
            let input = &block["input"];
            let key = (group.0.clone(), group.1.clone(), id.to_owned());
            if let Some(existing) = calls.get_mut(&key) {
                existing.ambiguous = true;
                existing.omission = Some(Omission::ToolSource);
            } else {
                let omission =
                    projector.call_omission(&record.source, name, input, cwd.as_deref())?;
                calls.insert(
                    key,
                    ToolCall {
                        id: format!("call-{index}-{}", calls.len()),
                        omission,
                        ambiguous: false,
                    },
                );
            }
        }
        cwd_at.push(cwd);
    }
    let mut mapped = BTreeMap::new();
    let mut projected_evidence = BTreeMap::new();
    let mut public_log = String::new();
    for (index, (source_record, record)) in records.iter().zip(&public_records).enumerate() {
        projector.record = Some(index);
        let content = match record {
            // A record publication leaves out keeps its place as an omission, without its text.
            None => with_native_classification(
                json!({"type":"user", "message":{"role":"user", "content":[projector.omit(Omission::NativeRecord)]}}),
                &source_record.content,
                true,
            ),
            Some(record) => match evidence_reference(record) {
                Some(reference) => {
                    if let Some(source) = reference
                        .filter(|reference| reference.version == 1)
                        .and_then(|reference| projected_evidence.get(&reference.key()))
                    {
                        json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":format!("Recovered historical session evidence (policy-projected).\n{source}")}]}})
                    } else {
                        json!({"type":"user","message":{"role":"user","content":[projector.omit(Omission::HistoricalSource)]}})
                    }
                }
                None => projector.record(record, cwd_at[index].as_deref(), &calls)?,
            },
        };
        projected_evidence.insert(
            EvidenceReference::from_record(source_record).key(),
            content.clone(),
        );
        let envelope = Envelope {
            source: "claude-code".into(),
            session_id: PUBLIC_SESSION.into(),
            object_hash: transcript::object_hash(&content),
            content,
        };
        let line = storage::envelope_line(&envelope);
        let original = storage::envelope_line(source_record);
        if let Some(previous) = mapped.insert(original, line.clone()) {
            ensure!(previous == line, REPEATED_EVENT);
        }
        public_log.push_str(&line);
    }
    let mut public_view = String::new();
    for line in view.split_inclusive('\n') {
        public_view.push_str(mapped.get(line).context("VIEW is outside the frozen LOG")?);
    }
    storage::snapshot_files(&public_log, &public_view)?;
    projector.record = None;
    let public_metadata =
        privacy_metadata::project_meta(policy, projector.aliases, metadata, branch)?.value;
    if let Some(alias) = public_metadata["workspace"].as_str() {
        projector.used_aliases.insert(alias.into());
    }
    let public_metadata = projector.rewrite(&public_metadata)?;
    projector.finish_report()?;
    let mut private = PrivateLayer::new(
        if retain_private { log } else { "" },
        if retain_private { view } else { "" },
        serde_json::to_value(metadata)?,
        projector
            .aliases
            .private_mappings()
            .into_iter()
            .filter(|(alias, _)| projector.used_aliases.contains(alias))
            .collect(),
    )?;
    // Recovery inherits actual replacements, not every remembered value that happens to occur
    // in the original. Frozen hydration separately retains protected values hidden by policy.
    private.protected_values =
        redactor.publication_values_in(&[&public_log, &public_metadata.to_string()])?;
    private.validate_metadata()?;
    Ok(SessionProjection {
        source_log: Zeroizing::new(log.to_owned()),
        log: public_log,
        view: public_view,
        metadata: public_metadata,
        report: projector.report,
        policy_digest: policy.digest()?,
        private,
        private_session_validated: true,
    })
}

fn evidence_reference(record: &Envelope) -> Option<Option<EvidenceReference>> {
    if let Some(reference) = record.content.get(EVIDENCE_FIELD) {
        return Some(serde_json::from_value(reference.clone()).ok());
    }
    // Legacy evidence quotes retain their native record in the text. A malformed or unmatched
    // quote remains evidence and must not fall through to ordinary message publication.
    let content = if record.content["type"] == "response_item" {
        &record.content["payload"]["content"]
    } else {
        &record.content["message"]["content"]
    };
    let texts = match content {
        Value::String(text) => vec![text.as_str()],
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect(),
        _ => Vec::new(),
    };
    let evidence = texts.into_iter().find_map(|text| {
        text.split_once(EVIDENCE_PREFIX)
            .map(|(_, evidence)| evidence)
    })?;
    Some((|| {
        let evidence: Value = serde_json::from_str(evidence).ok()?;
        let content = evidence.get("record")?;
        Some(EvidenceReference {
            version: 1,
            source: evidence.get("runtime")?.as_str()?.into(),
            session: evidence.get("session")?.as_str()?.into(),
            object_hash: transcript::object_hash(content),
        })
    })())
}

impl<'a> Projector<'a> {
    fn new(
        policy: &'a PrivacyPolicy,
        aliases: &'a mut PathAliasStore,
        branch: Option<&'a str>,
        redactor: &'a Redactor,
        records: usize,
    ) -> Result<Self> {
        let logical_roots = std::iter::once("workspace")
            .chain(policy.external_roots.iter().map(|root| root.label.as_str()))
            .chain(aliases.logical_root_labels())
            .map(regex::escape)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join("|");
        Ok(Self {
            policy,
            aliases,
            branch,
            redactor,
            replacements: policy
                .replacements
                .iter()
                .map(|rule| {
                    Regex::new(
                        if rule.regex {
                            rule.pattern.clone()
                        } else {
                            regex::escape(&rule.pattern)
                        }
                        .as_str(),
                    )
                    .context("invalid privacy replacement expression")
                })
                .collect::<Result<_>>()?,
            path_tokens: Regex::new(&format!(
                concat!(
                    r"</[A-Za-z_][A-Za-z0-9_.:-]*[ \t\r\n]*>|",
                    r#"<(?:{}|private-file-[1-9][0-9]*)>/[^\s<>\"'`]+|"#,
                    r#"(?:file://[^\s<>\"'`]+|[A-Za-z]:[\\/][^\s<>\"'`]+|\\\\[^\s<>\"'`]+|/[^\s<>\"'`]+)"#,
                ),
                logical_roots,
            ))?,
            report: ProjectionReport {
                records,
                ..Default::default()
            },
            record: None,
            decisions: BTreeMap::new(),
            reporting: true,
            used_aliases: BTreeSet::new(),
            message_roles: BTreeMap::new(),
            codex_agents: BTreeMap::new(),
        })
    }
}

impl Projector<'_> {
    fn note(&mut self, rule: String, action: ProjectionAction, count: usize) {
        if self.reporting && count > 0 {
            *self
                .decisions
                .entry((self.record, None, rule, action))
                .or_default() += count;
        }
    }

    fn finish_report(&mut self) -> Result<()> {
        let pending = std::mem::take(&mut self.decisions);
        let mut decisions = Vec::with_capacity(pending.len());
        self.reporting = false;
        for ((record, path, rule, action), matches) in pending {
            // Report aliases undergo the same rewrites as content; policy patterns stay local.
            let path = path
                .map(|path| {
                    self.rewrite(&json!(path)).and_then(|value| {
                        value
                            .as_str()
                            .map(str::to_owned)
                            .context("report path must remain text")
                    })
                })
                .transpose()?;
            decisions.push(ProjectionDecision {
                record,
                path,
                rule,
                action,
                matches,
            });
        }
        self.reporting = true;
        self.report.details = Some(ProjectionDetails {
            policy_version: self.policy.version,
            policy_digest: self.policy.digest()?,
            decisions,
        });
        self.report.validate(&self.policy.digest()?)?;
        Ok(())
    }

    fn file(&mut self, path: &Path) -> Result<super::privacy_paths::PathProjection> {
        let (projection, decision) =
            self.aliases
                .project_file_with_decision(self.policy, path, self.branch)?;
        if self.reporting {
            if let Some(alias) = &projection.logical_path {
                self.used_aliases.insert(alias.clone());
            }
            self.decisions
                .entry((
                    self.record,
                    projection.logical_path.clone(),
                    decision.rule.clone(),
                    if decision.action == CandidateAction::Allowed {
                        ProjectionAction::AllowPath
                    } else {
                        ProjectionAction::ExcludeSource
                    },
                ))
                .or_insert(1);
        }
        Ok(projection)
    }
    fn notice(&mut self, reason: Omission) -> &'static str {
        self.report.omissions.push(ProjectionNotice {
            record: self.record.expect("omission belongs to a source record"),
            reason: reason.reason().into(),
        });
        reason.text()
    }

    fn omit(&mut self, reason: Omission) -> Value {
        json!({"type":"text", "text": self.notice(reason)})
    }

    fn call_omission(
        &mut self,
        source: &str,
        name: &str,
        input: &Value,
        cwd: Option<&str>,
    ) -> Result<Option<Omission>> {
        if name.is_empty() {
            return Ok(Some(Omission::ToolSource));
        }
        if self.policy.tools.omits(source, name) {
            return Ok(Some(Omission::ToolCall));
        }
        for field in TOOL_PATH_KEYS {
            if let Some(path) = input.get(field).and_then(Value::as_str)
                && let Some(rule) = self.policy.captured_file_exclusion(path, cwd, self.branch)
            {
                self.note(rule, ProjectionAction::ExcludeSource, 1);
                return Ok(Some(Omission::File));
            }
        }
        Ok(None)
    }

    fn remember_native_role(&mut self, record: &Envelope) {
        let value = &record.content;
        if record.source == "codex" && value["type"] == "session_meta" {
            self.codex_agents
                .entry(record.session_id.clone())
                .or_insert_with(|| {
                    crate::adapter::codex::conversation_agent_path(value).map(str::to_owned)
                });
        }
        let (id, role) = match record.source.as_str() {
            "opencode" if value["kind"] == "message" => {
                (value["id"].as_str(), value["data"]["role"].as_str())
            }
            "openclaw" | "pi" if value["type"] == "message" => {
                (value["id"].as_str(), value["message"]["role"].as_str())
            }
            _ => (None, None),
        };
        if let (Some(id), Some(role)) = (id, role)
            && matches!(role, "user" | "assistant")
        {
            self.message_roles.insert(
                (record.source.clone(), record.session_id.clone(), id.into()),
                role.into(),
            );
        }
    }

    fn native_message(&self, record: &Envelope) -> Option<(String, Vec<Value>)> {
        let value = &record.content;
        match record.source.as_str() {
            "antigravity-cli" | "antigravity-ide" => {
                crate::adapter::antigravity::publication_message(value)
            }
            "doubao-work" => crate::adapter::doubao_work::native_message(value),
            "trae" | "trae-cn" => crate::adapter::trae::publication_message(value),
            // Words absorbed into a running turn, as publication reduced the record: only an
            // absorbed prompt reaches here, its content already through the block rule.
            "claude-code" | "claude-desktop"
                if value["type"] == "queue-operation"
                    && value["operation"] == "remove"
                    && value["reason"] == "absorbed_mid_turn" =>
            {
                Some((
                    "user".into(),
                    vec![json!({"type":"text", "text":value["content"].as_str()?})],
                ))
            }
            "claude-code" | "cursor" if message_role(record).is_some() => {
                let blocks = native_content_blocks(&value["message"]["content"]);
                let role = assistant_for_reasoning(message_role(record)?.into(), &blocks);
                Some((role, blocks))
            }
            "claude-desktop"
                if matches!(
                    value["message"]["role"].as_str(),
                    Some("user" | "assistant")
                ) =>
            {
                let blocks = native_content_blocks(&value["message"]["content"]);
                Some((
                    assistant_for_reasoning(value["message"]["role"].as_str()?.into(), &blocks),
                    blocks,
                ))
            }
            "codex" if value["type"] == "response_item" => {
                let payload = &value["payload"];
                match payload["type"].as_str() {
                    Some("message") => {
                        let blocks = native_content_blocks(&payload["content"]);
                        Some((
                            assistant_for_reasoning(
                                payload["role"].as_str().unwrap_or("user").into(),
                                &blocks,
                            ),
                            blocks,
                        ))
                    }
                    Some("agent_message") => crate::adapter::codex::classify_response_message_for(
                        payload,
                        self.codex_agents
                            .get(&record.session_id)
                            .and_then(|path| path.as_deref()),
                    )
                    .filter(|(kind, _)| *kind != crate::adapter::EventKind::Other)
                    .map(|(_, text)| ("user".into(), vec![json!({"type":"text", "text":text})])),
                    Some("reasoning") => Some((
                        "assistant".into(),
                        vec![reasoning_block(&codex_reasoning_text(payload))],
                    )),
                    Some("function_call") => Some((
                        "assistant".into(),
                        vec![json!({
                            "type":"tool_use", "id":payload["call_id"],
                            "name":payload["name"], "input":decode_arguments(payload)
                        })],
                    )),
                    // The two other calls Codex writes pass the same gates as a function call:
                    // the tool policy by name, the scanner and the placeholders.
                    Some("custom_tool_call") => Some((
                        "assistant".into(),
                        vec![json!({
                            "type":"tool_use", "id":payload["call_id"],
                            "name":payload["name"], "input":{"input":payload["input"]}
                        })],
                    )),
                    Some("local_shell_call") => Some((
                        "assistant".into(),
                        vec![json!({
                            "type":"tool_use", "id":payload["call_id"],
                            "name":"local_shell", "input":local_shell_input(&payload["action"])
                        })],
                    )),
                    Some(
                        "function_call_output"
                        | "custom_tool_call_output"
                        | "local_shell_call_output",
                    ) => Some((
                        "user".into(),
                        vec![json!({
                            "type":"tool_result", "tool_use_id":payload["call_id"],
                            "content":payload["output"], "is_error":false
                        })],
                    )),
                    _ => None,
                }
            }
            "codex"
                if value["type"] == "event_msg"
                    && value["payload"]["type"] == "agent_reasoning" =>
            {
                Some((
                    "assistant".into(),
                    vec![reasoning_block(&codex_reasoning_text(&value["payload"]))],
                ))
            }
            "opencode" if value["kind"] == "part" => {
                let data = &value["data"];
                let role = value["message_id"]
                    .as_str()
                    .and_then(|id| {
                        self.message_roles.get(&(
                            record.source.clone(),
                            record.session_id.clone(),
                            id.into(),
                        ))
                    })
                    .cloned()
                    .unwrap_or_else(|| "assistant".into());
                match data["type"].as_str() {
                    Some("reasoning") => Some((
                        "assistant".into(),
                        vec![reasoning_block(&reasoning_block_text(data))],
                    )),
                    Some("text") => Some((
                        role,
                        vec![
                            json!({"type":"text", "text":data["text"].as_str().unwrap_or_default()}),
                        ],
                    )),
                    Some("tool") => Some(("assistant".into(), opencode_tool_blocks(data))),
                    _ => None,
                }
            }
            "opencode" if value["kind"] == "session_message" && value["type"] == "assistant" => {
                let blocks: Vec<Value> = value["data"]["content"]
                    .as_array()?
                    .iter()
                    .flat_map(|item| match item["type"].as_str() {
                        Some("text") => vec![json!({"type":"text", "text":item["text"].as_str().unwrap_or_default()})],
                        Some("reasoning") => vec![reasoning_block(&reasoning_block_text(item))],
                        Some("tool") => opencode_tool_blocks(item),
                        _ => Vec::new(),
                    })
                    .collect();
                (!blocks.is_empty()).then_some(("assistant".into(), blocks))
            }
            // The person's row as publication keeps it: its text, never its attached files.
            "opencode" if value["kind"] == "session_message" && value["type"] == "user" => {
                let text = value["data"]["text"].as_str()?;
                Some(("user".into(), vec![json!({"type":"text", "text":text})]))
            }
            "opencode" if value["kind"] == "message" => {
                let role = value["data"]["role"].as_str()?.to_owned();
                let blocks = native_content_blocks(&value["data"]["content"]);
                (!blocks.is_empty()).then_some((role, blocks))
            }
            "hermes" if value["type"] == "hermes_message" => {
                let data = &value["data"];
                if data["role"] == "tool" {
                    return Some((
                        "user".into(),
                        vec![json!({
                            "type":"tool_result",
                            "tool_use_id":data["tool_call_id"].as_str().unwrap_or_default(),
                            "content":data["content"].clone(),
                            "is_error":data["effect_disposition"] == "error"
                        })],
                    ));
                }
                let reasoning = if hermes_has_reasoning(data) {
                    hermes_reasoning_texts(data)
                } else {
                    Vec::new()
                };
                let mut blocks: Vec<Value> = reasoning
                    .into_iter()
                    .map(|text| reasoning_block(&text))
                    .collect();
                if blocks.is_empty() && hermes_has_reasoning_fields(data) {
                    blocks.push(reasoning_block(""));
                }
                blocks.extend(native_content_blocks(&data["content"]));
                blocks.extend(hermes_tool_blocks(data));
                let role = match data["role"].as_str() {
                    Some("assistant") => "assistant",
                    Some("user") if !blocks.iter().any(is_reasoning_block) => "user",
                    Some("tool") => "user",
                    _ => "assistant",
                };
                (!blocks.is_empty()).then_some((role.into(), blocks))
            }
            // Pi and OpenClaw store messages alike; publication leaves Pi only its `message` rows.
            "openclaw" | "pi"
                if matches!(value["type"].as_str(), Some("message" | "custom_message")) =>
            {
                let body = if value["type"] == "message" {
                    &value["message"]
                } else {
                    value
                };
                let role = body["role"].as_str()?;
                if role == "toolResult" {
                    let id = body["toolCallId"].as_str().unwrap_or_default();
                    return Some((
                        "user".into(),
                        vec![json!({
                            "type":"tool_result", "tool_use_id":id,
                            "content":body["content"].clone(), "is_error":body["isError"] == true
                        })],
                    ));
                }
                let blocks = native_content_blocks(&body["content"]);
                if blocks.is_empty() || !matches!(role, "user" | "assistant") {
                    None
                } else if blocks.iter().any(is_reasoning_block) && role != "assistant" {
                    Some(("assistant".into(), blocks))
                } else {
                    Some((role.into(), blocks))
                }
            }
            "workbuddy" if value["type"] == "message" => {
                let role = value["role"].as_str()?.to_owned();
                let mut reasoning = Vec::new();
                for key in ["reasoning", "reasoning_content"] {
                    if let Some(value) = value.get(key) {
                        collect_reasoning_value(value, &mut reasoning);
                    }
                }
                let mut blocks: Vec<Value> = reasoning
                    .into_iter()
                    .map(|text| reasoning_block(&text))
                    .collect();
                blocks.extend(native_content_blocks(&value["content"]));
                if blocks.is_empty() || !matches!(role.as_str(), "user" | "assistant") {
                    None
                } else if blocks.iter().any(is_reasoning_block) && role != "assistant" {
                    Some(("assistant".into(), blocks))
                } else {
                    Some((role, blocks))
                }
            }
            "workbuddy" if value["type"] == "function_call" => Some((
                "assistant".into(),
                vec![json!({
                    "type":"tool_use",
                    "id":value["callId"].as_str().unwrap_or_default(),
                    "name":value["name"].as_str().unwrap_or("tool"),
                    "input":native_tool_input(&value["arguments"])
                })],
            )),
            "workbuddy" if value["type"] == "function_call_result" => Some((
                "user".into(),
                vec![json!({
                    "type":"tool_result",
                    "tool_use_id":value["callId"].as_str().unwrap_or_default(),
                    "content":value["output"].clone(),
                    "is_error":value["isError"] == true || matches!(value["status"].as_str(), Some("failed" | "error"))
                })],
            )),
            "gemini-cli" => gemini_message(&crate::domain::publication_records::published(
                "gemini-cli",
                value,
            )?),
            "workbuddy" if value["type"] == "reasoning" => Some((
                "assistant".into(),
                vec![reasoning_block(&{
                    let text = reasoning_block_text(value);
                    if text.is_empty() {
                        native_message_text(&value["content"])
                    } else {
                        text
                    }
                })],
            )),
            _ => None,
        }
    }

    fn record(
        &mut self,
        record: &Envelope,
        cwd: Option<&str>,
        calls: &BTreeMap<(String, String, String), ToolCall>,
    ) -> Result<Value> {
        let value = &record.content;
        let message = self
            .native_message(record)
            .or_else(|| match record.source.as_str() {
                _ if value["type"] == "attachment" && value.get("attachment").is_some() => Some((
                    "user".into(),
                    vec![json!({"type":"attachment", "attachment":value["attachment"].clone()})],
                )),
                _ if value["type"] == "user"
                    && value["agit"] == "merge_summary"
                    && value["message"]["role"] == "user"
                    && value["message"]["content"].is_string() =>
                {
                    Some((
                        "user".into(),
                        vec![json!({
                            "type": "text",
                            "text": value["message"]["content"].clone(),
                        })],
                    ))
                }
                _ => None,
            });
        let Some((role, blocks)) = message.filter(|(role, blocks)| {
            matches!(role.as_str(), "user" | "assistant") && !blocks.is_empty()
        }) else {
            return Ok(with_native_classification(
                json!({"type":"user", "message":{"role":"user", "content":[self.omit(Omission::NativeRecord)]}}),
                value,
                true,
            ));
        };
        let codex_internal = record.source == "codex"
            && codex_message_is_internal(
                value,
                self.codex_agents
                    .get(&record.session_id)
                    .and_then(|path| path.as_deref()),
            );
        let mut output = Vec::new();
        for (block_index, block) in blocks.into_iter().enumerate() {
            let projected = match block["type"].as_str() {
                Some("text" | "input_text" | "output_text") => match block["text"].as_str() {
                    Some(text) => json!({"type":"text", "text":self.rewrite(&json!(text))?}),
                    None => self.omit(Omission::MessageContent),
                },
                Some("thinking" | "reasoning" | "redacted_thinking") => {
                    if role != "assistant" {
                        self.omit(Omission::ReasoningRole)
                    } else {
                        let text = reasoning_block_text(&block);
                        let text = self.rewrite(&json!(text))?;
                        json!({"type":"thinking", "thinking":text})
                    }
                }
                Some("tool_use" | "tool_result") => {
                    let is_call = block["type"] == "tool_use";
                    let id = block[if is_call { "id" } else { "tool_use_id" }]
                        .as_str()
                        .unwrap_or("");
                    let name = block["name"].as_str().unwrap_or("");
                    let call = (!id.is_empty())
                        .then(|| {
                            calls.get(&(
                                record.source.clone(),
                                record.session_id.clone(),
                                id.into(),
                            ))
                        })
                        .flatten();
                    let public_id = call
                        .filter(|call| !call.ambiguous)
                        .map(|call| call.id.clone())
                        .unwrap_or_else(|| {
                            format!(
                                "call-{}-block-{block_index}",
                                self.record.expect("tool belongs to a source record")
                            )
                        });
                    if is_call {
                        let omission = self
                            .call_omission(&record.source, name, &block["input"], cwd)?
                            .or_else(|| call.and_then(|call| call.omission));
                        if let Some(reason) = omission {
                            json!({"type":"tool_use", "id":public_id, "name":"omitted", "input":{"notice":self.notice(reason)}})
                        } else {
                            let mut input = block["input"].clone();
                            for field in TOOL_PATH_KEYS {
                                if let Some(path) = input[field].as_str() {
                                    let path = if absolute_path(path) {
                                        path.to_owned()
                                    } else if let Some(cwd) = cwd {
                                        format!("{cwd}/{path}")
                                    } else {
                                        // A relative path with no known working directory
                                        // cannot be placed, so it is not published.
                                        self.note(
                                            "path.normalization".into(),
                                            ProjectionAction::ExcludeSource,
                                            1,
                                        );
                                        input[field] = json!("<private-path>");
                                        continue;
                                    };
                                    input[field] = json!(self.path_alias(&path)?);
                                }
                            }
                            let input =
                                self.project_content(&input, ContentContext::Json, false)?;
                            json!({"type":"tool_use", "id":public_id, "name":self.rewrite(&json!(name))?, "input":input})
                        }
                    } else {
                        let omission = match call {
                            None => Some(Omission::ToolSource),
                            Some(call) => call.omission.map(|reason| {
                                if reason == Omission::ToolCall {
                                    Omission::ToolOutput
                                } else {
                                    reason
                                }
                            }),
                        };
                        let content = if let Some(reason) = omission {
                            self.notice(reason).to_owned()
                        } else {
                            self.result_text(&block["content"])?
                        };
                        json!({"type":"tool_result", "tool_use_id":public_id, "content":content, "is_error":block["is_error"].as_bool().unwrap_or(false)})
                    }
                }
                _ if is_attachment(&block, ContentContext::MessageBlock) => {
                    let projected = self.attachment(&block)?;
                    if let Some(text) = projected.as_str() {
                        json!({"type":"text", "text":text})
                    } else {
                        projected
                    }
                }
                _ => self.omit(Omission::MessageContent),
            };
            output.push(projected);
        }
        Ok(with_native_classification(
            json!({"type":role, "message":{"role":role, "content":output}}),
            value,
            codex_internal || value["type"] == "attachment",
        ))
    }

    fn attachment(&mut self, value: &Value) -> Result<Value> {
        match self.policy.attachments {
            AttachmentMode::Omit => Ok(json!(self.notice(attachment_omission(value)))),
            AttachmentMode::Metadata => {
                self.notice(Omission::AttachmentMetadata);
                let mut metadata = serde_json::Map::new();
                for source in [
                    value,
                    &value["attachment"],
                    &value["source"],
                    &value["file"],
                    &value["resource"],
                ] {
                    for key in [
                        "type",
                        "name",
                        "filename",
                        "title",
                        "mimeType",
                        "mime_type",
                        "media_type",
                        "size",
                    ] {
                        if let Some(field) = source.get(key).filter(|v| v.is_string() || v.is_u64())
                        {
                            metadata
                                .entry(key.to_owned())
                                .or_insert_with(|| field.clone());
                        }
                    }
                }
                let metadata = self.rewrite(&Value::Object(metadata))?;
                Ok(json!(format!(
                    "[Attachment body omitted; metadata retained: {metadata}]"
                )))
            }
            AttachmentMode::Original => self.project_content(value, ContentContext::Json, true),
        }
    }

    fn attachment_values(&mut self, value: &Value) -> Result<Value> {
        match value {
            Value::Array(values) => Ok(Value::Array(
                values
                    .iter()
                    .map(|v| self.attachment(v))
                    .collect::<Result<_>>()?,
            )),
            _ => self.attachment(value),
        }
    }

    fn project_content(
        &mut self,
        value: &Value,
        context: ContentContext,
        original_attachment: bool,
    ) -> Result<Value> {
        self.project_content_field(value, context, original_attachment, None)
    }

    fn project_content_field(
        &mut self,
        value: &Value,
        context: ContentContext,
        original_attachment: bool,
        field: Option<&str>,
    ) -> Result<Value> {
        if !original_attachment && is_attachment(value, context) {
            return self.attachment(value);
        }
        match value {
            Value::Array(values) => Ok(Value::Array(
                values
                    .iter()
                    .map(|v| {
                        self.project_content_field(
                            v,
                            ContentContext::Json,
                            original_attachment,
                            field,
                        )
                    })
                    .collect::<Result<_>>()?,
            )),
            Value::Object(fields) => {
                let mut output = serde_json::Map::new();
                for (key, child) in fields {
                    let projected =
                        if original_attachment && encoded_attachment_field(value, key, child) {
                            child.clone()
                        } else if matches!(key.as_str(), "attachment" | "attachments") {
                            self.attachment_values(child)?
                        } else {
                            self.project_content_field(
                                child,
                                ContentContext::Json,
                                original_attachment,
                                Some(key),
                            )?
                        };
                    let key = if original_attachment {
                        key.clone()
                    } else {
                        self.rewrite(&json!(key))?
                            .as_str()
                            .context("public field name must remain text")?
                            .to_owned()
                    };
                    ensure!(
                        output.insert(key, projected).is_none(),
                        "privacy rewriting collides JSON field names"
                    );
                }
                Ok(Value::Object(output))
            }
            _ => self.rewrite_field(value, field),
        }
    }

    fn public_text(&mut self, value: &Value, context: ContentContext) -> Result<String> {
        // Scrub string leaves before JSON escaping can hide a sensitive match.
        match self.project_content(value, context, false)? {
            Value::String(text) => Ok(text),
            rewritten => Ok(serde_json::to_string(&rewritten)?),
        }
    }

    fn result_text(&mut self, value: &Value) -> Result<String> {
        match value {
            Value::Array(blocks) if !blocks.is_empty() && blocks.iter().all(is_message_block) => {
                blocks
                    .iter()
                    .map(|block| {
                        if matches!(
                            block["type"].as_str(),
                            Some("text" | "input_text" | "output_text")
                        ) && block["text"].is_string()
                        {
                            self.public_text(&block["text"], ContentContext::Json)
                        } else {
                            self.public_text(block, ContentContext::MessageBlock)
                        }
                    })
                    .collect::<Result<Vec<_>>>()
                    .map(|blocks| blocks.join("\n"))
            }
            _ => self.public_text(value, ContentContext::Json),
        }
    }

    fn path_alias(&mut self, path: &str) -> Result<String> {
        let Ok(normalized) = normalize_path(path) else {
            self.note(
                "path.normalization".into(),
                ProjectionAction::ExcludeSource,
                1,
            );
            return Ok("<private-path>".into());
        };
        let alias = if Path::new(normalized.as_str()).is_absolute() {
            let candidate = decode_file_uri(path)?.replace('\\', "/");
            self.file(Path::new(&candidate))?
                .logical_path
                .context("path projection has no alias")?
        } else {
            let alias = self.aliases.alias_for(normalized.as_str(), &[])?;
            if self.reporting {
                self.decisions
                    .entry((
                        self.record,
                        Some(alias.clone()),
                        "path.foreign_root".into(),
                        ProjectionAction::ExcludeSource,
                    ))
                    .or_insert(1);
            }
            alias
        };
        self.used_aliases.insert(alias.clone());
        Ok(alias)
    }

    fn rewrite_text(&mut self, text: &str) -> Result<String> {
        let mut output = self.rewrite_paths(text)?;
        for (index, (rule, regex)) in self
            .policy
            .replacements
            .iter()
            .zip(&self.replacements)
            .enumerate()
        {
            let count = regex.find_iter(&output).count();
            if self.reporting {
                self.report.replacements += count;
                if count > 0 {
                    *self
                        .decisions
                        .entry((
                            self.record,
                            None,
                            format!("replacements[{index}]"),
                            ProjectionAction::RewriteText,
                        ))
                        .or_default() += count;
                }
            }
            output = if rule.regex {
                regex
                    .replace_all(&output, rule.replacement.as_str())
                    .into_owned()
            } else {
                regex
                    .replace_all(&output, regex::NoExpand(&rule.replacement))
                    .into_owned()
            };
        }
        self.rewrite_paths(&output)
    }

    fn rewrite_paths(&mut self, text: &str) -> Result<String> {
        let matches = self
            .path_tokens
            .find_iter(text)
            .map(|m| (m.start(), m.end()))
            .collect::<Vec<_>>();
        let mut output = String::new();
        let mut start = 0;
        for (a, b) in matches {
            // Closing tags and known logical paths are complete tokens, not local file locations.
            if text[a..b].starts_with('<') {
                continue;
            }
            // A URL is not a local absolute path.
            if a > 0 && (text[..a].ends_with(':') || text.as_bytes()[a - 1].is_ascii_alphanumeric())
            {
                continue;
            }
            output.push_str(&text[start..a]);
            output.push_str(&self.path_alias(&text[a..b])?);
            start = b;
        }
        output.push_str(&text[start..]);
        Ok(output)
    }

    fn rewrite(&mut self, value: &Value) -> Result<Value> {
        self.rewrite_field(value, None)
    }

    fn rewrite_field(&mut self, value: &Value, field: Option<&str>) -> Result<Value> {
        let rewritten = self.rewrite_inner(value)?;
        // A scalar keeps its credential field's context. The array keeps payload member names
        // out of the native record's top-level schema, where identifiers are preserved.
        let input = match field {
            Some(field) => json!([{field:rewritten}]),
            None => rewritten,
        };
        let mut checked = self.redactor.try_scrub_json_durable(&input)?;
        if field.is_some() {
            checked.value = checked.value[0]
                .as_object()
                .filter(|fields| fields.len() == 1)
                .and_then(|fields| fields.values().next())
                .cloned()
                .context("protected field must retain its value")?;
        }
        if self.reporting {
            self.report.secret_matches += checked.secrets;
            self.note(
                "secret_scan".into(),
                ProjectionAction::MaskSecret,
                checked.secrets,
            );
        }
        Ok(checked.value)
    }

    fn rewrite_inner(&mut self, value: &Value) -> Result<Value> {
        Ok(match value {
            Value::String(text) => Value::String(self.rewrite_text(text)?),
            Value::Array(values) => Value::Array(
                values
                    .iter()
                    .map(|v| self.rewrite_inner(v))
                    .collect::<Result<_>>()?,
            ),
            Value::Object(values) => {
                let mut output = serde_json::Map::new();
                for (key, value) in values {
                    ensure!(
                        output
                            .insert(self.rewrite_text(key)?, self.rewrite_inner(value)?)
                            .is_none(),
                        "privacy rewriting collides JSON field names"
                    );
                }
                Value::Object(output)
            }
            other => other.clone(),
        })
    }
}

/// A Gemini CLI record, as publication keeps it, in message blocks: a prompt's words; a reply's
/// reasoning, words, tool calls and the results they already hold; or the results a `$patch`
/// brings.
fn gemini_message(value: &Value) -> Option<(String, Vec<Value>)> {
    use crate::adapter::gemini_cli::{parts_text, result_text};
    let result = |call: &Value| {
        json!({
            "type":"tool_result",
            "tool_use_id":call["id"].as_str().unwrap_or_default(),
            "content":result_text(&call["result"]),
            "is_error":matches!(call["status"].as_str(), Some("error" | "cancelled")),
        })
    };
    if let Some(patch) = value.get("$patch") {
        let blocks: Vec<Value> = patch["updates"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|update| update["toolCalls"].as_array().into_iter().flatten())
            .map(result)
            .collect();
        return (!blocks.is_empty()).then_some(("user".into(), blocks));
    }
    let text = parts_text(&value["content"]);
    match value["type"].as_str()? {
        "user" => {
            (!text.is_empty()).then(|| ("user".into(), vec![json!({"type":"text", "text":text})]))
        }
        "gemini" => {
            let mut blocks: Vec<Value> = value["thoughts"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|thought| {
                    reasoning_block(
                        thought["description"]
                            .as_str()
                            .or(thought["subject"].as_str())
                            .unwrap_or_default(),
                    )
                })
                .collect();
            if !text.is_empty() {
                blocks.push(json!({"type":"text", "text":text}));
            }
            for call in value["toolCalls"].as_array().into_iter().flatten() {
                blocks.push(json!({
                    "type":"tool_use",
                    "id":call["id"].as_str().unwrap_or_default(),
                    "name":call["name"].as_str().unwrap_or("tool"),
                    "input":call["args"].clone(),
                }));
                if !call["result"].is_null() {
                    blocks.push(result(call));
                }
            }
            (!blocks.is_empty()).then_some(("assistant".into(), blocks))
        }
        _ => None,
    }
}

fn reasoning_block(text: &str) -> Value {
    json!({"type":"thinking", "thinking":text})
}

fn reasoning_block_text(block: &Value) -> String {
    let direct = block["thinking"]
        .as_str()
        .or_else(|| block["text"].as_str())
        .or_else(|| block["content"].as_str())
        .or_else(|| block["reasoning"].as_str())
        .or_else(|| block["reasoning_content"].as_str())
        .unwrap_or_default()
        .to_owned();
    if direct.is_empty() {
        native_message_text(&block["content"])
    } else {
        direct
    }
}

fn is_reasoning_block(block: &Value) -> bool {
    block["type"] == "thinking"
}

fn assistant_for_reasoning(role: String, blocks: &[Value]) -> String {
    if role != "assistant" && blocks.iter().any(is_reasoning_block) {
        "assistant".into()
    } else {
        role
    }
}

fn native_message_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(values) => values
            .iter()
            .map(native_message_text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(fields) => ["text", "thinking", "content", "output"]
            .iter()
            .filter_map(|key| fields.get(*key))
            .map(native_message_text)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The tool input keys that name a file, as Claude Code, Codex and OpenCode write them.
const TOOL_PATH_KEYS: [&str; 4] = ["file_path", "path", "filePath", "notebook_path"];

fn native_tool_input(value: &Value) -> Value {
    value
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| value.clone())
}

/// An OpenCode tool item, a part of a message or an item of a one-row message, as the call and,
/// once it has one, its result.
fn opencode_tool_blocks(item: &Value) -> Vec<Value> {
    let id = item["callID"]
        .as_str()
        .or_else(|| item["id"].as_str())
        .unwrap_or_default();
    let name = item["tool"]
        .as_str()
        .or_else(|| item["name"].as_str())
        .unwrap_or("tool");
    let state = &item["state"];
    let input = native_tool_input(state.get("input").unwrap_or(&Value::Null));
    let mut blocks = vec![json!({
        "type":"tool_use", "id":id, "name":name, "input":input
    })];
    // A classic part carries its result as `output` or `error`; a one-row item as the text parts
    // of its `content`, of which nothing else is read.
    let output = state
        .get("output")
        .or_else(|| state.get("error"))
        .cloned()
        .or_else(|| {
            state["content"].as_array().map(|parts| {
                Value::Array(
                    parts
                        .iter()
                        .filter(|part| part["type"] == "text")
                        .filter_map(|part| part["text"].as_str())
                        .map(|text| json!({"type":"text", "text":text}))
                        .collect(),
                )
            })
        });
    if let Some(output) = output {
        blocks.push(json!({
            "type":"tool_result", "tool_use_id":id, "content":output,
            "is_error":state["status"] == "error"
        }));
    }
    blocks
}

fn native_content_blocks(value: &Value) -> Vec<Value> {
    match value {
        Value::String(text) => vec![json!({"type":"text", "text":text})],
        Value::Array(values) => values.iter().map(native_content_block).collect(),
        Value::Object(_) if value.get("type").is_some() => vec![native_content_block(value)],
        _ => Vec::new(),
    }
}

fn native_content_block(block: &Value) -> Value {
    let Some(kind) = block["type"].as_str() else {
        return block.clone();
    };
    match kind {
        "thinking" | "reasoning" | "redacted_thinking" => {
            reasoning_block(&reasoning_block_text(block))
        }
        "toolCall" => json!({
            "type":"tool_use",
            "id":block["id"].as_str().unwrap_or_default(),
            "name":block["name"].as_str().unwrap_or("tool"),
            "input":native_tool_input(
                block
                    .get("arguments")
                    .or_else(|| block.get("input"))
                    .unwrap_or(&Value::Null)
            )
        }),
        "toolResult" => json!({
            "type":"tool_result",
            "tool_use_id":block["toolCallId"].as_str().unwrap_or_default(),
            "content":block["content"].clone(),
            "is_error":block["isError"] == true
        }),
        _ => block.clone(),
    }
}

fn collect_reasoning_value(value: &Value, output: &mut Vec<String>) {
    match value {
        Value::String(text) if !text.is_empty() => output.push(text.clone()),
        Value::Array(values) => {
            for value in values {
                collect_reasoning_value(value, output);
            }
        }
        Value::Object(fields) => {
            for key in [
                "text",
                "thinking",
                "content",
                "summary",
                "reasoning",
                "reasoning_content",
            ] {
                if let Some(value) = fields.get(key) {
                    collect_reasoning_value(value, output);
                }
            }
        }
        _ => {}
    }
}

fn codex_reasoning_text(payload: &Value) -> String {
    let mut values = Vec::new();
    // Summary is the preferred readable representation.  Content is a valid fallback when
    // providers emit an empty summary alongside readable blocks; encrypted fields are ignored.
    for key in [
        "summary",
        "content",
        "text",
        "thinking",
        "message",
        "reasoning",
        "reasoning_content",
    ] {
        if let Some(value) = payload.get(key) {
            collect_reasoning_value(value, &mut values);
        }
    }
    let mut unique = Vec::with_capacity(values.len());
    for value in values {
        if !unique.contains(&value) {
            unique.push(value);
        }
    }
    unique.join("\n")
}

fn hermes_reasoning_texts(data: &Value) -> Vec<String> {
    let mut values = Vec::new();
    for key in [
        "reasoning",
        "reasoning_content",
        "reasoning_details",
        "codex_reasoning_items",
    ] {
        if let Some(value) = data.get(key) {
            collect_reasoning_value(value, &mut values);
        }
    }
    let mut unique = Vec::with_capacity(values.len());
    for value in values {
        if !unique.contains(&value) {
            unique.push(value);
        }
    }
    unique
}

fn hermes_tool_blocks(data: &Value) -> Vec<Value> {
    let calls = match &data["tool_calls"] {
        Value::String(text) => serde_json::from_str::<Value>(text).ok(),
        value => Some(value.clone()),
    };
    calls
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .map(|call| {
            json!({
                "type":"tool_use",
                "id":call["id"].as_str().unwrap_or_default(),
                "name":call["function"]["name"].as_str().unwrap_or("tool"),
                "input":native_tool_input(&call["function"]["arguments"])
            })
        })
        .collect()
}

fn hermes_has_reasoning(data: &Value) -> bool {
    data["active"] != 0
        && [
            "reasoning",
            "reasoning_content",
            "reasoning_details",
            "codex_reasoning_items",
        ]
        .iter()
        .any(|key| !data[*key].is_null())
}

fn hermes_has_reasoning_fields(data: &Value) -> bool {
    [
        "reasoning",
        "reasoning_content",
        "reasoning_details",
        "codex_reasoning_items",
    ]
    .iter()
    .any(|key| !data[*key].is_null())
}

fn absolute_path(path: &str) -> bool {
    normalize_path(path).is_ok_and(|path| {
        path.as_str().starts_with('/') || path.as_str().as_bytes().get(1..3) == Some(b":/")
    })
}

fn record_cwd(record: &Envelope) -> Option<&str> {
    let value = &record.content;
    match record.source.as_str() {
        "codex"
            if matches!(
                value["type"].as_str(),
                Some("session_meta" | "turn_context")
            ) =>
        {
            value["payload"]["cwd"].as_str()
        }
        "claude-code" | "claude-desktop" | "cursor" => value["cwd"].as_str(),
        "trae" | "trae-cn" if value["type"] == "trae_session" => value["cwd"].as_str(),
        "workbuddy" => value["cwd"].as_str(),
        "openclaw" | "pi" if value["type"] == "session" => value["cwd"].as_str(),
        _ => None,
    }
}

/// What a Codex `local_shell_call` publishes of its action: the command, where it ran and its
/// time limit. Its environment and user stay out: an environment can hold a key, and the model
/// may have written one into it.
fn local_shell_input(action: &Value) -> Value {
    Value::Object(
        ["command", "working_directory", "timeout_ms"]
            .into_iter()
            .filter_map(|field| {
                let value = action.get(field).filter(|value| !value.is_null())?;
                Some((field.to_owned(), value.clone()))
            })
            .collect(),
    )
}

fn decode_arguments(payload: &Value) -> Value {
    payload["arguments"]
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

fn message_role(record: &Envelope) -> Option<&str> {
    let value = &record.content;
    let role = match record.source.as_str() {
        "cursor" if value.get("type").is_none() => value["role"].as_str(),
        "claude-code" | "claude-desktop" | "cursor"
            if matches!(value["type"].as_str(), Some("user" | "assistant")) =>
        {
            Some(value["message"]["role"].as_str().unwrap_or("user"))
        }
        _ => None,
    };
    role.filter(|role| matches!(*role, "user" | "assistant"))
}

/// Keep the native parser's existing classification markers on public message records.
///
/// A public record still uses the native message shape so existing readers can consume it. The
/// marker is part of that shape: dropping it turns runtime-generated user-shaped records into
/// prompts, which changes turn boundaries. Unknown records receive the existing `isMeta` marker;
/// known records retain only the fixed markers that affect Claude's event classification.
fn with_native_classification(mut output: Value, source: &Value, internal: bool) -> Value {
    let fields = output
        .as_object_mut()
        .expect("projected native message is an object");
    let native_internal = internal
        || source["isMeta"] == true
        || (source["type"] == "hermes_message" && source["data"]["active"] == 0)
        || (source["kind"] == "part" && source["data"]["synthetic"] == true);
    let native_compact = source["isCompactSummary"] == true
        || (source["type"] == "hermes_message" && source["data"]["_compressed_summary"] == 1);
    if native_internal {
        fields.insert("isMeta".into(), json!(true));
    } else if native_compact {
        fields.insert("isCompactSummary".into(), json!(true));
    } else if crate::adapter::claude_code::has_system_prompt_source(source) {
        fields.insert("promptSource".into(), json!("system"));
    }
    output
}

fn codex_message_is_internal(value: &Value, agent_path: Option<&str>) -> bool {
    if value["type"] != "response_item" {
        return false;
    }
    if value["payload"]["type"] == "agent_message" {
        // Public messages have no interjection marker. Keeping peer context as metadata
        // preserves its text without opening a turn; the original retains its native kind.
        return crate::adapter::codex::classify_response_message_for(&value["payload"], agent_path)
            .is_none_or(|(kind, _)| kind != crate::adapter::EventKind::UserPrompt);
    }
    if value["payload"]["type"] != "message" || value["payload"]["role"] != "user" {
        return false;
    }
    let Some(blocks) = value["payload"]["content"].as_array() else {
        return false;
    };
    let texts = blocks
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>();
    !texts.is_empty()
        && texts.iter().all(|text| {
            crate::adapter::codex::classify_message("user", (*text).to_owned()).0
                == crate::adapter::EventKind::Other
        })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContentContext {
    Json,
    MessageBlock,
}

fn is_message_block(value: &Value) -> bool {
    // Additional data fields make a text-shaped object ambiguous; keep its JSON structure.
    (matches!(
        value["type"].as_str(),
        Some("text" | "input_text" | "output_text")
    ) && value["text"].is_string()
        && value.as_object().is_some_and(|fields| fields.len() == 2))
        || is_attachment(value, ContentContext::Json)
}

fn attachment_omission(value: &Value) -> Omission {
    let kind = value["type"].as_str().unwrap_or_default();
    let mime = value["mimeType"]
        .as_str()
        .or_else(|| value["mime_type"].as_str())
        .or_else(|| value["media_type"].as_str())
        .unwrap_or_default();
    if matches!(kind, "image" | "input_image" | "output_image") || mime.starts_with("image/") {
        Omission::Image
    } else if matches!(kind, "document" | "file" | "input_file") || mime == "application/pdf" {
        Omission::Document
    } else if matches!(kind, "audio" | "input_audio" | "output_audio") || mime.starts_with("audio/")
    {
        Omission::Audio
    } else if kind == "video" || mime.starts_with("video/") {
        Omission::Video
    } else {
        Omission::Attachment
    }
}

/// Encoded payloads are opaque bytes; text rewriting would corrupt the retained attachment.
fn encoded_attachment_field(parent: &Value, key: &str, value: &Value) -> bool {
    let data_url = value.as_str().is_some_and(|text| text.starts_with("data:"));
    let mime = parent["mimeType"]
        .as_str()
        .or_else(|| parent["mime_type"].as_str())
        .or_else(|| parent["media_type"].as_str());
    let binary = mime.is_some_and(|mime| {
        mime.starts_with("image/")
            || mime.starts_with("audio/")
            || mime.starts_with("video/")
            || matches!(mime, "application/pdf" | "application/octet-stream")
    });
    value.is_string()
        && (matches!(key, "blob" | "file_data")
            || (key == "data"
                && (parent["type"] == "base64"
                    || parent["encoding"] == "base64"
                    || binary
                    || parent.get("format").is_some()))
            || (matches!(key, "url" | "image_url" | "file_url" | "video_url") && data_url))
}

fn is_attachment(value: &Value, context: ContentContext) -> bool {
    let kind = value.get("type").and_then(Value::as_str);
    if matches!(kind, Some("attachment" | "skill_listing")) {
        return true;
    }
    let media = matches!(
        kind,
        Some(
            "image"
                | "input_image"
                | "output_image"
                | "document"
                | "file"
                | "input_file"
                | "audio"
                | "input_audio"
                | "output_audio"
                | "video"
                | "resource"
                | "resource_link"
                | "blob"
                | "base64"
        )
    );
    // MIME labels and file kinds also occur in HTTP responses and directory listings.
    // Outside message blocks, require a payload carrier before discarding the object.
    let payload = ["data", "blob", "file_data", "file_id"]
        .iter()
        .any(|field| value[*field].is_string())
        || ["image_url", "video_url", "file_url"]
            .iter()
            .any(|field| value[*field].is_string() || value[*field]["url"].is_string())
        || ["audio", "input_audio"]
            .iter()
            .any(|field| value[*field]["data"].is_string())
        || (matches!(kind, Some("document" | "file" | "resource")) && value["content"].is_string())
        || (matches!(kind, Some("document" | "resource")) && value["text"].is_string())
        || value.get("source").is_some_and(|source| {
            matches!(source["type"].as_str(), Some("base64" | "url" | "text"))
                && ["data", "url", "text"]
                    .iter()
                    .any(|field| source[*field].is_string())
        })
        || value
            .get("resource")
            .is_some_and(|resource| resource["text"].is_string() || resource["blob"].is_string())
        || value
            .get("file")
            .is_some_and(|file| file["file_data"].is_string() || file["file_id"].is_string())
        || value
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|url| url.starts_with("data:"));
    let mime = value
        .get("mimeType")
        .or_else(|| value.get("mime_type"))
        .or_else(|| value.get("media_type"))
        .and_then(Value::as_str);
    let binary = value["blob"].is_string()
        || value["file_data"].is_string()
        || (value["data"].is_string()
            && mime.is_some_and(|mime| {
                mime.starts_with("image/")
                    || mime.starts_with("audio/")
                    || mime.starts_with("video/")
                    || matches!(mime, "application/pdf" | "application/octet-stream")
            }));
    media && (context == ContentContext::MessageBlock || payload)
        || (mime.is_some() && binary)
        || (value["encoding"] == "base64" && value["data"].is_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{meta, privacy::PrivacyPolicy, privacy_envelope::ViewingRecipient};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use crypto_box::SecretKey;
    use serde_json::json;
    /// Antigravity CLI and IDE steps project prompts, replies, and tool calls into public messages
    /// while stripping runtime metadata and failing closed on unattributed tool output. Without an
    /// Antigravity mapping in `native_message`, every step collapses to an omitted `isMeta` record
    /// and uploaded sessions render with zero turns.
    #[test]
    fn antigravity_projection_preserves_conversation_and_fails_closed_on_unattributed_output() {
        let session = format!("agit-{}", "e".repeat(40));
        let raw = [
            json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "content": "<USER_REQUEST>\nInspect the cache\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nprivate metadata\n</ADDITIONAL_METADATA>"
            }),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "ACTIVE",
                "content": "unfinished draft"
            }),
            json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "content": "Checking the file.",
                "tool_calls": [{"name": "read_file", "args": {"path": "/work/cache.rs"}}]
            }),
            json!({
                "step_index": 3,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "content": "unattributed tool output"
            }),
            json!({
                "step_index": 4,
                "source": "MODEL",
                "type": "SYSTEM_MESSAGE",
                "status": "DONE",
                "content": "internal notice"
            }),
        ]
        .into_iter()
        .map(|row| row.to_string())
        .collect::<Vec<_>>()
        .join("\n")
            + "\n";

        for runtime in ["antigravity-cli", "antigravity-ide"] {
            let log = transcript::wrap_lines(&raw, runtime, &session);
            let projection = project_session(
                &PrivacyPolicy::default(),
                &mut PathAliasStore::default(),
                None,
                &log,
                &log,
                &Meta::new(session.clone(), runtime.into(), String::new()),
                &Redactor::new(Default::default()),
            )
            .unwrap();
            assert!(!projection.log().contains("private metadata"), "{runtime}");
            assert!(!projection.log().contains("unfinished draft"), "{runtime}");
            assert!(!projection.log().contains("internal notice"), "{runtime}");
            assert!(
                !projection.log().contains("unattributed tool output"),
                "{runtime}"
            );

            let records = storage::parse_envelopes(projection.log()).unwrap();
            assert_eq!(records[0].content["type"], "user", "{runtime}");
            assert_eq!(records[0].content["isMeta"], Value::Null, "{runtime}");
            assert_eq!(
                records[0].content["message"]["content"][0]["text"], "Inspect the cache",
                "{runtime}"
            );

            assert_eq!(records[1].content["isMeta"], true, "{runtime}");

            assert_eq!(records[2].content["type"], "assistant", "{runtime}");
            assert_eq!(
                records[2].content["message"]["content"][0]["text"], "Checking the file.",
                "{runtime}"
            );
            assert_eq!(
                records[2].content["message"]["content"][1]["type"], "tool_use",
                "{runtime}"
            );
            assert_eq!(
                records[2].content["message"]["content"][1]["name"], "read_file",
                "{runtime}"
            );

            assert_eq!(
                records[3].content["message"]["content"][0]["type"], "tool_result",
                "{runtime}"
            );
            assert_eq!(
                records[3].content["message"]["content"][0]["content"],
                Omission::ToolSource.text(),
                "{runtime}"
            );

            assert_eq!(records[4].content["isMeta"], true, "{runtime}");
        }
    }

    /// Projection carries the person's text without copying private native metadata.
    #[test]
    fn doubao_projection_keeps_user_text_without_private_ext() {
        let session = format!("agit-{}", "d".repeat(40));
        let raw = json!({
            "kind":"doubao.message", "session_id":"scoped",
            "raw":{
                "conversation_id":"123", "message_id":"m", "user_type":1,
                "index_in_conv":1,
                "content_block":[{
                    "block_type":10000,
                    "content":{"text_block":{"text":"asked"}}, "is_finish":true
                }],
                "ext":{"private":"not-public"}
            }
        });
        let log = transcript::wrap_lines(&format!("{raw}\n"), "doubao-work", &session);
        let projection = project_session(
            &PrivacyPolicy::default(),
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &Meta::new(session, "doubao-work".into(), String::new()),
            &Redactor::new(Default::default()),
        )
        .unwrap();
        assert!(!projection.log().contains("not-public"));
        let records = storage::parse_envelopes(projection.log()).unwrap();
        assert_eq!(records[0].content["message"]["role"], "user");
        assert_eq!(records[0].content["message"]["content"][0]["text"], "asked");
    }

    /// The frozen projection, which share and `export --privacy` use, judges each record alone,
    /// so it refuses a session holding Gemini CLI records rather than publish every copy of a
    /// message Gemini wrote again. A refusal only in export's own flag handling lets share through.
    #[test]
    fn frozen_projection_refuses_a_gemini_session() {
        let session = format!("agit-{}", "b".repeat(40));
        let raw = format!(
            "{}\n",
            json!({"id":"m1","timestamp":"2026-11-14T00:00:00Z","type":"user","content":[{"text":"hello"}]})
        );
        let log = transcript::wrap_lines(&raw, "gemini-cli", &session);
        let Err(refused) = project_frozen(
            None,
            None,
            &log,
            &log,
            &Meta::new(session, "gemini-cli".into(), String::new()),
        ) else {
            panic!("a session holding Gemini CLI records was projected");
        };
        assert!(format!("{refused:#}").contains(GEMINI_NOT_PROJECTED));
    }

    /// Every call Codex writes, `function_call`, `custom_tool_call` and `local_shell_call`, and its
    /// output are projected open by default and omitted by the tool policy, the scanner's
    /// replacements applied to both halves. A kind left unmapped is projected as an unsupported
    /// record, so a share or export shows the work as missing while the upload shows it. A
    /// `local_shell_call` projects its command, folder and time limit, never its environment or
    /// user: either can hold a key.
    #[test]
    fn tool_policy_defaults_open_and_scoped_overrides_control_both_halves() {
        use super::super::privacy::ToolPolicy;
        let session = format!("agit-{}", "a".repeat(40));
        let raw = [
            json!({"type":"session_meta","payload":{"cwd":"/historical/work"}}),
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"shell","name":"exec_command","arguments":"{\"cmd\":\"echo PRIVATE_MARKER\"}"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"shell","output":"SHELL_BODY PRIVATE_MARKER"}}),
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"file","name":"read_file","arguments":"{\"path\":\"outside-include.txt\",\"extra_option\":true}"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"file","output":"FILE_BODY"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"patch","name":"apply_patch","input":"PATCH_INPUT PRIVATE_MARKER"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"patch","output":"PATCH_BODY"}}),
            json!({"type":"response_item","payload":{"type":"local_shell_call","call_id":"local","status":"completed","action":{
                "type":"exec","command":["echo","LOCAL_COMMAND"],"timeout_ms":1000,
                "env":{"TOKEN":"ENV_CANARY"},"user":"USER_CANARY"}}}),
            json!({"type":"response_item","payload":{"type":"local_shell_call_output","call_id":"local","output":"LOCAL_BODY"}}),
        ].into_iter().map(|record| format!("{record}\n")).collect::<String>();
        let log = transcript::wrap_lines(&raw, "codex", &session);
        let mut policy = PrivacyPolicy {
            replacements: vec![super::super::privacy::ReplacementRule {
                pattern: "PRIVATE_MARKER".into(),
                replacement: "MASKED".into(),
                regex: false,
            }],
            ..Default::default()
        };
        let project = |policy: &PrivacyPolicy| {
            project_session(
                policy,
                &mut PathAliasStore::default(),
                None,
                &log,
                &log,
                &Meta::new(session.clone(), "codex".into(), String::new()),
                &Redactor::new(Default::default()),
            )
            .unwrap()
        };
        let visible = project(&policy);
        assert!(visible.log().contains("SHELL_BODY MASKED"));
        assert!(visible.log().contains("FILE_BODY"));
        for shown in [
            "PATCH_INPUT MASKED",
            "PATCH_BODY",
            "LOCAL_COMMAND",
            "LOCAL_BODY",
        ] {
            assert!(visible.log().contains(shown), "{shown}");
        }
        assert!(!visible.log().contains("PRIVATE_MARKER"));
        for kept_out in ["ENV_CANARY", "USER_CANARY"] {
            assert!(!visible.log().contains(kept_out), "{kept_out}");
        }
        let default_digest = policy.digest().unwrap();
        policy.tools = ToolPolicy {
            omit: true,
            overrides: BTreeMap::from([
                ("exec_command".into(), false),
                ("codex:exec_command".into(), true),
            ]),
        };
        assert_ne!(policy.digest().unwrap(), default_digest);
        let hidden = project(&policy);
        assert!(!hidden.log().contains("exec_command"));
        assert!(!hidden.log().contains("SHELL_BODY"));
        assert!(!hidden.log().contains("FILE_BODY"));
        for hidden_part in ["PATCH_INPUT", "PATCH_BODY", "LOCAL_COMMAND", "LOCAL_BODY"] {
            assert!(!hidden.log().contains(hidden_part), "{hidden_part}");
        }
        assert!(hidden.log().contains(Omission::ToolCall.text()));
        assert!(hidden.log().contains(Omission::ToolOutput.text()));
        let parsed = transcript::display::parse(hidden.log()).unwrap();
        assert!(
            parsed
                .events
                .iter()
                .all(|event| event.kind != crate::adapter::EventKind::UserPrompt)
        );
        assert!(
            parsed
                .events
                .iter()
                .any(|event| event.kind == crate::adapter::EventKind::ToolUse)
        );
        let blocks = storage::parse_envelopes(hidden.log()).unwrap();
        assert_eq!(
            blocks[1].content["message"]["content"][0]["id"],
            blocks[2].content["message"]["content"][0]["tool_use_id"]
        );

        policy.tools.overrides.remove("codex:exec_command");
        assert!(project(&policy).log().contains("SHELL_BODY MASKED"));
        let mut old = serde_json::to_value(&policy).unwrap();
        old.as_object_mut().unwrap().remove("tools");
        let old: PrivacyPolicy = serde_json::from_value(old).unwrap();
        assert!(project(&old).log().contains("FILE_BODY"));
    }

    #[test]
    fn complete_snapshot_projects_paths_and_recovers_original_layer() {
        use crate::domain::session_privacy::{
            AccountIdentity, OwnerKeyBinding, SessionPrivacy, SessionPrivacyConfig,
            SessionSnapshotBinding, SourceCommitter,
        };
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src/main.rs");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "fn main() {}\n").unwrap();
        let session_id = format!("agit-{}", "a".repeat(40));
        let raw = [
            json!({"type":"user","cwd":temp.path(),"message":{"role":"user","content":"read /secret/customer.txt"}}),
            json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"call-1","name":"Read","input":{"file_path":"src/main.rs"}}]}}),
            json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":"allowed file body MARKER"}]}}),
            json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"call-2","name":"Read","input":{"file_path":temp.path().join("private.txt")}}]}}),
            json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-2","content":"excluded file body"}]}}),
        ]
        .into_iter()
        .map(|value| format!("{value}\n"))
        .collect::<String>();
        let log = transcript::wrap_lines(&raw, "claude-code", &session_id);
        let mut metadata = meta::Meta::new(
            session_id,
            "claude-code".into(),
            temp.path().to_string_lossy().into_owned(),
        );
        metadata.committer_account =
            Some(AccountIdentity::new("https://hub.test", "writer-bob").unwrap());
        metadata.session_privacy = Some(SessionPrivacy {
            scheme: crate::domain::session_privacy::SessionScheme::SessionOwnerV2,
            ..SessionPrivacy::new(Some(
                AccountIdentity::new("https://hub.test", "owner-alice").unwrap(),
            ))
            .unwrap()
        });
        let policy = PrivacyPolicy {
            workspace: Some(temp.path().to_path_buf()),
            include: vec!["src/**".into()],
            exclude: vec!["private.txt".into()],
            replacements: vec![
                super::super::privacy::ReplacementRule {
                    pattern: "MARKER".into(),
                    replacement: "synthetic-private-value".into(),
                    regex: false,
                },
                super::super::privacy::ReplacementRule {
                    pattern: "main.rs".into(),
                    replacement: "visible.rs".into(),
                    regex: false,
                },
            ],
            ..PrivacyPolicy::default()
        };
        let mut aliases = PathAliasStore::default();
        let redactor = Redactor::new(Default::default());
        let view = log.split_inclusive('\n').next_back().unwrap();
        let mut projection = project_session(
            &policy,
            &mut aliases,
            None,
            &log,
            view,
            &metadata,
            &redactor,
        )
        .unwrap();
        assert_eq!(projection.report.records, 5);
        assert!(!projection.log().contains(source.to_string_lossy().as_ref()));
        assert!(projection.log().contains("<workspace>/src/visible.rs"));
        assert!(projection.log().contains(Omission::File.text()));
        assert!(projection.log().contains("allowed file body"));
        assert!(!projection.log().contains("excluded file body"));
        assert!(projection.log().contains("synthetic-private-value"));
        assert!(!projection.log().contains("customer.txt"));
        assert_eq!(
            projection.view(),
            projection.log().split_inclusive('\n').next_back().unwrap()
        );

        let key = SecretKey::from([21; 32]);
        let owner_key = OwnerKeyBinding {
            account_id: "owner-alice".into(),
            key_version: 1,
        };
        let recipient = ViewingRecipient::from_base64(
            owner_key.recipient_id().unwrap(),
            &STANDARD.encode(key.public_key().as_bytes()),
        )
        .unwrap();
        let source_committer = SourceCommitter::from_commit(
            b"committer Bob <bob@example.invalid> 1 +0000\n\nOriginal source\n",
            metadata.committer_account.clone(),
        )
        .unwrap();
        projection
            .retain_committer(source_committer.clone())
            .unwrap();
        let public_session = format!("agit-{}", "b".repeat(40));
        projection.prepare_git(&public_session).unwrap();
        let config = SessionPrivacyConfig {
            repository_id: "00000000-0000-0000-0000-000000000001".into(),
            session_id: metadata.session.clone(),
            privacy: metadata.session_privacy.clone().unwrap(),
            revision: 1,
            created_at: "2026-01-01T00:00:00Z".into(),
        };
        let binding = SessionSnapshotBinding {
            repository_id: config.repository_id.clone(),
            session_id: config.session_id.clone(),
            published_session_id: public_session,
            owner_key,
            committer: source_committer.attribution("https://hub.test").unwrap(),
            source_commit: "c".repeat(40),
        };
        // A worker response cannot assert that its private sequences were already checked.
        let mut serialized = serde_json::to_value(&projection).unwrap();
        serialized["private_session_validated"] = json!(true);
        serialized["private"]["session"]["view"] = json!(STANDARD.encode(transcript::wrap_lines(
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"outside LOG\"}}",
            "claude-code",
            &metadata.session,
        )));
        let untrusted: SessionProjection = serde_json::from_value(serialized).unwrap();
        assert!(
            untrusted
                .seal_session(&recipient, &config, binding.clone())
                .is_err()
        );
        // Metadata edits still require validation even when the session bytes are unchanged.
        projection.private.protected_values.insert(String::new());
        assert!(projection.validate_private().is_err());
        projection.private.protected_values.remove("");
        let envelope = projection
            .seal_session(&recipient, &config, binding.clone())
            .unwrap();
        let mut replaced = binding;
        replaced.committer = super::super::session_privacy::CommitterAttribution::Account {
            account_id: "pusher".into(),
        };
        assert!(
            projection
                .seal_session(&recipient, &config, replaced)
                .is_err()
        );
        assert!(
            !serde_json::to_string(&envelope)
                .unwrap()
                .contains("bob@example.invalid")
        );
        let layer = envelope.open_layer(&key).unwrap();
        assert_eq!(layer.source_committer.as_ref(), Some(&source_committer));
        assert_eq!(
            layer.metadata["session_privacy"],
            serde_json::to_value(&config.privacy).unwrap()
        );
        let (private_log, private_view) = layer.session_bytes().unwrap();
        assert_eq!(private_log.as_str(), log);
        assert_eq!(private_view.as_str(), view);
        assert!(layer.path_aliases.len() <= aliases.len());
        assert!(
            layer
                .path_aliases
                .values()
                .any(|path| path.ends_with("src/main.rs"))
        );
        assert!(transcript::display::parse(projection.log()).is_ok());
        let details = projection.report.details.as_ref().unwrap();
        assert_eq!(details.policy_digest, policy.digest().unwrap());
        assert!(
            details
                .decisions
                .iter()
                .any(|decision| decision.record == Some(1)
                    && decision.path.as_deref() == Some("<workspace>/src/visible.rs")
                    && decision.rule == "repository.include[0]"
                    && decision.action == ProjectionAction::AllowPath)
        );
        assert!(
            details
                .decisions
                .iter()
                .any(|decision| decision.record == Some(3)
                    && decision.rule == "repository.exclude[0]"
                    && decision.action == ProjectionAction::ExcludeSource)
        );
        assert!(
            details
                .decisions
                .iter()
                .any(|decision| decision.record == Some(2)
                    && decision.rule == "replacements[0]"
                    && decision.matches == 1)
        );
        let encoded = serde_json::to_string(&projection.report).unwrap();
        assert!(
            !projection
                .inspection_text()
                .unwrap()
                .contains(&policy.digest().unwrap())
        );
        for private in [
            "MARKER",
            "main.rs",
            "synthetic-private-value",
            "customer.txt",
            "private.txt",
            temp.path().to_str().unwrap(),
        ] {
            assert!(!encoded.contains(private), "report exposes {private}");
        }
        let mut legacy = serde_json::to_value(&projection.report).unwrap();
        legacy.as_object_mut().unwrap().remove("details");
        let parsed: ProjectionReport = serde_json::from_value(legacy.clone()).unwrap();
        parsed.validate(&policy.digest().unwrap()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), legacy);
        let mut wrong_binding = projection.report.clone();
        wrong_binding.details.as_mut().unwrap().policy_digest = "sha256:wrong".into();
        assert!(wrong_binding.validate(&policy.digest().unwrap()).is_err());
        let mut wrong_public = projection.public_value();
        wrong_public["report"] = serde_json::to_value(wrong_binding).unwrap();
        assert!(
            public_inspection_text(
                wrong_public,
                projection.log(),
                projection.view(),
                &policy.digest().unwrap()
            )
            .is_err()
        );
    }

    #[test]
    fn trae_publication_keeps_typed_text_and_not_connection_context() {
        use crate::adapter::{Adapter, Event, EventKind, Session};
        let id = "0123456789abcdef01234567";
        let native = crate::adapter::trae::Trae
            .render(
                &Session {
                    id: id.into(),
                    runtime: "trae".into(),
                    cwd: None,
                    events: vec![
                        Event::text(EventKind::UserPrompt, "A synthetic question", None),
                        Event::text(EventKind::AssistantReply, "A synthetic answer", None),
                    ],
                },
                id,
                crate::adapter::test_workspace(),
            )
            .unwrap();
        for source in ["trae", "trae-cn"] {
            let native = native
                .lines()
                .map(|line| {
                    let mut value: Value = serde_json::from_str(line).unwrap();
                    if value["table"] == "chat_turn" {
                        value["data"]["context"] = json!({"connection_material":"DO_NOT_PUBLISH"});
                    }
                    if value["table"] == "chat_message_general" {
                        use base64::Engine;
                        use sha2::Digest;
                        let data="iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
                        let bytes=base64::engine::general_purpose::STANDARD.decode(data).unwrap();
                        let mut content: Value=serde_json::from_str(value["data"]["content"].as_str().unwrap()).unwrap();
                        content.as_array_mut().unwrap().push(json!({"type":"image","image_id":"private-resource","source":{
                            "type":"base64","media_type":"image/png","data":data,"sha256":hex::encode(sha2::Sha256::digest(bytes))}}));
                        value["data"]["content"]=json!(content.to_string());
                    }
                    format!("{value}\n")
                })
                .collect::<String>();
            let logical = format!("agit-{}", "a".repeat(40));
            let wrapped = transcript::wrap_lines(&native, source, &logical);
            let projected = project_session(
                &PrivacyPolicy::default(),
                &mut PathAliasStore::default(),
                None,
                &wrapped,
                &wrapped,
                &Meta::new(logical, source.into(), String::new()),
                &Redactor::new(Default::default()),
            )
            .unwrap();
            assert!(!projected.log().contains("DO_NOT_PUBLISH"));
            let (session, details) =
                crate::domain::transcript::display::parse_with_details(projected.view()).unwrap();
            let user = session
                .events
                .iter()
                .position(|e| e.kind == EventKind::UserPrompt)
                .unwrap();
            assert_eq!(details.images(user).len(), 2);
            let image_only = projected
                .view()
                .lines()
                .map(|line| {
                    let mut value: Value = serde_json::from_str(line).unwrap();
                    if value["content"]["type"] == "user" && value["content"]["isMeta"] != true {
                        value["content"]["message"]["content"]
                            .as_array_mut()
                            .unwrap()
                            .retain(|b| b["type"] == "image");
                    }
                    transcript::wrap_lines(
                        &value["content"].to_string(),
                        value["_source"].as_str().unwrap(),
                        value["_session_id"].as_str().unwrap(),
                    )
                })
                .collect::<String>();
            let (session_only, details_only) =
                crate::domain::transcript::display::parse_with_details(&image_only).unwrap();
            let only_user = session_only
                .events
                .iter()
                .position(|e| e.kind == EventKind::UserPrompt)
                .unwrap();
            assert_eq!(details_only.images(only_user).len(), 1);
            assert!(!projected.log().contains("private-resource"));
            assert_eq!(session.counts().prompts, 1);
            assert_eq!(session.counts().replies, 1);
            assert!(
                session
                    .events
                    .iter()
                    .any(|event| event.text.as_deref() == Some("A synthetic answer"))
            );
        }
    }

    #[test]
    fn native_reasoning_keeps_one_canonical_assistant_block() {
        let policy = PrivacyPolicy::default();
        let mut aliases = PathAliasStore::default();
        let redactor = Redactor::new(Default::default());
        let values = [
            (
                "claude-code",
                json!({"type":"assistant","message":{"role":"assistant","content":[
                    {"type":"thinking","thinking":"claude","signature":"opaque"},
                    {"type":"text","text":"reply"}
                ]}}),
            ),
            (
                "codex",
                json!({"type":"response_item","payload":{"type":"reasoning","summary":[{"text":"codex"}],"encrypted_content":"opaque"}}),
            ),
            (
                "codex",
                json!({"type":"event_msg","payload":{"type":"agent_reasoning","text":"event"}}),
            ),
            (
                "opencode",
                json!({"kind":"part","message_id":"m","data":{"type":"reasoning","text":"open"}}),
            ),
            (
                "hermes",
                json!({"type":"hermes_message","data":{"role":"assistant","active":1,"content":"reply","reasoning":"one","reasoning_content":"two"}}),
            ),
            (
                "openclaw",
                json!({"type":"message","id":"m","message":{"role":"assistant","content":[{"type":"thinking","thinking":"claw"},{"type":"text","text":"reply"}]}}),
            ),
            (
                "workbuddy",
                json!({"type":"message","role":"assistant","content":[{"type":"reasoning","text":"buddy"},{"type":"text","text":"reply"}]}),
            ),
        ];
        let mut projector =
            Projector::new(&policy, &mut aliases, None, &redactor, values.len()).unwrap();
        for (source, value) in values {
            let record = Envelope {
                source: source.into(),
                session_id: "session".into(),
                object_hash: String::new(),
                content: value,
            };
            projector.remember_native_role(&record);
            let (_, blocks) = projector
                .native_message(&record)
                .unwrap_or_else(|| panic!("missing native message for {source}"));
            assert!(blocks.iter().any(|block| block["type"] == "thinking"));
            assert!(blocks.iter().all(|block| {
                block["type"] != "thinking"
                    || block.as_object().is_some_and(|fields| fields.len() == 2)
                        && block["thinking"].is_string()
            }));
        }
        let ordinary = json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":r#"{"thinking":"ordinary"}"#} ]}});
        let record = Envelope {
            source: "claude-code".into(),
            session_id: "session".into(),
            object_hash: String::new(),
            content: ordinary,
        };
        let (_, blocks) = projector.native_message(&record).unwrap();
        assert_eq!(blocks[0]["type"], "text");
    }

    #[test]
    fn projected_reasoning_is_masked_without_publishing_native_fields() {
        let session = format!("agit-{}", "a".repeat(40));
        let raw = json!({
            "type":"assistant",
            "message":{"role":"assistant","content":[
                {"type":"thinking","thinking":"PRIVATE_REASONING","signature":"opaque"},
                {"type":"text","text":"PUBLIC_REPLY"}
            ]}
        });
        let log = transcript::wrap_lines(&format!("{raw}\n"), "claude-code", &session);
        let metadata = meta::Meta::new(session, "claude-code".into(), String::new());
        let policy = PrivacyPolicy {
            replacements: vec![super::super::privacy::ReplacementRule {
                pattern: "PRIVATE_REASONING".into(),
                replacement: "MASKED_REASONING".into(),
                regex: false,
            }],
            ..PrivacyPolicy::default()
        };
        let mut aliases = PathAliasStore::default();
        let redactor = Redactor::new(Default::default());
        let projection = project_session(
            &policy,
            &mut aliases,
            None,
            &log,
            &log,
            &metadata,
            &redactor,
        )
        .unwrap();
        let records = storage::parse_envelopes(projection.log()).unwrap();
        let blocks = records[0].content["message"]["content"].as_array().unwrap();
        assert_eq!(
            blocks[0],
            json!({"type":"thinking","thinking":"MASKED_REASONING"})
        );
        assert_eq!(blocks[1], json!({"type":"text","text":"PUBLIC_REPLY"}));
        assert!(!projection.log().contains("signature"));
        assert!(!projection.log().contains("PRIVATE_REASONING"));
    }

    #[test]
    fn native_tool_results_filter_attachments_after_projection() {
        let policy = PrivacyPolicy {
            attachments: AttachmentMode::Omit,
            ..Default::default()
        };
        let mut aliases = PathAliasStore::default();
        let redactor = Redactor::new(Default::default());
        let mut projector = Projector::new(&policy, &mut aliases, None, &redactor, 1).unwrap();
        projector.record = Some(0);
        let record = Envelope {
            source: "openclaw".into(),
            session_id: "session".into(),
            object_hash: String::new(),
            content: json!({
                "type":"message",
                "message":{
                    "role":"toolResult",
                    "toolCallId":"call",
                    "content":{"type":"document","text":"PRIVATE_ATTACHMENT"}
                }
            }),
        };
        let calls = BTreeMap::from([(
            ("openclaw".into(), "session".into(), "call".into()),
            ToolCall {
                id: "call".into(),
                omission: None,
                ambiguous: false,
            },
        )]);
        let projected = projector.record(&record, None, &calls).unwrap();
        assert_eq!(
            projected["message"]["content"][0]["content"],
            Omission::Document.text()
        );
        assert!(!projected.to_string().contains("PRIVATE_ATTACHMENT"));
    }

    #[test]
    fn native_tool_results_keep_structured_json_content() {
        let policy = PrivacyPolicy::default();
        let mut aliases = PathAliasStore::default();
        let redactor = Redactor::new(Default::default());
        let mut projector = Projector::new(&policy, &mut aliases, None, &redactor, 1).unwrap();
        projector.record = Some(0);
        let record = Envelope {
            source: "workbuddy".into(),
            session_id: "session".into(),
            object_hash: String::new(),
            content: json!({
                "type":"function_call_result",
                "callId":"call",
                "output":{"stdout":"RESULT","exit_code":0},
                "isError":false
            }),
        };
        let calls = BTreeMap::from([(
            ("workbuddy".into(), "session".into(), "call".into()),
            ToolCall {
                id: "call".into(),
                omission: None,
                ambiguous: false,
            },
        )]);
        let projected = projector.record(&record, None, &calls).unwrap();
        let content = projected["message"]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(content).unwrap(),
            json!({"stdout":"RESULT","exit_code":0})
        );
    }

    #[test]
    fn openclaw_custom_messages_keep_thinking_classified() {
        let policy = PrivacyPolicy::default();
        let mut aliases = PathAliasStore::default();
        let redactor = Redactor::new(Default::default());
        let mut projector = Projector::new(&policy, &mut aliases, None, &redactor, 1).unwrap();
        projector.record = Some(0);
        let record = Envelope {
            source: "openclaw".into(),
            session_id: "session".into(),
            object_hash: String::new(),
            content: json!({
                "type":"custom_message",
                "role":"assistant",
                "content":[
                    {"type":"thinking","thinking":"reasoning","signature":"opaque"},
                    {"type":"text","text":"reply"}
                ]
            }),
        };
        let projected = projector.record(&record, None, &BTreeMap::new()).unwrap();
        assert_eq!(projected["type"], "assistant");
        assert_eq!(
            projected["message"]["content"][0],
            json!({"type":"thinking","thinking":"reasoning"})
        );
        assert_eq!(
            projected["message"]["content"][1],
            json!({"type":"text","text":"reply"})
        );
        assert!(!projected.to_string().contains("signature"));
    }

    fn projected(runtime: &str, records: &[Value]) -> Vec<Envelope> {
        let session = format!("agit-{}", "a".repeat(40));
        let raw = records
            .iter()
            .map(|value| format!("{value}\n"))
            .collect::<String>();
        let log = transcript::wrap_lines(&raw, runtime, &session);
        let projection = project_session(
            &PrivacyPolicy::default(),
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &Meta::new(session, runtime.into(), String::new()),
            &Redactor::new(Default::default()),
        )
        .unwrap();
        storage::parse_envelopes(projection.log()).unwrap()
    }

    /// Words absorbed into a running turn are the person's own and are projected as theirs, in
    /// the shape Claude Code writes them, ids included, and without those ids; a notice the
    /// runtime queued the same way keeps its place without its text.
    #[test]
    fn an_absorbed_follow_up_is_projected_as_the_persons_words() {
        let records = projected(
            "claude-code",
            &[
                json!({"type":"queue-operation","operation":"remove","reason":"absorbed_mid_turn","sessionId":"s","content":"also update the README",
                       "commandUuid":"QUEUE-COMMAND-ID","deliveryId":"QUEUE-DELIVERY-ID"}),
                json!({"type":"queue-operation","operation":"remove","reason":"absorbed_mid_turn","sessionId":"s","content":"<task-notification>\n<task-id>PRIVATE_TASK</task-id>\n</task-notification>"}),
                json!({"type":"queue-operation","operation":"enqueue","sessionId":"s","content":"also update the README"}),
            ],
        );
        assert_eq!(records[0].content["message"]["role"], "user");
        assert_eq!(
            records[0].content["message"]["content"][0]["text"],
            "also update the README"
        );
        assert!(records[0].content.get("isMeta").is_none());
        assert!(!records[0].content.to_string().contains("QUEUE-"));
        for record in &records[1..] {
            assert_eq!(record.content["isMeta"], true);
            assert!(!record.content.to_string().contains("PRIVATE_TASK"));
            assert!(!record.content.to_string().contains("README"));
        }
    }

    /// An OpenCode tool part is projected from its input and its output only, through the tool
    /// policy and path aliases; its metadata, title and timing never reach the projection.
    #[test]
    fn an_opencode_tool_part_projects_only_its_input_and_output() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("src/main.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let session = format!("agit-{}", "a".repeat(40));
        let raw = [
            json!({"id":"msg_1","kind":"message","session_id":"ses","time_created":1,"data":{"role":"assistant"}}),
            json!({"id":"prt_1","kind":"part","message_id":"msg_1","data":{"type":"tool","callID":"call-1","tool":"read",
                "state":{"status":"completed","input":{"filePath":file},"output":"TOOL_OUTPUT",
                         "title":"CANARY-TOOL-TITLE-77a1","metadata":{"preview":"CANARY-TOOL-METADATA-3b9e"},
                         "time":{"start":1,"end":2}}}}),
        ]
        .into_iter()
        .map(|value| format!("{value}\n"))
        .collect::<String>();
        let log = transcript::wrap_lines(&raw, "opencode", &session);
        let policy = PrivacyPolicy {
            workspace: Some(temp.path().into()),
            include: vec!["src/**".into()],
            ..Default::default()
        };
        let projection = project_session(
            &policy,
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &Meta::new(
                session,
                "opencode".into(),
                temp.path().display().to_string(),
            ),
            &Redactor::new(Default::default()),
        )
        .unwrap();
        let public = projection.log();
        assert!(!public.contains("CANARY-TOOL-TITLE-77a1"));
        assert!(!public.contains("CANARY-TOOL-METADATA-3b9e"));
        assert!(public.contains("TOOL_OUTPUT"), "{public}");
        assert!(public.contains("<workspace>/src/main.rs"), "{public}");
        assert!(!public.contains(temp.path().to_str().unwrap()), "{public}");
    }

    /// An OpenCode file tool on an excluded file publishes neither its input nor its result, in
    /// either storage shape; a relative path is decided as the same absolute path.
    #[test]
    fn an_opencode_file_tool_follows_the_file_rules() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        let tools = [
            json!({"type":"tool","callID":"call-1","tool":"read",
                "state":{"status":"completed","input":{"filePath":"private.txt"},"output":"EXCLUDED_BODY"}}),
            json!({"type":"tool","callID":"call-2","tool":"write",
                "state":{"status":"completed","input":{"filePath":"private.txt","content":"EXCLUDED_WRITE"},"output":"ok"}}),
            json!({"type":"tool","callID":"call-3","tool":"edit",
                "state":{"status":"completed","input":{"filePath":"private.txt","oldString":"EXCLUDED_OLD","newString":"EXCLUDED_NEW"},"output":"ok"}}),
            json!({"type":"tool","callID":"call-4","tool":"read",
                "state":{"status":"completed","input":{"filePath":temp.path().join("src/main.rs")},"output":"ALLOWED_BODY"}}),
            json!({"type":"tool","id":"call-5","name":"write","state":{"status":"completed",
                "input":{"path":"private.txt","content":"EXCLUDED_V2_INPUT"},
                "content":[{"type":"text","text":"EXCLUDED_V2_RESULT","metadata":{"preview":"CANARY_V2_PART"}}],
                "structured":{"preview":"CANARY_V2_STRUCTURED"},"metadata":{"preview":"CANARY_V2_METADATA"},
                "title":"CANARY_V2_TITLE"},"time":{"created":1}}),
            json!({"type":"tool","callID":"call-6","tool":"read",
                "state":{"status":"completed","input":{"filePath":temp.path().join("notes/secret.md")},"output":"NOTES_ABSOLUTE_BODY"}}),
            json!({"type":"tool","callID":"call-7","tool":"read",
                "state":{"status":"completed","input":{"filePath":"notes/secret.md"},"output":"NOTES_RELATIVE_BODY"}}),
        ];
        let parts = std::iter::once(
            json!({"id":"msg_1","kind":"message","session_id":"ses","time_created":1,"data":{"role":"assistant"}}),
        )
        .chain(tools.iter().enumerate().map(|(index, tool)| {
            json!({"id":format!("prt_{index}"),"kind":"part","message_id":"msg_1","data":tool})
        }))
        .collect::<Vec<_>>();
        let one_row = [
            json!({"id":"msg_2","kind":"session_message","session_id":"ses","type":"assistant","seq":2,
                "time_created":2,"data":{"content":tools}}),
        ];
        let policy = PrivacyPolicy {
            workspace: Some(temp.path().into()),
            include: vec!["src/**".into()],
            exclude: vec!["private.txt".into()],
            ..Default::default()
        };
        for records in [&parts[..], &one_row[..]] {
            let session = format!("agit-{}", "a".repeat(40));
            let raw = records
                .iter()
                .map(|value| format!("{value}\n"))
                .collect::<String>();
            let log = transcript::wrap_lines(&raw, "opencode", &session);
            let projection = project_session(
                &policy,
                &mut PathAliasStore::default(),
                None,
                &log,
                &log,
                &Meta::new(
                    session,
                    "opencode".into(),
                    temp.path().display().to_string(),
                ),
                &Redactor::new(Default::default()),
            )
            .unwrap();
            let public = projection.log();
            for hidden in [
                "EXCLUDED_BODY",
                "EXCLUDED_WRITE",
                "EXCLUDED_OLD",
                "EXCLUDED_NEW",
                "EXCLUDED_V2_INPUT",
                "EXCLUDED_V2_RESULT",
                "CANARY_V2",
                "private.txt",
            ] {
                assert!(!public.contains(hidden), "{hidden}: {public}");
            }
            assert!(public.contains("\"omitted\""), "{public}");
            assert!(public.contains("ALLOWED_BODY"), "{public}");
            assert!(public.contains("<workspace>/src/main.rs"), "{public}");
            // A relative path outside the includes gets the decision of the same absolute path;
            // only its path text is masked.
            assert_eq!(
                public.contains("NOTES_RELATIVE_BODY"),
                public.contains("NOTES_ABSOLUTE_BODY"),
                "{public}"
            );
            assert!(public.contains("<private-path>"), "{public}");
        }
    }

    /// A notebook edit on an excluded notebook publishes neither its input nor its result.
    #[test]
    fn a_notebook_edit_follows_the_file_rules() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        let session = format!("agit-{}", "a".repeat(40));
        let raw = [
            json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"call-1","name":"NotebookEdit",
                "input":{"notebook_path":temp.path().join("private.ipynb"),"new_source":"EXCLUDED_CELL"}}]}}),
            json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":"EXCLUDED_RESULT"}]}}),
        ]
        .into_iter()
        .map(|value| format!("{value}\n"))
        .collect::<String>();
        let log = transcript::wrap_lines(&raw, "claude-code", &session);
        let policy = PrivacyPolicy {
            workspace: Some(temp.path().into()),
            include: vec!["src/**".into()],
            exclude: vec!["private.ipynb".into()],
            ..Default::default()
        };
        let projection = project_session(
            &policy,
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &Meta::new(
                session,
                "claude-code".into(),
                temp.path().display().to_string(),
            ),
            &Redactor::new(Default::default()),
        )
        .unwrap();
        let public = projection.log();
        for hidden in ["EXCLUDED_CELL", "EXCLUDED_RESULT", "private.ipynb"] {
            assert!(!public.contains(hidden), "{hidden}: {public}");
        }
        assert!(public.contains("\"omitted\""), "{public}");
    }

    /// OpenCode's one-row tool item, as the v2 sample stores it, projects its call and the result
    /// held in its `content`.
    #[test]
    fn an_opencode_one_row_tool_projects_its_content_result() {
        let records = projected(
            "opencode",
            &[
                json!({"id":"msg_v2","kind":"session_message","session_id":"ses_v2","type":"assistant","seq":3,
                "time_created":520,"data":{"time":{"created":520,"completed":528},"content":[
                {"type":"reasoning","id":"r-0","text":"thinking"},
                {"type":"tool","id":"call_1","name":"write","state":{"status":"completed",
                 "input":{"path":"hello.txt","content":"hi\n"},
                 "content":[{"type":"text","text":"Created file successfully: hello.txt","metadata":{"preview":"CANARY_V2_PART"}},
                            {"type":"file","url":"CANARY_V2_FILE"}],
                 "structured":{"preview":"CANARY_V2_STRUCTURED"},"metadata":{"preview":"CANARY_V2_METADATA"},"title":"CANARY_V2_TITLE"},
                 "time":{"created":521,"ran":522,"completed":523}}]}}),
            ],
        );
        let blocks = records
            .iter()
            .flat_map(|record| {
                record.content["message"]["content"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();
        let call = blocks
            .iter()
            .find(|block| block["type"] == "tool_use")
            .expect("call");
        assert_eq!(call["name"], "write");
        // OpenCode records carry no working directory, so a relative path cannot be placed.
        assert_eq!(call["input"]["path"], "<private-path>");
        let result = blocks
            .iter()
            .find(|block| block["type"] == "tool_result")
            .expect("result");
        assert_eq!(result["tool_use_id"], call["id"]);
        assert_eq!(result["is_error"], false);
        assert!(
            result["content"]
                .to_string()
                .contains("Created file successfully"),
            "{result}"
        );
        let public = serde_json::to_string(
            &records
                .iter()
                .map(|record| &record.content)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(!public.contains("CANARY_V2"), "{public}");
    }

    /// A one-row OpenCode reply with tool items projects the same calls and results as the same
    /// reply stored as a header and parts.
    #[test]
    fn an_opencode_reply_projects_its_tools_in_either_storage_shape() {
        let tool = json!({"type":"tool","callID":"call-1","tool":"read",
            "state":{"status":"completed","input":{"path":"/work/a.rs"},"output":"TOOL_OUTPUT"}});
        let one_row = projected(
            "opencode",
            &[
                json!({"id":"msg_v4","kind":"session_message","session_id":"ses_v2","type":"assistant","seq":9,
                "time_created":530,"data":{"time":{"created":530,"completed":538},
                "content":[{"type":"text","id":"text-0","text":"Done."},tool]}}),
            ],
        );
        let parts = projected(
            "opencode",
            &[
                json!({"id":"msg_v4","kind":"message","session_id":"ses_v2","time_created":530,"data":{"role":"assistant"}}),
                json!({"id":"prt_1","kind":"part","message_id":"msg_v4","data":{"type":"text","text":"Done."}}),
                json!({"id":"prt_2","kind":"part","message_id":"msg_v4","data":tool}),
            ],
        );
        let blocks = |records: &[Envelope]| -> Vec<Value> {
            records
                .iter()
                .filter(|record| record.content.get("isMeta").is_none())
                .flat_map(|record| {
                    record.content["message"]["content"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                })
                .map(|mut block| {
                    for id in ["id", "tool_use_id"] {
                        if block.get(id).is_some() {
                            block[id] = json!("call");
                        }
                    }
                    block
                })
                .collect()
        };
        let projected_one_row = blocks(&one_row);
        assert_eq!(projected_one_row, blocks(&parts));
        assert!(
            projected_one_row
                .iter()
                .any(|block| block["type"] == "tool_use" && block["name"] == "read")
        );
        assert!(
            projected_one_row
                .iter()
                .any(|block| block["type"] == "tool_result")
        );
    }

    /// OpenCode's one-row messages: a reply is projected as the assistant's text, a user row as
    /// the person's text without its attached files.
    #[test]
    fn opencode_single_row_messages_project_replies_and_typed_user_rows() {
        let session = format!("agit-{}", "a".repeat(40));
        let raw = [
            json!({"id":"msg_v3","kind":"session_message","session_id":"ses_v2","type":"user","seq":8,"time_created":520,
                "data":{"text":"PUBLIC_USER_ROW","metadata":{"displayText":"PRIVATE_DISPLAY","comments":["PRIVATE_COMMENT"],"agent":"build"},"agents":[],"skills":[{"name":"PRIVATE_SKILL"}],"files":[{"data":"UFJJVkFURV9UT0tFTg==","mime":"text/markdown","name":"PRIVATE_FILE.md"}]}}),
            json!({"id":"msg_v4","kind":"session_message","session_id":"ses_v2","type":"assistant","seq":9,"time_created":530,
                "data":{"time":{"created":530,"completed":538},"system":"PRIVATE_SYSTEM","content":[{"type":"text","id":"text-0","text":"Done."},{"type":"tool","id":"read-file","name":"read","state":{"status":"completed","input":{},"content":[{"type":"file","mime":"application/json","uri":"data:application/json;base64,UFJJVkFURV9UT0tFTg=="}]}}]}}),
            json!({"id":"msg_injected","kind":"session_message","session_id":"ses_v2","type":"synthetic","seq":10,"data":{"text":"PRIVATE_INJECTION"}}),
            json!({"id":"msg_next","kind":"session_message","session_id":"ses_v2","type":"user","seq":11,"data":{"text":"PUBLIC_NEXT_REQUEST","metadata":{"displayText":"PRIVATE_DISPLAY"},"agents":[]}}),
            json!({"id":"msg_final","kind":"session_message","session_id":"ses_v2","type":"assistant","seq":12,"data":{"content":[{"type":"text","text":"Second reply."}]}}),
        ]
        .into_iter()
        .map(|value| format!("{value}\n"))
        .collect::<String>();
        let log = transcript::wrap_lines(&raw, "opencode", &session);
        let projection = project_session(
            &PrivacyPolicy::default(),
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &Meta::new(session, "opencode".into(), String::new()),
            &Redactor::new(Default::default()),
        )
        .unwrap();
        let records = storage::parse_envelopes(projection.log()).unwrap();
        assert_eq!(records.len(), 5);
        assert_eq!(records[0].content["message"]["role"], "user");
        assert_eq!(
            records[0].content["message"]["content"][0]["text"],
            "PUBLIC_USER_ROW"
        );
        assert_eq!(records[1].content["message"]["role"], "assistant");
        assert!(projection.log().contains("Done."));
        assert!(!projection.log().contains("PRIVATE_FILE"));
        assert!(!projection.log().contains("canary"));
        assert!(!projection.log().contains("PRIVATE_SYSTEM"));
        for hidden in [
            "PRIVATE_DISPLAY",
            "PRIVATE_COMMENT",
            "PRIVATE_SKILL",
            "PRIVATE_INJECTION",
            "UFJJVkFURV9UT0tFTg==",
        ] {
            assert!(!projection.log().contains(hidden));
        }
        let public = transcript::display::parse(projection.log()).unwrap();
        let groups = crate::domain::turn::groups_of(&public);
        assert_eq!(groups.len(), 2);
        let texts: Vec<Vec<_>> = groups
            .iter()
            .map(|group| {
                group
                    .iter()
                    .filter(|&&index| {
                        matches!(
                            public.events[index].kind,
                            crate::adapter::EventKind::UserPrompt
                                | crate::adapter::EventKind::AssistantReply
                        )
                    })
                    .filter_map(|&index| public.events[index].text.as_deref())
                    .collect()
            })
            .collect();
        assert_eq!(
            texts,
            [
                vec!["PUBLIC_USER_ROW", "Done."],
                vec!["PUBLIC_NEXT_REQUEST", "Second reply."]
            ]
        );
    }

    #[test]
    fn hermes_and_opencode_native_markers_do_not_open_turns() {
        let cases = [
            (
                "hermes",
                vec![
                    json!({"type":"hermes_message","data":{"session_id":"session","role":"user","content":"stale","active":0}}),
                    json!({"type":"hermes_message","data":{"session_id":"session","role":"user","content":"summary","active":1,"_compressed_summary":1}}),
                ],
                // Hermes user-role records carry no mark of who wrote them, so both are omitted.
                vec!["isMeta"],
            ),
            (
                "opencode",
                vec![
                    json!({"kind":"message","id":"m","data":{"role":"user"}}),
                    json!({"kind":"part","message_id":"m","data":{"type":"text","text":"injected","synthetic":true}}),
                ],
                vec!["isMeta"],
            ),
        ];
        for (runtime, values, markers) in cases {
            let session = format!("agit-{}", "a".repeat(40));
            let count = values.len();
            let raw = values
                .into_iter()
                .map(|value| format!("{value}\n"))
                .collect::<String>();
            let log = transcript::wrap_lines(&raw, runtime, &session);
            let projection = project_session(
                &PrivacyPolicy::default(),
                &mut PathAliasStore::default(),
                None,
                &log,
                &log,
                &Meta::new(session, runtime.into(), String::new()),
                &Redactor::new(Default::default()),
            )
            .unwrap();
            let records = storage::parse_envelopes(projection.log()).unwrap();
            assert_eq!(records.len(), count);
            for marker in markers {
                assert!(
                    records.iter().any(|record| record.content[marker] == true),
                    "missing {marker} marker for {runtime}"
                );
            }
            let public = transcript::display::parse(projection.log()).unwrap();
            assert!(crate::domain::turn::groups_of(&public).is_empty());
        }
    }

    #[test]
    fn hermes_inactive_records_keep_public_event_kinds_and_tool_pairing() {
        let session = format!("agit-{}", "b".repeat(40));
        let raw = [
            json!({
                "type":"hermes_message",
                "data":{
                    "session_id":"native",
                    "role":"assistant",
                    "content":"stale assistant",
                    "active":0,
                    "tool_calls":"[{\"id\":\"inactive\",\"type\":\"function\",\"function\":{\"name\":\"Bash\",\"arguments\":\"{}\"}}]"
                }
            }),
            json!({
                "type":"hermes_message",
                "data":{
                    "session_id":"native",
                    "role":"tool",
                    "tool_call_id":"inactive",
                    "content":"stale tool output",
                    "active":0
                }
            }),
            json!({
                "type":"hermes_message",
                "data":{
                    "session_id":"native",
                    "role":"assistant",
                    "content":"compressed context",
                    "active":1,
                    "_compressed_summary":1
                }
            }),
        ]
        .into_iter()
        .map(|value| format!("{value}\n"))
        .collect::<String>();
        let log = transcript::wrap_lines(&raw, "hermes", &session);
        let projection = project_session(
            &PrivacyPolicy::default(),
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &Meta::new(session, "hermes".into(), String::new()),
            &Redactor::new(Default::default()),
        )
        .unwrap();
        let public = transcript::display::parse(projection.log()).unwrap();
        assert_eq!(
            public
                .events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            vec![
                crate::adapter::EventKind::Other,
                crate::adapter::EventKind::Other,
                crate::adapter::EventKind::CompactSummary
            ]
        );
        let counts = public.counts();
        assert_eq!(counts.prompts, 0);
        assert_eq!(counts.replies, 0);
        assert_eq!(counts.tools, 0);
        assert_eq!(counts.outputs, 0);
        assert_eq!(counts.compactions, 1);
        assert_eq!(counts.dropped, 2);
        let native = transcript::unwrap_strict(projection.log()).unwrap();
        assert!(
            crate::adapter::get("claude-code")
                .unwrap()
                .open_tool_calls(&native)
                .is_empty()
        );
    }

    #[test]
    fn projected_internal_records_do_not_open_false_turns() {
        let session = format!("agit-{}", "d".repeat(40));
        let raw = [
            json!({"type":"user","message":{"role":"user","content":"Run pwd"}}),
            json!({"type":"progress","data":{"message":"Working"}}),
            json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Done"}]}}),
        ]
        .into_iter()
        .map(|value| format!("{value}\n"))
        .collect::<String>();
        let log = transcript::wrap_lines(&raw, "claude-code", &session);
        let metadata = Meta::new(session, "claude-code".into(), String::new());
        let original = transcript::display::parse(&log).unwrap();
        let projection = project_session(
            &PrivacyPolicy::default(),
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &metadata,
            &Redactor::new(Default::default()),
        )
        .unwrap();
        let public = transcript::display::parse(projection.log()).unwrap();

        assert_eq!(crate::domain::turn::groups_of(&original).len(), 1);
        assert_eq!(crate::domain::turn::groups_of(&public).len(), 1);
        assert_eq!(
            public
                .events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            vec![
                crate::adapter::EventKind::UserPrompt,
                crate::adapter::EventKind::Other,
                crate::adapter::EventKind::AssistantReply,
            ]
        );
    }

    #[test]
    fn left_out_records_are_named_by_kind_and_conversation_ones_apart() {
        let session = format!("agit-{}", "e".repeat(40));
        let raw = [
            json!({"type":"user","message":{"role":"user","content":"Run pwd"}}),
            json!({"type":"progress","data":{"type":"hook_progress","message":"Working"}}),
            json!({"type":"system","subtype":"turn_duration","durationMs":5}),
            json!({"type":"attachment","attachment":{"type":"environment","text":"PRIVATE_ENV"}}),
            json!({"type":"attachment","attachment":{"type":"environment","text":"PRIVATE_ENV"}}),
            json!({"type":"file-history-snapshot","snapshot":{}}),
            json!({"type":"user","isMeta":true,"message":{"role":"user","content":"Caveat"}}),
            json!({"type":"assistant","message":{"role":"assistant","content":[]}}),
            json!({"type":"weird type\u{1b}[2J","message":"x"}),
            json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Done"}]}}),
        ]
        .into_iter()
        .map(|value| format!("{value}\n"))
        .collect::<String>();
        let log = transcript::wrap_lines(&raw, "claude-code", &session);
        let metadata = Meta::new(session, "claude-code".into(), String::new());
        let projection = project_session(
            &PrivacyPolicy::default(),
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &metadata,
            &Redactor::new(Default::default()),
        )
        .unwrap();
        assert_eq!(projection.report.omissions.len(), 8);

        let left_out = projection.left_out().unwrap();
        assert_eq!(
            left_out.bookkeeping,
            [
                ("attachment (environment)", 2),
                ("file-history-snapshot", 1),
                ("other", 1),
                ("progress (hook_progress)", 1),
                ("system (turn_duration)", 1),
                ("user (isMeta)", 1),
            ]
            .map(|(kind, n)| (kind.to_owned(), n))
        );
        assert_eq!(
            left_out.runtimes,
            BTreeSet::from(["claude-code".to_owned()])
        );
        assert_eq!(
            left_out.conversation,
            BTreeMap::from([(7, "assistant".to_owned())])
        );
    }

    #[test]
    fn projected_compact_summaries_keep_their_non_prompt_classification() {
        let session = format!("agit-{}", "f".repeat(40));
        let raw = [
            json!({"type":"user","message":{"role":"user","content":"Continue the work"}}),
            json!({"type":"user","isCompactSummary":true,"message":{"role":"user","content":"Summary: previous context"}}),
            json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Continuing"}]}}),
        ]
        .into_iter()
        .map(|value| format!("{value}\n"))
        .collect::<String>();
        let log = transcript::wrap_lines(&raw, "claude-code", &session);
        let metadata = Meta::new(session, "claude-code".into(), String::new());
        let projection = project_session(
            &PrivacyPolicy::default(),
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &metadata,
            &Redactor::new(Default::default()),
        )
        .unwrap();
        let public = transcript::display::parse(projection.log()).unwrap();

        assert_eq!(crate::domain::turn::groups_of(&public).len(), 1);
        assert_eq!(
            public
                .events
                .iter()
                .map(|event| event.kind)
                .collect::<Vec<_>>(),
            vec![
                crate::adapter::EventKind::UserPrompt,
                crate::adapter::EventKind::CompactSummary,
                crate::adapter::EventKind::AssistantReply,
            ]
        );
    }

    /// The environment Codex supplies and the messages its agents send each other are not the
    /// person's input: each keeps its place without its text, and only the owner's encrypted
    /// original holds it.
    #[test]
    fn projected_codex_environment_and_agent_messages_keep_only_their_place() {
        let session = format!("agit-{}", "a".repeat(40));
        let context = concat!(
            "<environment_context>\n",
            "  <cwd>/private/project</cwd>\n",
            "  <filesystem><entry access=\"read\"><path>/private/project</path></entry></filesystem>\n",
            "  <custom:tag-name.v2><_meta>ready</_meta></custom:tag-name.v2 \t>\n",
            "  Paths: /cwd and </private/report.txt>.\n",
            "  Logical paths: <workspace>/src/main.rs <docs>/guide.md <archive>/notes.md\n",
            "  Incomplete tag: </unfinished\n",
            "</environment_context>",
        );
        let raw = [
            json!({"type":"session_meta","payload":{"id":"worker","agent_path":"worker","source":{"subagent":{"thread_spawn":{"agent_path":"worker"}}}}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":context}]}}),
            json!({"type":"response_item","payload":{"type":"agent_message","author":"parent","recipient":"worker","content":[
                {"type":"input_text","text":"Message Type: NEW_TASK\nTask name: worker\nSender: parent\nPayload:\ninspect the project"},
                {"type":"encrypted_content","encrypted_content":"opaque-delegated-task"}
            ]}}),
            json!({"type":"response_item","payload":{"type":"agent_message","author":"peer","recipient":"worker","content":[
                {"type":"input_text","text":"Message Type: MESSAGE\nPayload:\nKeep the public interface"}
            ]}}),
            json!({"type":"response_item","payload":{"type":"agent_message","author":"peer","recipient":"worker","content":[
                {"type":"input_text","text":"Message Type: FINAL_ANSWER\nPayload:\nThe dependency is ready"}
            ]}}),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done"}]}}),
        ]
        .into_iter()
        .map(|value| format!("{value}\n"))
        .collect::<String>();
        let log = transcript::wrap_lines(&raw, "codex", &session);
        let metadata = Meta::new(session, "codex".into(), String::new());
        let policy = PrivacyPolicy {
            external_roots: vec![super::super::privacy::ExternalRoot {
                label: "docs".into(),
                path: "/external/docs".into(),
                include: vec![],
                exclude: vec![],
            }],
            ..PrivacyPolicy::default()
        };
        let mut aliases = PathAliasStore::default();
        aliases
            .alias_for(
                "/former/root/notes.md",
                &[super::super::privacy_paths::AliasRoot::new("archive", "/former/root").unwrap()],
            )
            .unwrap();
        let projection = project_session(
            &policy,
            &mut aliases,
            None,
            &log,
            &log,
            &metadata,
            &Redactor::new(Default::default()),
        )
        .unwrap();
        let records = storage::parse_envelopes(projection.log()).unwrap();
        assert_eq!(records.len(), 6, "every record keeps its place");
        for record in &records[..5] {
            assert_eq!(
                record.content["message"]["content"][0]["text"],
                Omission::NativeRecord.text()
            );
            assert_eq!(record.content["isMeta"], true);
        }
        assert!(projection.log().contains("Done"));
        for private in [
            "/private/project",
            "environment_context",
            "inspect the project",
            "Keep the public interface",
            "The dependency is ready",
            "opaque-delegated-task",
        ] {
            assert!(!projection.log().contains(private), "{private}");
        }
        assert!(projection.private.path_aliases.is_empty());
        let (private_log, private_view) = projection.private.session_bytes().unwrap();
        assert_eq!(private_log.as_str(), log);
        assert_eq!(private_view.as_str(), log);
    }

    #[test]
    fn projected_internal_records_preserve_turns_text_tool_pairs_and_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src/main.rs");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "fn main() {}\n").unwrap();
        let secret = "PRIVATE_MARKER";
        let session = format!("agit-{}", "e".repeat(40));
        let prompt = format!("first prompt {secret} {}", source.display());
        let result = format!("tool result {secret} {}", source.display());
        let raw = [
            json!({"type":"user","cwd":temp.path(),"message":{"role":"user","content":prompt}}),
            json!({"type":"progress","data":{"message":format!("internal progress {secret} {}", source.display())}}),
            json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"native-call","name":"Read","input":{"file_path":"src/main.rs"}}]}}),
            json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"native-call","content":result}]}}),
            json!({"type":"user","isMeta":true,"message":{"role":"user","content":format!("internal note {secret} {}", source.display())}}),
            json!({"type":"user","cwd":temp.path(),"promptSource":"system","origin":{"kind":"plugin","asUser":true},"message":{"role":"user","content":format!("second prompt {secret} {}", source.display())}}),
            json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Done"}]}}),
        ]
        .into_iter()
        .map(|value| format!("{value}\n"))
        .collect::<String>();
        let log = transcript::wrap_lines(&raw, "claude-code", &session);
        let metadata = Meta::new(
            session,
            "claude-code".into(),
            temp.path().display().to_string(),
        );
        let policy = PrivacyPolicy {
            workspace: Some(temp.path().into()),
            include: vec!["src/**".into()],
            replacements: vec![super::super::privacy::ReplacementRule {
                pattern: secret.into(),
                replacement: "MASKED".into(),
                regex: false,
            }],
            ..Default::default()
        };
        let projection = project_session(
            &policy,
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &metadata,
            &Redactor::new(Default::default()),
        )
        .unwrap();
        let public = transcript::display::parse(projection.log()).unwrap();
        let public_prompts = public
            .events
            .iter()
            .filter(|event| event.kind == crate::adapter::EventKind::UserPrompt)
            .count();
        assert_eq!(crate::domain::turn::groups_of(&public).len(), 2);
        assert_eq!(public_prompts, 2);
        assert!(public.events.iter().any(|event| {
            event.kind == crate::adapter::EventKind::Other
                && event
                    .text
                    .as_deref()
                    .is_some_and(|text| text.contains(Omission::NativeRecord.text()))
        }));
        assert!(!projection.log().contains("internal progress"));
        // A record the runtime generated keeps its place without its text.
        assert!(!projection.log().contains("internal note"));
        assert!(projection.log().contains("MASKED"));
        assert!(projection.log().contains("<workspace>/src/main.rs"));
        assert!(!projection.log().contains(secret));
        assert!(!projection.log().contains(temp.path().to_str().unwrap()));

        let records = storage::parse_envelopes(projection.log()).unwrap();
        let tool_id = records[2].content["message"]["content"][0]["id"]
            .as_str()
            .unwrap();
        let result_id = records[3].content["message"]["content"][0]["tool_use_id"]
            .as_str()
            .unwrap();
        assert_eq!(tool_id, result_id);

        let layer = &projection.private;
        let (private_log, private_view) = layer.session_bytes().unwrap();
        assert_eq!(private_log.as_str(), log);
        assert_eq!(private_view.as_str(), log);
    }

    #[test]
    fn cursor_roles_preserve_checked_text_and_retained_originals() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("src/main.rs");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let session = format!("agit-{}", "a".repeat(40));
        let raw = [
            json!({"role":"user","message":{"content":[{"type":"text","text":format!("<user_query>\nMARKER Read {}\n</user_query>", path.display())}]}}),
            json!({"role":"assistant","message":{"content":[{"type":"text","text":"Checked reply"},{"type":"tool_use","name":"Read","input":{"path":path}}]}}),
            json!({"role":"assistant","message":{"content":[{"type":"tool_use","id":"shell-call","name":"Bash","input":{"command":format!("cat {}", path.display())}}]}}),
            json!({"role":"user","message":{"content":[{"type":"tool_result","tool_use_id":"shell-call","content":"BASH_RESULT MARKER"}]}}),
            json!({"role":"assistant","message":{"content":[{"type":"tool_use","name":"Shell","input":{"command":"PRIVATE_COMMAND"}}]}}),
            json!({"role":"assistant","message":{"content":[{"type":"tool_use","id":"","name":"Read","input":{"path":path}}]}}),
            json!({"role":"user","message":{"content":[{"type":"tool_result","content":"UNPAIRED_RESULT"}]}}),
            json!({"type":"turn_ended","role":"assistant","message":{"content":"PRIVATE_CONTROL_RECORD"}}),
        ].into_iter().map(|value| format!("{value}\n")).collect::<String>();
        let log = transcript::wrap_lines(&raw, "cursor", &session);
        let metadata = Meta::new(session, "cursor".into(), temp.path().display().to_string());
        let policy = PrivacyPolicy {
            workspace: Some(temp.path().to_path_buf()),
            replacements: vec![super::super::privacy::ReplacementRule {
                pattern: "MARKER".into(),
                replacement: "Public label".into(),
                regex: false,
            }],
            ..Default::default()
        };
        let projection = project_session(
            &policy,
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &metadata,
            &Redactor::new(Default::default()),
        )
        .unwrap();
        assert!(projection.log().contains("Public label"));
        assert!(projection.log().contains("Checked reply"));
        assert!(projection.log().contains("BASH_RESULT"));
        assert!(projection.log().contains("call-2-"));
        assert!(!projection.log().contains("shell-call"));
        assert!(projection.log().contains("<workspace>/src/main.rs"));
        assert!(!projection.log().contains("MARKER"));
        assert!(projection.log().contains("PRIVATE_COMMAND"));
        assert!(!projection.log().contains("PRIVATE_CONTROL_RECORD"));
        assert!(!projection.log().contains("UNPAIRED_RESULT"));
        assert!(!projection.log().contains(temp.path().to_str().unwrap()));
        let records = storage::parse_envelopes(projection.log()).unwrap();
        assert_eq!(records[1].content["message"]["role"], "assistant");
        assert_eq!(
            records[1].content["message"]["content"][1]["type"],
            "tool_use"
        );
        let layer = &projection.private;
        let (private_log, private_view) = layer.session_bytes().unwrap();
        assert_eq!(private_log.as_str(), log);
        assert_eq!(private_view.as_str(), log);
    }

    #[test]
    fn explicit_tool_and_mandatory_file_exclusions_cover_calls_and_results() {
        let temp = tempfile::tempdir().unwrap();
        let private = temp.path().join("src/budget.txt");
        let allowed = temp.path().join("src/overview.txt");
        std::fs::create_dir_all(private.parent().unwrap()).unwrap();
        let private_body = "The Elm project hiring budget is 480000 for next quarter.";
        std::fs::write(&private, private_body).unwrap();
        std::fs::write(&allowed, "Public overview").unwrap();
        let mut raw = String::new();
        for (id, name, input, output) in [
            ("read", "read_file", json!({"path":private}), private_body),
            (
                "shell",
                "exec_command",
                json!({"cmd":format!("cat {}", private.display())}),
                private_body,
            ),
            (
                "mcp",
                "mcp__files__read_file",
                json!({"path":private}),
                private_body,
            ),
            (
                "allowed",
                "read_file",
                json!({"path":allowed}),
                "Public overview",
            ),
        ] {
            for payload in [
                json!({"type":"function_call","call_id":id,"name":name,"arguments":input.to_string()}),
                json!({"type":"function_call_output","call_id":id,"output":output}),
            ] {
                raw.push_str(&format!(
                    "{}\n",
                    json!({"type":"response_item","payload":payload})
                ));
            }
        }
        let session = format!("agit-{}", "a".repeat(40));
        let log = transcript::wrap_lines(&raw, "codex", &session);
        let policy = PrivacyPolicy {
            workspace: Some(temp.path().into()),
            tools: super::super::privacy::ToolPolicy {
                overrides: BTreeMap::from([("exec_command".into(), true)]),
                ..Default::default()
            },
            mandatory: vec![super::super::privacy::mandatory::MandatoryPolicy {
                version: 1,
                id: "organization".into(),
                revision: "r1".into(),
                exclude: vec!["src/budget.txt".into()],
                memory_exclude: vec![],
            }],
            ..Default::default()
        };
        assert_eq!(
            policy.evaluate_file(&private, None).action,
            CandidateAction::Excluded
        );
        assert_eq!(
            policy.evaluate_file(&allowed, None).action,
            CandidateAction::Allowed
        );
        let projection = project_session(
            &policy,
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &Meta::new(session, "codex".into(), temp.path().display().to_string()),
            &Redactor::new(Default::default()),
        )
        .unwrap();
        let public = projection.public_value().to_string();
        assert!(!public.contains(private_body));
        assert!(public.contains("Public overview"));
        let records = storage::parse_envelopes(projection.log()).unwrap();
        for (record, reason) in records.iter().zip([
            Omission::File,
            Omission::File,
            Omission::ToolCall,
            Omission::ToolOutput,
            Omission::File,
            Omission::File,
        ]) {
            assert!(record.content.to_string().contains(reason.text()));
        }
        assert_eq!(
            records[6].content["message"]["content"][0]["type"],
            "tool_use"
        );
        assert_eq!(
            records[7].content["message"]["content"][0]["type"],
            "tool_result"
        );
        let layer = &projection.private;
        let (private_log, private_view) = layer.session_bytes().unwrap();
        assert_eq!(private_log.as_str(), log);
        assert_eq!(private_view.as_str(), log);
    }

    #[test]
    fn reused_call_ids_and_unknown_shell_outputs_cannot_borrow_file_authorization() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src/main.rs");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        let session = format!("agit-{}", "a".repeat(40));
        let call = |name: &str| json!({"type":"response_item", "payload":{"type":"function_call", "name":name, "call_id":"reused", "arguments":json!({"file_path":source}).to_string()}});
        let raw = [
            call("Read"), call("shell"),
            json!({"type":"response_item", "payload":{"type":"function_call_output", "call_id":"reused", "output":"ambiguous body"}}),
            json!({"type":"future", "opaque":"unknown body"}),
        ].into_iter().map(|v| format!("{v}\n")).collect::<String>();
        let log = transcript::wrap_lines(&raw, "codex", &session);
        let policy = PrivacyPolicy {
            workspace: Some(temp.path().into()),
            ..Default::default()
        };
        let projection = project_session(
            &policy,
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &Meta::new(session, "codex".into(), temp.path().display().to_string()),
            &Redactor::new(Default::default()),
        )
        .unwrap();
        assert!(!projection.log().contains("ambiguous body"));
        assert!(!projection.log().contains("unknown body"));
        assert_eq!(projection.report.omissions.len(), 4);
    }

    #[test]
    fn file_exclusions_apply_with_or_without_call_ids() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(temp.path().join("src/main.rs"), "allowed").unwrap();
        let session = format!("agit-{}", "a".repeat(40));
        let mut blocks = Vec::new();
        for name in ["Write", "Edit"] {
            for (index, id) in [Some("valid"), None, Some("")].into_iter().enumerate() {
                for (path, body) in [
                    ("private.txt", "EXCLUDED_BODY"),
                    ("src/main.rs", "ALLOWED_BODY"),
                ] {
                    let input = if name == "Write" {
                        json!({"file_path":path,"content":body})
                    } else {
                        json!({"file_path":path,"old_string":body,"new_string":body})
                    };
                    let mut block = json!({"type":"tool_use","name":name,"input":input});
                    if let Some(id) = id {
                        block["id"] = json!(if id.is_empty() {
                            String::new()
                        } else {
                            format!("{name}-{path}-{index}")
                        });
                    }
                    blocks.push(block);
                }
            }
        }
        let raw = format!(
            "{}\n",
            json!({"type":"assistant","cwd":temp.path(),"message":{"role":"assistant","content":blocks}})
        );
        let log = transcript::wrap_lines(&raw, "claude-code", &session);
        let projection = project_session(
            &PrivacyPolicy {
                workspace: Some(temp.path().into()),
                exclude: vec!["private.txt".into()],
                ..Default::default()
            },
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &Meta::new(
                session,
                "claude-code".into(),
                temp.path().display().to_string(),
            ),
            &Redactor::new(Default::default()),
        )
        .unwrap();
        assert!(!projection.log().contains("EXCLUDED_BODY"));
        let records = storage::parse_envelopes(projection.log()).unwrap();
        let projected = records[0].content["message"]["content"].as_array().unwrap();
        for (source, projected) in blocks.iter().zip(projected) {
            if source["input"]["file_path"] == "private.txt" {
                assert_eq!(projected["input"]["notice"], Omission::File.text());
            } else {
                assert_eq!(projected["type"], "tool_use");
                assert_eq!(projected["input"]["file_path"], "<workspace>/src/main.rs");
                assert!(projected.to_string().contains("ALLOWED_BODY"));
            }
        }
        assert_eq!(projection.report.omissions.len(), 6);
    }

    #[test]
    fn json_tool_results_retain_metadata_and_array_structure() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        let path = temp.path().join("src/main.rs");
        let results = [
            json!({"status":200,"mime_type":"application/json","body":{"message":"RETAIN_ME","secret":"SECRET_VALUE","path":path},"metadata":{"mimeType":"text/plain","media_type":"application/json","data":"RETAIN_DATA"}}),
            json!([
                {"type":"file","name":"main.rs","path":path,"secret":"SECRET_VALUE"},
                {"type":"directory","name":"src"}
            ]),
            json!(["SECRET_VALUE",7,true,null,{"type":"text","text":"RETAIN_ROW","row":1},[path,"SECRET_VALUE"]]),
            json!([]),
        ];
        let (projection, _) = project_tool_results(&results, temp.path(), AttachmentMode::Original);
        // A result made of parts keeps its text parts only: a listing's entries and scalar rows
        // publish nothing.
        let expected = [
            json!({"status":200,"mime_type":"application/json","body":{"message":"RETAIN_ME","secret":"MASKED","path":"<workspace>/src/main.rs"},"metadata":{"mimeType":"text/plain","media_type":"application/json","data":"RETAIN_DATA"}}),
            json!([]),
            json!([{"type":"text","text":"RETAIN_ROW","row":1}]),
            json!([]),
        ];
        let records = storage::parse_envelopes(projection.log()).unwrap();
        assert_eq!(records.len(), expected.len() + 1);
        for (record, expected) in records.iter().skip(1).zip(expected) {
            let content = record.content["message"]["content"][0]["content"]
                .as_str()
                .unwrap();
            assert_eq!(serde_json::from_str::<Value>(content).unwrap(), expected);
        }
        assert!(projection.report.omissions.is_empty());
    }

    #[test]
    fn explicit_content_blocks_omit_attachment_payloads_and_recover_originals() {
        let temp = tempfile::tempdir().unwrap();
        let results = [json!([
            {"type":"text","text":"BEFORE SECRET_VALUE"},
            {"type":"file","file":{"file_data":"PRIVATE_FILE_BODY"}},
            {"type":"document","source":{"type":"text","data":"PRIVATE_DOCUMENT_BODY"}},
            {"mimeType":"image/png","name":"SECRET_VALUE.png","size":12,"data":"SECRET_VALUE/PRIVATE_IMAGE_BODY","url":"https://private.invalid/private-image","file_id":"PRIVATE_ID"},
            {"type":"output_text","text":"AFTER"}
        ])];
        // A tool result's text parts (output_text included) publish in every attachment mode;
        // its other parts publish nothing, and the owner's encrypted original keeps them.
        for mode in [
            AttachmentMode::Omit,
            AttachmentMode::Original,
            AttachmentMode::Metadata,
        ] {
            let (projection, log) = project_tool_results(&results, temp.path(), mode);
            let records = storage::parse_envelopes(projection.log()).unwrap();
            assert_eq!(
                records[1].content["message"]["content"][0]["content"],
                "BEFORE MASKED\nAFTER"
            );
            assert!(projection.report.omissions.is_empty());
            for hidden in [
                "PRIVATE_IMAGE_BODY",
                "PRIVATE_FILE_BODY",
                "PRIVATE_DOCUMENT_BODY",
                "private.invalid",
                "PRIVATE_ID",
                "SECRET_VALUE",
            ] {
                assert!(!projection.log().contains(hidden), "{hidden}");
            }
            let (private_log, private_view) = projection.private.session_bytes().unwrap();
            assert_eq!(private_log.as_str(), log);
            assert_eq!(private_view.as_str(), log);
        }
    }

    #[test]
    fn kept_image_parts_follow_the_attachment_mode() {
        let temp = tempfile::tempdir().unwrap();
        let image = json!({"type":"image","name":"SECRET_VALUE.png","mimeType":"image/png","size":12,
             "source":{"type":"base64","media_type":"image/png","data":"PRIVATE_IMAGE_BODY"},
             "url":"https://private.invalid/private-image","file_id":"PRIVATE_ID"});
        let text = json!({"type":"text","text":"BEFORE SECRET_VALUE"});
        let results = [json!([text.clone(), image.clone()])];
        let message = [json!({"type":"user","message":{"role":"user","content":[text, image]}})];
        // A kept image reaches the attachment mode both inside a tool result and as a
        // user message block.
        let entry_points: [&dyn Fn(&Path, AttachmentMode) -> (SessionProjection, String); 2] = [
            &|workspace, mode| project_tool_results(&results, workspace, mode),
            &|workspace, mode| project_records(&message, workspace, mode),
        ];
        for project in entry_points {
            let (original, _) = project(temp.path(), AttachmentMode::Original);
            assert!(original.log().contains("PRIVATE_IMAGE_BODY"));
            assert!(original.log().contains("MASKED.png"));
            let (metadata, log) = project(temp.path(), AttachmentMode::Metadata);
            assert!(metadata.log().contains("BEFORE MASKED"));
            assert!(metadata.log().contains("MASKED.png"));
            for hidden in [
                "PRIVATE_IMAGE_BODY",
                "private.invalid",
                "PRIVATE_ID",
                "SECRET_VALUE",
            ] {
                assert!(
                    !metadata.log().contains(hidden),
                    "metadata exposes {hidden}"
                );
            }
            let (private_log, _) = metadata.private.session_bytes().unwrap();
            assert_eq!(private_log.as_str(), log);
            assert_ne!(metadata.policy_digest, original.policy_digest);
        }
        let mut old = serde_json::to_value(PrivacyPolicy::default()).unwrap();
        old.as_object_mut().unwrap().remove("attachments");
        assert_eq!(
            serde_json::from_value::<PrivacyPolicy>(old)
                .unwrap()
                .attachments,
            AttachmentMode::Original
        );
    }

    fn project_tool_results(
        results: &[Value],
        workspace: &Path,
        attachments: AttachmentMode,
    ) -> (SessionProjection, String) {
        let call = json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"file","name":"Read","input":{"file_path":workspace.join("src/main.rs")}}]}});
        let records = std::iter::once(call).chain(results.iter().map(|result| {
            json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"file","content":result}]}})
        })).collect::<Vec<_>>();
        project_records(&records, workspace, attachments)
    }

    fn project_records(
        records: &[Value],
        workspace: &Path,
        attachments: AttachmentMode,
    ) -> (SessionProjection, String) {
        let session = format!("agit-{}", "c".repeat(40));
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        let raw = records
            .iter()
            .map(|record| format!("{record}\n"))
            .collect::<String>();
        let log = transcript::wrap_lines(&raw, "claude-code", &session);
        let policy = PrivacyPolicy {
            attachments,
            workspace: Some(workspace.into()),
            replacements: vec![super::super::privacy::ReplacementRule {
                pattern: "SECRET_VALUE".into(),
                replacement: "MASKED".into(),
                regex: false,
            }],
            ..Default::default()
        };
        let projection = project_session(
            &policy,
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &Meta::new(
                session,
                "claude-code".into(),
                workspace.display().to_string(),
            ),
            &Redactor::new(Default::default()),
        )
        .unwrap();
        (projection, log)
    }

    #[test]
    fn native_control_records_remain_private_in_minimal_metadata_mode() {
        let temp = tempfile::tempdir().unwrap();
        let session = format!("agit-{}", "b".repeat(40));
        let private = [
            "private-planning-branch",
            "https://private.example/organization/project.git",
            "Private launch instructions for the Elm project.",
            "Private developer instructions for this turn.",
            "Private future control payload.",
        ];
        let raw = [
            json!({"type":"session_meta","payload":{
                "cwd":temp.path(),"git":{"branch":private[0],"repository_url":private[1]},
                "base_instructions":{"text":private[2]}
            }}),
            json!({"type":"turn_context","payload":{"cwd":temp.path(),"developer_instructions":private[3]}}),
            json!({"type":"future_control","payload":{"nested":{"value":private[4]}}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Public question"}],
                "internal_chat_message_metadata_passthrough":{"content_item_kinds":["user.text"]}}}),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Public answer"}]}}),
        ].into_iter().map(|record| format!("{record}\n")).collect::<String>();
        let log = transcript::wrap_lines(&raw, "codex", &session);
        let metadata = Meta::new(session, "codex".into(), temp.path().display().to_string());
        let policy = PrivacyPolicy {
            workspace: Some(temp.path().into()),
            ..Default::default()
        };
        assert_eq!(
            policy.metadata,
            super::super::privacy::MetadataMode::Minimal
        );
        let projection = project_session(
            &policy,
            &mut PathAliasStore::default(),
            None,
            &log,
            &log,
            &metadata,
            &Redactor::new(Default::default()),
        )
        .unwrap();
        let public = projection.public_value().to_string();
        for value in private {
            assert!(
                !public.contains(value),
                "private control value escaped: {value}"
            );
        }
        assert!(projection.log().contains("Public question"));
        assert!(projection.log().contains("Public answer"));
        let records = storage::parse_envelopes(projection.log()).unwrap();
        for record in &records[..3] {
            assert_eq!(
                record.content["message"]["content"][0]["text"],
                Omission::NativeRecord.text()
            );
            assert_eq!(record.content["isMeta"], true);
        }
        assert_eq!(projection.report.omissions.len(), 3);
        assert!(transcript::display::parse(projection.log()).is_ok());

        let layer = &projection.private;
        assert_eq!(layer.session_bytes().unwrap().0.as_str(), log);
    }

    #[test]
    fn evidence_references_and_legacy_runtime_quotes_keep_source_restrictions() {
        let session = format!("agit-{}", "a".repeat(40));
        let raw = json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"missing-call","output":"PRIVATE_QUOTED_OUTPUT"}});
        let original = transcript::wrap_lines(&format!("{raw}\n"), "codex", &session);
        let record = storage::parse_envelopes(&original).unwrap().remove(0);
        let text = format!(
            "{EVIDENCE_PREFIX}{}",
            json!({"runtime":record.source,"session":record.session_id,"record":record.content})
        );
        let quote = |reference: Value| {
            transcript::wrap_lines(
                &format!(
                    "{}\n",
                    json!({"type":"user","message":{"role":"user","content":"PRIVATE_FORGED_QUOTE"},EVIDENCE_FIELD:reference})
                ),
                "claude-code",
                &session,
            )
        };
        let mut log = original;
        let quoted = quote(serde_json::to_value(EvidenceReference::from_record(&record)).unwrap());
        log.push_str(&quoted);
        let nested = storage::parse_envelopes(&quoted).unwrap().remove(0);
        log.push_str(&quote(
            serde_json::to_value(EvidenceReference::from_record(&nested)).unwrap(),
        ));
        let mut unsupported = EvidenceReference::from_record(&record);
        unsupported.version = 2;
        log.push_str(&quote(serde_json::to_value(unsupported).unwrap()));
        log.push_str(&quote(Value::Null));
        let legacy = transcript::wrap_lines(
            &format!(
                "{}\n",
                json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}})
            ),
            "codex",
            &session,
        );
        log.push_str(&legacy);
        let policy = PrivacyPolicy::default();
        let metadata = Meta::new(session, "codex".into(), String::new());
        let project = |log: &str| {
            project_session(
                &policy,
                &mut PathAliasStore::default(),
                None,
                log,
                log,
                &metadata,
                &Redactor::new(Default::default()),
            )
            .unwrap()
        };
        let projected = project(&log);
        assert!(!projected.log().contains("PRIVATE_QUOTED_OUTPUT"));
        assert!(!projected.log().contains("PRIVATE_FORGED_QUOTE"));
        assert!(projected.log().contains("policy-projected"));
        assert!(
            projected
                .report()
                .omissions
                .iter()
                .any(|notice| notice.reason == "recovered evidence source is unavailable")
        );
        let detached = project(&legacy);
        assert!(!detached.log().contains("PRIVATE_QUOTED_OUTPUT"));
        assert_eq!(
            detached.report().omissions[0].reason,
            "recovered evidence source is unavailable"
        );
    }
}

#[cfg(test)]
mod reuse_tests;
