//! A private spool carries complete snapshots without changing field projection order.

use super::*;
use crate::domain::privacy::projector::{Outcome, Status};
use std::io::Read;

thread_local! {
    static ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn active() -> bool {
    ACTIVE.with(std::cell::Cell::get)
}

struct ActiveProjection;
impl Drop for ActiveProjection {
    fn drop(&mut self) {
        ACTIVE.with(|active| active.set(false));
    }
}

pub(crate) fn with_projection<T>(repo: &Path, project: impl FnOnce() -> Result<T>) -> Result<T> {
    ACTIVE.with(|active| active.set(true));
    let _active = ActiveProjection;
    crate::domain::privacy::association::during_projection(repo, project)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    policy: PrivacyPolicy,
    aliases: PathAliasStore,
    branch: Option<String>,
    metadata: Meta,
    session: String,
    persona: crate::domain::redact::Persona,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    files: BTreeMap<String, String>,
    report: ProjectionReport,
    aliases: PathAliasStore,
}

fn bounded(path: &Path, limit: usize) -> Result<Zeroizing<String>> {
    let metadata = std::fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_file() && metadata.len() <= limit as u64,
        "delivery spool exceeds its budget"
    );
    let mut text = Zeroizing::new(String::new());
    std::fs::File::open(path)?
        .take(limit as u64 + 1)
        .read_to_string(&mut text)?;
    ensure!(text.len() <= limit, "delivery spool exceeds its budget");
    Ok(text)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn project(
    snapshot: snapshot::PublicationSnapshot,
    policy: &PrivacyPolicy,
    aliases: &mut PathAliasStore,
    branch: Option<&str>,
    redactor: &Redactor,
    session: &str,
    repo: &Path,
) -> Result<(BTreeMap<String, Vec<u8>>, ProjectionReport)> {
    if cfg!(test)
        || crate::domain::privacy_git::local_preparation_reference()
        || redactor.persona_for_publication().is_none()
    {
        return snapshot.project_delivery(policy, aliases, branch, redactor, session);
    }
    let attempted = (|| -> Result<Output> {
        let directory = tempfile::Builder::new()
            .prefix("agit-delivery-")
            .tempdir()?;
        let input = Input {
            policy: policy.clone(),
            aliases: aliases.clone(),
            branch: branch.map(str::to_owned),
            metadata: snapshot.metadata.clone(),
            session: session.into(),
            persona: redactor
                .persona_for_publication()
                .context("publication persona is unavailable")?,
        };
        std::fs::write(
            directory.path().join("input.json"),
            Zeroizing::new(serde_json::to_vec(&input)?),
        )?;
        std::fs::write(directory.path().join("LOG"), snapshot.log.as_bytes())?;
        std::fs::write(directory.path().join("VIEW"), snapshot.view.as_bytes())?;
        let request = serde_json::to_string(directory.path())?;
        crate::domain::privacy::service::project_delivery(repo, &request)?;
        let bytes = bounded(
            &directory.path().join("output.json"),
            storage::MAX_MATERIALIZED_BYTES,
        )?;
        let output: Output = serde_json::from_str(&bytes)?;
        output.report.validate(&policy.digest()?)?;
        Ok(output)
    })();
    let output = match attempted {
        Ok(output) => output,
        Err(_) => {
            let started = crate::domain::privacy_git::local_prepare::stage();
            let result = snapshot.project_delivery(policy, aliases, branch, redactor, session);
            crate::domain::privacy_git::local_prepare::record_stage("worker_fallback", started);
            return result;
        }
    };
    *aliases = output.aliases;
    Ok((
        output
            .files
            .into_iter()
            .map(|(path, text)| (path, text.into_bytes()))
            .collect(),
        output.report,
    ))
}

pub(crate) fn execute(repo: Option<&Path>, text: &str) -> Result<Outcome> {
    let directory: std::path::PathBuf = serde_json::from_str(text)?;
    ensure!(
        std::fs::symlink_metadata(&directory)?.is_dir(),
        "delivery spool is not a directory"
    );
    let mut input: Input = serde_json::from_str(&bounded(
        &directory.join("input.json"),
        meta::MAX_BYTES * 8,
    )?)?;
    let log = bounded(&directory.join("LOG"), storage::MAX_MATERIALIZED_BYTES)?;
    let view = bounded(&directory.join("VIEW"), storage::MAX_MATERIALIZED_BYTES)?;
    let repo = repo.context("delivery repository is missing")?;
    let redactor = Redactor::new(input.persona).with_repository(repo)?;
    let mut projection = with_projection(repo, || {
        project_session_internal(
            &input.policy,
            &mut input.aliases,
            input.branch.as_deref(),
            &log,
            &view,
            &input.metadata,
            &redactor,
            false,
        )
    })?;
    let files = projection
        .prepare_git(&input.session)?
        .into_iter()
        .map(|(name, bytes)| Ok((name, String::from_utf8(bytes)?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let output = Output {
        files,
        report: projection.report().clone(),
        aliases: input.aliases,
    };
    let bytes = Zeroizing::new(serde_json::to_vec(&output)?);
    ensure!(
        bytes.len() <= storage::MAX_MATERIALIZED_BYTES,
        "delivery output exceeds its budget"
    );
    std::fs::write(directory.join("output.json"), &bytes)?;
    Ok(Outcome {
        content: "true".into(),
        status: Status::Complete,
        replacements: 0,
        unresolved: 0,
        consumed: None,
        unprocessed: 0,
        omitted: 0,
        reason: None,
        protocol: None,
    })
}
