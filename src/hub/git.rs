//! Git subprocesses that talk to the hub.
//!
//! # Why here and not `domain::repo`
//!
//! `clone` / `fetch` / `push` are the only git operations that need **authentication**, and
//! authentication is the hub's business: where the token comes from and how it is exchanged
//! once it expires — both answers live next door to this module. `domain::repo` owns "what a
//! repo looks like", and those operations (`add` / `commit` / `tag` / `show`) are entirely
//! local and need no credentials.
//!
//! # The token travels in the environment, not into `.git/config` and not into argv
//!
//! Git's configuration environment scopes the authorization and identity headers to the
//! validated repository URL. An empty entry resets inherited headers at that scope. Redirects
//! are disabled there because Git can reuse the initial URL's headers for later protocol calls.
//!
//! Of the three routes, only this one is safe:
//!
//! * Writing it into the remote URL (`https://x:<token>@hub/...`) **persists** it into
//!   `.git/config`, and an access token is due for exchange within the hour; worse, it turns up
//!   in `git remote -v` output, in push error messages, and in any log that gets pasted.
//! * `git -c http.extraHeader=...` puts the token in argv, where any user on the same machine
//!   sees it with `ps`.
//! * An environment variable is visible only to this one subprocess and is gone once the process
//!   exits, leaving no credential on disk. Supervised work can retain an immutable `agent_id`
//!   in a repository-local pin; that identifier is not a secret.
//!
//! [`redact_url`] stays regardless: a user may have configured a URL with credentials by hand,
//! and the credentials have to come off before we print it.
//!
//! # A 401 is retried once
//!
//! An access token is valid for only an hour, so "the token expired" is the normal case, not an
//! exception. The approach matches [`super::Client`]'s REST retry: check the locally recorded
//! expiry first and exchange the token when it has passed; a 401 after that exchange means the
//! refresh token is dead too, and retrying past it only fills the server's logs.
//!
//! Git's exit code cannot identify an authentication failure (they are all 128), so the test is
//! a keyword in stderr. stderr is forwarded to the user and kept at the same time — plain
//! `inherit` leaves nothing to judge on, and capturing all of it makes push's progress bar
//! disappear, so a large repo looks hung.

use crate::Result;
use crate::domain::repo::Repo;
use anyhow::Context;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

mod frozen;
pub mod inspection_summary;
mod ref_read;
mod scoped_fetch;
mod tag_fetch;
pub use crate::domain::secrets::publication::InspectionFailure;
pub(crate) use frozen::HISTORY_CHANGED;
pub(crate) use scoped_fetch::Unavailable as ScopedRefUnavailable;

/// The kind of the Hub's refusal of a push that met another write to the same repository: its
/// lock or write lease stayed held for the whole wait. The Hub sends it before any ref moves, so
/// the same push can go through once the other write is done. A bare 503 without it is a Hub that
/// couldn't answer.
pub(crate) const REPOSITORY_BUSY: &str = "repository_busy";
pub use frozen::{
    AdvertisementUnread, BlockedContentInspection, BlockedInspection, CapturedPublication,
    CompleteContentInspection, CompleteInspection, ContentInspection, FrozenPublication,
    InspectionReport, PreparedPayloadAvailability, PreparedPublication, PublicationInspection,
};
pub use tag_fetch::TagFetch;
mod frozen_lfs_stage;
pub use frozen_lfs_stage::{LfsStagingError, LfsStagingFailure, StagedLfsPayloads};
mod publication_report;
pub use publication_report::{
    LfsAttemptKind, LfsPublicationAttempt, LfsPublicationPhase, PublicationAttempt,
    PublicationPhase, PublicationReport, PublicationStatus, PublishedRef, SecretFindingsAcceptance,
    Unanswered,
};
mod publication_output;

/// Git and Git LFS authentication diagnostics identify when a credential retry is appropriate.
/// Other transport failures must not consume a credential refresh.
const AUTH_MARKERS: &[&str] = &[
    "error: 401",
    "error: 403",
    "HTTP 401",
    "HTTP 403",
    "returned error: 401",
    "returned error: 403",
    "Authentication failed",
    "Authentication required",
    "could not read Username",
    "unable to get password from user",
    "terminal prompts disabled",
];

pub(crate) fn looks_like_auth_failure(stderr: &str) -> bool {
    AUTH_MARKERS.iter().any(|m| stderr.contains(m))
}

/// What Git, curl or the system print when a connection to the Hub failed on its way: nothing was
/// answered, so the same request can go through once the network or the Hub is back. Matched in
/// lowercase, and only where no HTTP status was printed: a status says the Hub answered.
const TRANSPORT_MARKERS: &[&str] = &[
    "timed out",
    "timeout",
    // Git's low-speed limit (`http.lowSpeedTime`): the connection stalled with no answer.
    "operation too slow",
    "connection reset",
    "connection refused",
    "failed to connect",
    "couldn't connect",
    "could not resolve host",
    "could not resolve proxy",
    "empty reply from server",
    "remote end hung up",
    "unexpected disconnect",
    "connection was closed",
    "recv failure",
    "send failure",
    "early eof",
    "http/2 stream",
    "http2 stream",
];

/// Whether Git's diagnostics say the connection to the Hub failed with no answer from it.
pub(crate) fn looks_like_transport_failure(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    TRANSPORT_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Authentication classification reads Git's diagnostics, so transport subprocesses use a
/// stable diagnostic language without changing the caller's environment.
fn transport_command() -> Command {
    let mut command = crate::infra::git_runtime::command();
    command.env("LC_ALL", "C").env("LANGUAGE", "C");
    command.env("GIT_LFS_SKIP_SMUDGE", "1");
    command
}

fn quote_git_parameter(value: &str) -> String {
    let mut quoted = String::from("'");
    for character in value.chars() {
        if matches!(character, '\'' | '!') {
            quoted.push('\'');
            quoted.push('\\');
            quoted.push(character);
            quoted.push('\'');
        } else {
            quoted.push(character);
        }
    }
    quoted.push('\'');
    quoted
}

/// The top-level agit command behind a Hub transport request. The Hub counts a download only
/// for commands that fetch repository content on the user's behalf.
const COMMAND_HEADER: &str = "X-AgentGit-Command";

/// One random identifier per agit process. The Hub collapses every request that carries the
/// same value for one repository into one download, so credential retries and negotiation
/// rounds are not counted again.
const OPERATION_HEADER: &str = "X-AgentGit-Operation";

/// Answered by the Hub with a push advertisement when the account writes the repository only
/// through its organization's base permission.
pub(crate) const PUSH_ROUTE_HEADER: &str = "X-AgentGit-Push-Route";
pub(crate) const PUSH_ROUTE_BASE: &str = "base";

/// Sent with this process's transport requests once the person at the terminal confirmed
/// publishing to a public repository written only through the base permission. The Hub refuses
/// such a push without it, so an automatic upload, which never asks, publishes nothing there.
const PERSON_CONFIRMED_HEADER: &str = "X-AgentGit-Person-Confirmed";

static PERSON_CONFIRMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Records that the person answered the publication question for this process.
pub(crate) fn confirm_person_publication() {
    PERSON_CONFIRMED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// A fresh identifier per process links the requests of one invocation and nothing else; if it
/// were persisted, separate invocations would collapse into one download. The session reuse
/// receipt carries the same value in its body, so the Hub records a retried receipt once.
pub(crate) fn operation_id() -> &'static str {
    static OPERATION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    OPERATION.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

/// These headers name the invocation, never its arguments: no repository, branch or session
/// name, path or machine identifier. Outside a dispatched command the command header is
/// omitted, so the Hub treats the request as unattributed instead of guessing.
///
/// A REST call names a session only when naming it is the call's purpose: the reuse receipt
/// `agit run` sends ([`super::Client::record_session_reuse`]) names the repository, the source
/// session and commit, whether the run forks or continues, and this operation id; an invitation
/// minted by `agit repo invite owner/name@branch` names the session its link opens
/// ([`super::Client::create_invitation`]).
fn invocation_headers() -> Vec<(&'static str, &'static str)> {
    let mut headers = Vec::new();
    if let Some(command) = crate::commands::echo::active_command() {
        headers.push((COMMAND_HEADER, command));
    }
    headers.push((OPERATION_HEADER, operation_id()));
    if PERSON_CONFIRMED.load(std::sync::atomic::Ordering::SeqCst) {
        headers.push((PERSON_CONFIRMED_HEADER, "public"));
    }
    headers
}

fn transport_env_after(
    prepared: Option<&OsStr>,
    token: Option<&str>,
    expected_agent_id: Option<&str>,
    urls: &[String],
    accept_secret_findings: bool,
) -> Vec<(String, OsString)> {
    let invocation = invocation_headers();
    let mut settings = vec![("http.extraHeader".to_string(), String::new())];
    if token.is_some() {
        settings.push(("credential.helper".into(), String::new()));
    }
    for url in urls {
        let key = format!("http.{url}.extraHeader");
        settings.push((key.clone(), String::new()));
        if let Some(token) = token {
            settings.push((key.clone(), format!("Authorization: Bearer {token}")));
        }
        if let Some(expected_agent_id) = expected_agent_id {
            settings.push((
                key.clone(),
                format!(
                    "{}: {expected_agent_id}",
                    super::identity::EXPECTED_AGENT_ID_HEADER
                ),
            ));
        }
        // The empty entry above resets inherited headers at this scope, so these must follow it.
        for (name, value) in &invocation {
            settings.push((key.clone(), format!("{name}: {value}")));
        }
        if accept_secret_findings {
            settings.push((key, "X-AgentGit-Accept-Secret-Findings: true".into()));
        }
        settings.push((format!("http.{url}.followRedirects"), "false".into()));
    }
    let mut parameters = prepared.unwrap_or_default().to_os_string();
    for (key, value) in settings {
        if !parameters.is_empty() {
            parameters.push(" ");
        }
        parameters.push(quote_git_parameter(&key));
        parameters.push("=");
        parameters.push(quote_git_parameter(&value));
    }
    vec![("GIT_CONFIG_PARAMETERS".into(), parameters)]
}

/// Destination validation and credential selection stay fixed across Git retries.
struct TransportIdentity {
    client: Option<super::Client>,
    urls: Vec<String>,
    agent_id: Option<String>,
    execution: Option<frozen::Execution>,
    lfs: Option<(String, String)>,
    accept_secret_findings: bool,
    fetch_scope: Option<scoped_fetch::Selection>,
}

impl TransportIdentity {
    fn new(
        dir: Option<&Path>,
        args: &[&str],
        identity: &super::identity::RemoteIdentity,
    ) -> Result<Self> {
        Self::for_hub(dir, args, &identity.hub, Some(&identity.agent_id))
    }

    fn for_hub(
        dir: Option<&Path>,
        args: &[&str],
        hub: &str,
        agent_id: Option<&str>,
    ) -> Result<Self> {
        Self::with_client(dir, args, hub, agent_id, || {
            super::Client::for_stored_hub(hub)
        })
    }

    fn with_client(
        dir: Option<&Path>,
        args: &[&str],
        hub: &str,
        agent_id: Option<&str>,
        client: impl FnOnce() -> super::Client,
    ) -> Result<Self> {
        let command_index = args
            .iter()
            .position(|arg| matches!(*arg, "clone" | "fetch" | "push" | "pull" | "ls-remote"))
            .context("Git transport command is missing")?;
        let command = args[command_index];
        let requested = args
            .iter()
            .skip(command_index + 1)
            .find(|arg| !arg.starts_with('-'))
            .copied()
            .context("Git transport remote is missing")?;
        let temporary;
        // Clone reads global Git configuration without adopting the enclosing repository's
        // local configuration. URL expansion must use the same configuration boundary.
        let directory = match dir {
            Some(directory) if command != "clone" => directory,
            _ => {
                temporary = tempfile::tempdir()?;
                temporary.path()
            }
        };
        let repo = Repo::at(directory);
        let named = matches!(command, "push" | "fetch" | "pull");
        let mut urls = Vec::new();
        let mut unauthenticated = false;
        let destinations = if named {
            named_destinations(&repo, requested, command == "push")?
        } else {
            explicit_destination(&repo, requested)?
        };
        for (original, effective) in destinations {
            let original_scope = require_transport_hub(&original, hub)?;
            let effective_scope = require_transport_hub(&effective, hub)?;
            if original_scope.is_some()
                && let Some(url) = effective_scope
            {
                if !urls.contains(&url) {
                    urls.push(url);
                }
            } else {
                unauthenticated = true;
            }
        }
        anyhow::ensure!(
            urls.is_empty() || !unauthenticated,
            "a Git remote cannot mix authenticated Hub URLs with other transports"
        );
        let lfs = if args[..command_index].contains(&"lfs") {
            anyhow::ensure!(
                matches!(command, "push" | "fetch") && urls.len() == 1 && !unauthenticated,
                "LFS requires one validated HTTP Hub remote"
            );
            Some((
                requested.to_owned(),
                format!("{}/info/lfs", urls[0].trim_end_matches('/')),
            ))
        } else {
            None
        };
        let client = (!urls.is_empty()).then(client);
        Ok(Self {
            client,
            urls,
            agent_id: agent_id.map(str::to_string),
            execution: None,
            lfs,
            accept_secret_findings: false,
            fetch_scope: None,
        })
    }

    fn select_branch(&mut self, branch: &str) -> Result<bool> {
        let Some(client) = &self.client else {
            return Ok(false);
        };
        let config = match client.hub_config() {
            Ok(config) => config,
            Err(error)
                if error
                    .downcast_ref::<super::client::ApiError>()
                    .is_some_and(|api| api.status == 404) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        if !config.accepts_fetch_scope() {
            return Ok(false);
        }
        anyhow::ensure!(
            self.urls.len() == 1 && self.agent_id.is_some(),
            "scoped fetch requires one immutable Hub destination"
        );
        self.fetch_scope = Some(scoped_fetch::Selection::branch(branch)?);
        Ok(true)
    }

    fn select_version(&mut self, version: &str) -> Result<bool> {
        let Some(client) = &self.client else {
            return Ok(false);
        };
        let config = match client.hub_config() {
            Ok(config) => config,
            Err(error)
                if error
                    .downcast_ref::<super::client::ApiError>()
                    .is_some_and(|api| api.status == 404) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        if !config.accepts_fetch_version() {
            return Ok(false);
        }
        anyhow::ensure!(
            self.urls.len() == 1 && self.agent_id.is_some(),
            "scoped fetch requires one immutable Hub destination"
        );
        self.fetch_scope = Some(scoped_fetch::Selection::version(
            client,
            &self.urls[0],
            self.agent_id
                .as_deref()
                .expect("validated repository identity"),
            version,
        )?);
        Ok(true)
    }

    fn token(&self) -> Result<Option<String>> {
        self.client
            .as_ref()
            .map(super::Client::checked_access_token)
            .transpose()
            .map(Option::flatten)
    }

    fn refresh(&self) -> Result<bool> {
        self.client
            .as_ref()
            .map(super::Client::refresh_access)
            .transpose()
            .map(|result| result.unwrap_or(false))
    }

    fn environment(&self) -> Result<Vec<(String, OsString)>> {
        self.environment_in(self.execution.as_ref(), self.lfs.is_some())
    }

    fn environment_in(
        &self,
        execution: Option<&frozen::Execution>,
        lfs: bool,
    ) -> Result<Vec<(String, OsString)>> {
        let scope = self
            .fetch_scope
            .as_ref()
            .map(|selection| {
                selection.header(
                    self.client
                        .as_ref()
                        .context("scoped fetch has no Hub identity")?,
                    &self.urls[0],
                    self.agent_id
                        .as_deref()
                        .context("scoped fetch has no repository identity")?,
                )
            })
            .transpose()?;
        // LFS action headers carry transfer authority. Injecting the batch identity at the
        // repository prefix duplicates the receiver fence on upload and verification requests.
        let lfs_urls;
        let urls = if lfs {
            lfs_urls = self
                .urls
                .iter()
                .flat_map(|url| {
                    ["info/lfs/objects/batch", "info/refs", "git-upload-pack"]
                        .map(|path| format!("{}/{path}", url.trim_end_matches('/')))
                })
                .collect::<Vec<_>>();
            &lfs_urls
        } else {
            &self.urls
        };
        let mut environment = transport_env_after(
            execution.map(|execution| execution.parameters.as_os_str()),
            self.token()?.as_deref(),
            self.agent_id.as_deref(),
            urls,
            self.accept_secret_findings,
        );
        if let Some(scope) = scope {
            let parameters = &mut environment[0].1;
            parameters.push(" ");
            parameters.push(quote_git_parameter(&format!(
                "http.{}.extraHeader",
                self.urls[0]
            )));
            parameters.push("=");
            parameters.push(quote_git_parameter(&format!(
                "{}: {scope}",
                scoped_fetch::HEADER
            )));
            parameters.push(" 'protocol.version'='0'");
        }
        if lfs {
            let parameters = &mut environment[0].1;
            for url in &self.urls {
                parameters.push(" ");
                parameters.push(quote_git_parameter(&format!("http.{url}.extraHeader")));
                parameters.push("=''");
            }
        }
        if execution.is_none()
            && let Some((remote, endpoint)) = &self.lfs
        {
            constrain_lfs_environment(&mut environment, remote, endpoint);
        }
        if let Some(execution) = execution {
            execution.validate_parameters(&environment[0].1)?;
        }
        Ok(environment)
    }

    fn command(&self, dir: Option<&Path>) -> Command {
        self.command_in(dir, self.execution.as_ref())
    }

    fn command_in(&self, dir: Option<&Path>, execution: Option<&frozen::Execution>) -> Command {
        if let Some(execution) = execution {
            return execution.command();
        }
        let mut command = transport_command();
        if let Some(dir) = dir {
            command.arg("-C").arg(dir);
        }
        command
    }
}

/// Tracked LFS configuration cannot redirect a transport selected by repository identity.
fn constrain_lfs_environment(environment: &mut [(String, OsString)], remote: &str, endpoint: &str) {
    let parameters = &mut environment
        .iter_mut()
        .find(|(key, _)| key == "GIT_CONFIG_PARAMETERS")
        .expect("transport parameters are present")
        .1;
    constrain_lfs_parameters(parameters, remote, endpoint);
}

fn constrain_lfs_parameters(parameters: &mut OsString, remote: &str, endpoint: &str) {
    for (key, value) in [
        ("lfs.url".to_owned(), endpoint),
        ("lfs.pushurl".to_owned(), endpoint),
        (format!("remote.{remote}.lfsurl"), endpoint),
        (format!("remote.{remote}.lfspushurl"), endpoint),
        ("lfs.basictransfersonly".to_owned(), "true"),
        ("lfs.standalonetransferagent".to_owned(), ""),
        ("lfs.remote.autodetect".to_owned(), "false"),
        ("lfs.remote.searchall".to_owned(), "false"),
        ("lfs.transfer.enablehrefrewrite".to_owned(), "false"),
        ("lfs.allowincompletepush".to_owned(), "false"),
        ("lfs.skipdownloaderrors".to_owned(), "false"),
        ("lfs.fetchrecentalways".to_owned(), "false"),
        ("lfs.fetchinclude".to_owned(), ""),
        ("lfs.fetchexclude".to_owned(), ""),
    ] {
        parameters.push(" ");
        parameters.push(quote_git_parameter(&key));
        parameters.push("=");
        parameters.push(quote_git_parameter(value));
    }
}

/// Large-object transfers retain the selected Hub identity and its scoped authentication.
pub fn missing_lfs_uploads(
    repo: &Repo,
    pointers: &[crate::domain::lfs::Pointer],
    identity: &super::identity::RemoteIdentity,
) -> Result<Vec<crate::domain::lfs::Pointer>> {
    if pointers.is_empty() {
        return Ok(Vec::new());
    }
    super::identity::verify_transport_target(repo, identity)?;
    let transport =
        TransportIdentity::new(Some(repo.root()), &["lfs", "push", "origin"], identity)?;
    let agent = crate::hub::transport::agent(
        crate::hub::transport::transfer(ureq::Agent::config_builder())
            .max_redirects(0)
            .http_status_as_error(false)
            .build(),
    );
    missing_lfs_uploads_with_transport(pointers, &transport, &agent)
}

/// Availability checks reuse the caller's selected endpoint, account and HTTP execution context.
fn missing_lfs_uploads_with_transport(
    pointers: &[crate::domain::lfs::Pointer],
    transport: &TransportIdentity,
    agent: &ureq::Agent,
) -> Result<Vec<crate::domain::lfs::Pointer>> {
    use std::collections::HashMap;
    if pointers.is_empty() {
        return Ok(Vec::new());
    }
    let endpoint = &transport.lfs.as_ref().context("LFS endpoint is missing")?.1;
    let agent_id = transport
        .agent_id
        .as_deref()
        .context("LFS repository identity is missing")?;
    let mut missing = Vec::new();
    for batch in pointers.chunks(crate::domain::lfs::MAX_BATCH_OBJECTS) {
        let mut expected: HashMap<_, _> = batch.iter().map(|p| (p.oid.as_str(), p)).collect();
        anyhow::ensure!(
            expected.len() == batch.len(),
            "duplicate LFS object identity"
        );
        for pointer in batch {
            pointer.validate()?;
        }
        let send = || -> Result<_> {
            let mut request = agent
                .post(format!("{endpoint}/objects/batch"))
                .header("Accept", "application/vnd.git-lfs+json")
                .header("Content-Type", "application/vnd.git-lfs+json")
                .header(super::identity::EXPECTED_AGENT_ID_HEADER, agent_id);
            if let Some(token) = transport.token()? {
                request = request.header("Authorization", format!("Bearer {token}"));
            }
            for (name, value) in invocation_headers() {
                request = request.header(name, value);
            }
            Ok(request.send_json(serde_json::json!({
                "operation": "upload", "transfers": ["basic"], "objects": batch,
                "hash_algo": "sha256"
            }))?)
        };
        let mut response = send()?;
        if response.status() == 401 && transport.refresh()? {
            response = send()?;
        }
        anyhow::ensure!(
            response.status().is_success(),
            "LFS availability check failed with HTTP {}",
            response.status()
        );
        let body: serde_json::Value = response
            .body_mut()
            .with_config()
            .limit(1024 * 1024)
            .read_json()?;
        anyhow::ensure!(
            body.get("transfer").is_none_or(|value| value == "basic")
                && body.get("hash_algo").is_none_or(|value| value == "sha256"),
            "unsupported LFS batch transfer"
        );
        let objects = body["objects"]
            .as_array()
            .context("LFS batch objects are missing")?;
        for object in objects {
            let oid = object["oid"]
                .as_str()
                .context("LFS batch object identity is missing")?;
            let pointer = expected
                .remove(oid)
                .context("unexpected or duplicate LFS batch object")?;
            anyhow::ensure!(
                object["size"].as_u64() == Some(pointer.size),
                "LFS batch object size mismatch"
            );
            anyhow::ensure!(
                object.get("error").is_none(),
                "the Hub rejected LFS object {oid}"
            );
            if let Some(actions) = object.get("actions") {
                let actions = actions.as_object().context("invalid LFS batch actions")?;
                anyhow::ensure!(
                    actions.is_empty() || actions.contains_key("upload"),
                    "LFS upload action is missing"
                );
                if actions.contains_key("upload") {
                    missing.push(pointer.clone());
                }
            }
        }
        anyhow::ensure!(
            expected.is_empty(),
            "LFS batch response omitted requested objects"
        );
    }
    Ok(missing)
}

/// Native transfer receives only explicit object identities selected by the caller.
pub fn run_lfs_for_remote(
    repo: &Repo,
    args: &[&str],
    identity: &super::identity::RemoteIdentity,
) -> Result<Outcome> {
    crate::domain::lfs::local::require_client(repo)?;
    anyhow::ensure!(
        matches!(args.first(), Some(&"push" | &"fetch")),
        "unsupported LFS transport operation"
    );
    let mut command = vec!["lfs"];
    command.extend_from_slice(args);
    run_for_remote(repo, &command, identity)
}

/// A cold file read hydrates only its pointer and publishes the output after integrity verification.
pub fn download_lfs_file(
    repo: &Repo,
    path: &str,
    pointer_bytes: &[u8],
    output: &Path,
    identity: &super::identity::RemoteIdentity,
) -> Result<()> {
    crate::telemetry::measure(crate::telemetry::Operation::ArtifactDownload, || {
        download_lfs_file_telemetry_inner(repo, path, pointer_bytes, output, identity)
    })
}

fn download_lfs_file_telemetry_inner(
    repo: &Repo,
    path: &str,
    pointer_bytes: &[u8],
    output: &Path,
    identity: &super::identity::RemoteIdentity,
) -> Result<()> {
    let pointer = crate::domain::lfs::Pointer::parse(pointer_bytes)?
        .context("the requested file is not an LFS pointer")?;
    crate::domain::lfs::local::require_client(repo)?;
    super::identity::verify_transport_target(repo, identity)?;
    let transport =
        TransportIdentity::new(Some(repo.root()), &["lfs", "fetch", "origin"], identity)?;
    if transport
        .client
        .as_ref()
        .is_some_and(super::Client::access_expired)
    {
        transport.refresh()?;
    }
    let parent = output.parent().context("the output path has no parent")?;
    for attempt in 0..2 {
        let temporary = tempfile::NamedTempFile::new_in(parent)?;
        let mut child = transport_command()
            .arg("-C")
            .arg(repo.root())
            .args(["lfs", "smudge", "--", path])
            .envs(transport.environment()?)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_LFS_SKIP_SMUDGE", "0")
            .stdin(Stdio::piped())
            .stdout(temporary.reopen()?)
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to start the LFS download")?;
        let written = child
            .stdin
            .take()
            .context("LFS input is unavailable")?
            .write_all(pointer_bytes);
        let result = child
            .wait_with_output()
            .context("failed to wait for the LFS download")?;
        written?;
        if !result.status.success() {
            let error = String::from_utf8_lossy(&result.stderr);
            if attempt == 0 && looks_like_auth_failure(&error) && transport.refresh()? {
                continue;
            }
            anyhow::bail!("LFS download failed: {}", error.trim());
        }
        pointer.verify(temporary.reopen()?)?;
        temporary.as_file().sync_all()?;
        temporary.persist(output).map_err(|error| error.error)?;
        return Ok(());
    }
    anyhow::bail!("LFS authentication could not be renewed")
}

fn explicit_destination(repo: &Repo, requested: &str) -> Result<Vec<(String, String)>> {
    let effective = repo.git(&["ls-remote", "--get-url", "--", requested])?;
    let effective = effective.trim_end_matches(['\r', '\n']);
    anyhow::ensure!(!effective.is_empty(), "Git transport URL is missing");
    Ok(vec![(requested.to_string(), effective.to_string())])
}

fn named_destinations(repo: &Repo, requested: &str, push: bool) -> Result<Vec<(String, String)>> {
    let mut args = vec!["remote", "get-url", "--all"];
    if push {
        args.push("--push");
    }
    args.push(requested);
    let Some(effective) = repo.git_opt(&args) else {
        return explicit_destination(repo, requested);
    };
    let read_urls = |field| {
        repo.git_opt(&[
            "config",
            "--get-all",
            &format!("remote.{requested}.{field}"),
        ])
    };
    let original = if push {
        read_urls("pushurl").or_else(|| read_urls("url"))
    } else {
        read_urls("url")
    }
    .context("Git transport remote changed while reading its URLs")?;
    let mut original: Vec<_> = original.lines().map(str::to_string).collect();
    let mut effective: Vec<_> = effective.lines().map(str::to_string).collect();
    if !push {
        original.truncate(1);
        effective.truncate(1);
    }
    anyhow::ensure!(
        !original.is_empty() && original.len() == effective.len(),
        "Git transport remote changed while reading its URLs"
    );
    Ok(original.into_iter().zip(effective).collect())
}

/// The result of one git subprocess.
///
/// Carries stderr and not just the exit code: git reports every **server-side** rejection with
/// exit code 128, and the reason is only in stderr. The reason decides what happens next — "the
/// remote has moved ahead" needs a fetch, "the content was rejected by a gate" needs the content
/// changed, and the two have nothing to do with each other. A caller that cannot see stderr can
/// only collapse every failure into one sentence — a 422 arriving as "the remote has moved ahead
/// / an authentication problem".
#[derive(Debug)]
pub struct Outcome {
    pub code: i32,
    pub stderr: String,
}

impl Outcome {
    pub fn ok(&self) -> bool {
        self.code == 0
    }

    /// The HTTP status that appears in stderr (git prints it verbatim).
    ///
    /// This is the only server-side semantics a client can get: git does not surface the
    /// response body (`remote-curl` sets `CURLOPT_FAILONERROR`, and curl disconnects the moment
    /// it sees a 4xx).
    pub fn http_status(&self) -> Option<u16> {
        let re = regex::Regex::new(r"\b(?:HTTP|error:)\s*(4\d\d|5\d\d)\b").ok()?;
        re.captures(&self.stderr)
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse().ok())
    }

    /// The kind the Hub named its refusal by. The Hub frames a refusal a client acts on as a fatal
    /// packet, which git prints as `HTTP <status> <kind>: <message>`; a refusal answered as a bare
    /// HTTP error, and every local failure, carries no kind.
    pub fn refusal_kind(&self) -> Option<&str> {
        let re = regex::Regex::new(r"\bHTTP [45]\d\d ([a-z][a-z0-9_]*):").ok()?;
        re.captures(&self.stderr)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
    }

    /// The Hub's refusal as git printed it, `HTTP <status> <kind>: <message>`, without git's own
    /// prefix. Git follows it with "failed to push some refs", which says nothing of why.
    pub fn refusal(&self) -> Option<&str> {
        let re = regex::Regex::new(r"\bHTTP [45]\d\d [a-z][a-z0-9_]*: [^\r\n]*").ok()?;
        re.find(&self.stderr).map(|m| m.as_str().trim_end())
    }

    /// Whether the Hub would refuse the same push again: it judged the push and turned it down
    /// for what it carries or for this agit, not because the repository moved meanwhile or its
    /// receipt no longer held, which a new push previews again.
    pub fn refused_for_good(&self) -> bool {
        self.refused_before_refs_moved()
            && !matches!(
                self.refusal_kind(),
                Some("publication_refs_moved" | "publication_receipt_invalid" | REPOSITORY_BUSY)
            )
    }

    /// Why the Hub refused this push's publication receipt for itself, as the one word it sends:
    /// `expired`, `binding`, `policy`, `snapshot` or `unavailable`. `None` when it refused no
    /// receipt.
    pub fn receipt_refusal(&self) -> Option<&str> {
        if self.refusal_kind() != Some("publication_receipt_invalid") {
            return None;
        }
        let re = regex::Regex::new(r"\bHTTP 409 publication_receipt_invalid: ([a-z_]+)").ok()?;
        Some(re.captures(&self.stderr)?.get(1)?.as_str())
    }

    /// Whether a new preview of the same publication can pass where this push was refused: the
    /// repository's refs moved, its receipt had expired when the push arrived, or the
    /// repository's visibility or publication settings changed, which a new preview asks about
    /// again.
    pub fn previews_again(&self) -> bool {
        self.refusal_kind() == Some("publication_refs_moved")
            || matches!(self.receipt_refusal(), Some("expired" | "binding"))
    }

    /// Whether the Hub turned this push down while judging it, before its ref transaction, so no
    /// ref moved. The Hub raises these kinds only then. A result after the transaction is a
    /// conflict, an unavailable service or an internal error, and while the Hub reports progress
    /// it frames those with their kind too, so a named refusal alone does not say nothing moved.
    pub fn refused_before_refs_moved(&self) -> bool {
        matches!(
            self.refusal_kind(),
            Some(
                "provenance_rejected"
                    | "quota_exceeded"
                    | "agentgit_upgrade_required"
                    | "publication_refs_moved"
                    | "publication_receipt_invalid"
                    | REPOSITORY_BUSY
            )
        )
    }

    /// Whether the Hub refused this push because a ref it sets would serve a session withdrawn
    /// there: built on, or merged with, that session's history. The refusal stands until the
    /// session is restored on the Hub.
    pub fn builds_on_withdrawn(&self) -> bool {
        self.refusal_kind() == Some("provenance_rejected")
            && self
                .stderr
                .contains("this push puts a withdrawn session on a branch")
    }

    /// The most event entries the Hub reads in one session snapshot, when it refused this push
    /// because a snapshot holds more. A session keeps its events as it goes on, so its later
    /// snapshots meet the same refusal until its events shrink or the Hub raises the limit.
    pub fn event_entry_limit(&self) -> Option<u64> {
        if self.refusal_kind() != Some("provenance_rejected") {
            return None;
        }
        let re = regex::Regex::new(
            r"reserved event topology exceeds the per-push limit of (\d+) entries",
        )
        .ok()?;
        re.captures(&self.stderr)?.get(1)?.as_str().parse().ok()
    }
}

/// Run a git command that needs authentication.
///
/// The current Hub scopes credentials; a supervised process also constrains the remote ID.
pub fn run(repo: &Repo, args: &[&str]) -> Result<Outcome> {
    let hub = crate::infra::config::hub_url();
    let expected = super::identity::expected_for_transport(repo, &hub)?;
    let fetches = fetches(args);
    let args = without_maintenance(args);
    let transport = TransportIdentity::for_hub(
        Some(repo.root()),
        &args,
        &hub,
        expected.as_ref().map(|identity| identity.agent_id.as_str()),
    )?;
    let outcome = run_transport(Some(repo.root()), &args, &transport)?;
    if fetches && outcome.ok() {
        crate::domain::privacy_git::schedule_compaction(repo.root());
    }
    Ok(outcome)
}

/// Keep the target selected for this operation fixed across branch and tag requests.
pub fn run_for_remote(
    repo: &Repo,
    args: &[&str],
    identity: &super::identity::RemoteIdentity,
) -> Result<Outcome> {
    super::identity::verify_transport_target(repo, identity)?;
    run_for_identity(Some(repo.root()), args, identity)
}

/// An explicitly selected branch cannot fall back to a stale local ref after scoped refusal.
pub(crate) fn fetch_branch(
    repo: &Repo,
    identity: &super::identity::RemoteIdentity,
    branch: &str,
) -> Result<Option<Outcome>> {
    super::identity::verify_transport_target(repo, identity)?;
    let mut transport = TransportIdentity::new(Some(repo.root()), &["fetch", "origin"], identity)?;
    if !transport.select_branch(branch)? {
        return Ok(None);
    }
    let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    let fetch = ["fetch", "--no-tags", "--no-prune", "origin", &refspec];
    let args = without_maintenance(&fetch);
    let outcome = run_transport(Some(repo.root()), &args, &transport)?;
    if outcome.ok() {
        crate::domain::privacy_git::schedule_compaction(repo.root());
    }
    Ok(Some(outcome))
}

pub(crate) struct VersionTransfer {
    pub outcome: Outcome,
    pub commit: Option<String>,
}

pub(crate) fn fetch_version(
    repo: &Repo,
    identity: &super::identity::RemoteIdentity,
    version: &str,
) -> Result<Option<VersionTransfer>> {
    super::identity::verify_transport_target(repo, identity)?;
    let mut transport = TransportIdentity::new(Some(repo.root()), &["fetch", "origin"], identity)?;
    if !transport.select_version(version)? {
        return Ok(None);
    }
    let selection = transport
        .fetch_scope
        .as_ref()
        .expect("selected version scope");
    let refspec = selection.refspec();
    let fetch = ["fetch", "--no-tags", "--no-prune", "origin", &refspec];
    let args = without_maintenance(&fetch);
    let outcome = run_transport(Some(repo.root()), &args, &transport)?;
    let commit = if outcome.ok() {
        let commit = selection.verify_version(repo)?;
        crate::domain::privacy_git::schedule_compaction(repo.root());
        Some(commit)
    } else {
        None
    };
    Ok(Some(VersionTransfer { outcome, commit }))
}

/// [`run_for_remote`] for a read that must finish within `timeout`, taking its stdout, with why
/// it did not in a fixed sentence that names no secret: the same causes a branch-list read
/// reports.
pub fn capture_for_remote(
    repo: &Repo,
    args: &[&str],
    identity: &super::identity::RemoteIdentity,
    timeout: std::time::Duration,
) -> std::result::Result<String, AdvertisementUnread> {
    let setup = |_| AdvertisementUnread::refused("the Git transport could not be prepared");
    super::identity::verify_transport_target(repo, identity).map_err(setup)?;
    let fetches = fetches(args);
    let args = without_maintenance(args);
    let transport = TransportIdentity::new(Some(repo.root()), &args, identity).map_err(setup)?;
    let read = ref_read::capture_within(repo.root(), &args, Some(&transport), timeout)
        .map_err(|failure| AdvertisementUnread::from_read(failure, timeout))?;
    if fetches {
        crate::domain::privacy_git::schedule_compaction(repo.root());
    }
    Ok(read)
}

/// Explicit acceptance belongs only to this push and its validated immutable destination.
pub fn push_for_remote(
    repo: &Repo,
    args: &[&str],
    identity: &super::identity::RemoteIdentity,
    accept_secret_findings: bool,
) -> Result<Outcome> {
    anyhow::ensure!(
        args.first() == Some(&"push"),
        "secret acceptance requires a Git push"
    );
    super::identity::verify_transport_target(repo, identity)?;
    let mut transport = TransportIdentity::new(Some(repo.root()), args, identity)?;
    transport.accept_secret_findings = accept_secret_findings;
    run_transport(Some(repo.root()), args, &transport)
}

fn run_for_identity(
    dir: Option<&Path>,
    args: &[&str],
    identity: &super::identity::RemoteIdentity,
) -> Result<Outcome> {
    let fetches = fetches(args);
    let args = without_maintenance(args);
    let transport = TransportIdentity::new(dir, &args, identity)?;
    let outcome = run_transport(dir, &args, &transport)?;
    if fetches
        && outcome.ok()
        && let Some(dir) = dir
    {
        crate::domain::privacy_git::schedule_compaction(dir);
    }
    Ok(outcome)
}

pub(crate) fn refetch_objects(repo: &Repo, owner: &str, name: &str) -> Result<()> {
    let dir = Some(repo.root());
    let client = super::Client::from_env();
    let identity = super::identity::resolve_transport_target(repo, &client, owner, name)?;
    let fetch = TagFetch::prepare(
        repo,
        &[
            "fetch",
            "--refetch",
            "--no-recurse-submodules",
            "--prune",
            "origin",
            "--tags",
        ],
    );
    let mut args = without_maintenance(&fetch.args());
    let transport = TransportIdentity::with_client(
        dir,
        &args,
        &identity.hub,
        Some(&identity.agent_id),
        || client,
    )?;
    let idle = format!(
        "http.lowSpeedTime={}",
        super::transport::IDLE_TIMEOUT.as_secs()
    );
    if let [url] = transport.urls.as_slice() {
        for (key, setting) in [
            ("http.lowSpeedLimit", "http.lowSpeedLimit=1"),
            ("http.lowSpeedTime", idle.as_str()),
        ] {
            if repo
                .git_opt(&["config", "--get-urlmatch", key, url])
                .is_none()
            {
                args.splice(0..0, ["-c", setting]);
            }
        }
    }
    let mut outcome = run_transport(dir, &args, &transport)?;
    if !outcome.ok()
        && let [url] = transport.urls.as_slice()
        && !looks_like_auth_failure(&outcome.stderr)
        && outcome.stderr.lines().any(|line| {
            line.strip_prefix("error: RPC failed; ")
                .is_some_and(|rpc| rpc.starts_with("curl 92 HTTP/2 "))
        })
        && outcome.http_status().is_none()
    {
        crate::ui::warning(
            "the HTTP/2 stream failed; retrying the repair fetch once over HTTP/1.1",
        );
        let protocol = format!("http.{url}.version=HTTP/1.1");
        let retry = [&["-c", &protocol][..], &args].concat();
        outcome = run_transport(dir, &retry, &transport)?;
    }
    fetch.report();
    anyhow::ensure!(outcome.ok(), "{}", outcome.stderr.trim());
    crate::domain::privacy_git::schedule_compaction(repo.root());
    Ok(())
}

/// Whether `args` fetch into a repository: after a fetch or a pull Git runs its own maintenance,
/// which past its thresholds rewrites the whole store at once, needs its size free again on the
/// disk, and leaves a temporary pack that large when the disk fills. For every fetch agit runs,
/// through [`run`], [`run_for_identity`] or [`capture_for_remote`], it stays off for that one
/// invocation only ([`without_maintenance`]), and after a fetch that went through agit rolls up
/// the checkout's small packs itself ([`crate::domain::privacy_git::schedule_compaction`]). A
/// fetch path that skips this gets Git's whole-store repack back.
fn fetches(args: &[&str]) -> bool {
    args.iter()
        .find(|arg| matches!(**arg, "clone" | "fetch" | "push" | "pull" | "ls-remote"))
        .is_some_and(|command| matches!(*command, "fetch" | "pull"))
}

/// `args`, with Git's own maintenance turned off for this invocation when they fetch.
fn without_maintenance<'a>(args: &[&'a str]) -> Vec<&'a str> {
    if fetches(args) {
        [
            &["-c", "gc.auto=0", "-c", "maintenance.auto=false"][..],
            args,
        ]
        .concat()
    } else {
        args.to_vec()
    }
}

fn run_transport(
    dir: Option<&Path>,
    args: &[&str],
    transport: &TransportIdentity,
) -> Result<Outcome> {
    let run = execute_transport(dir, args, transport, OutputMode::Ordinary);
    if let Some(error) = run.error {
        return Err(error);
    }
    Ok(run
        .attempts
        .into_iter()
        .last()
        .expect("transport has an attempt")
        .outcome)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Ordinary,
    Captured,
}

struct ProcessOutput {
    outcome: Outcome,
    stdout: Vec<u8>,
    complete: bool,
    error: Option<String>,
}

struct TransportRun {
    attempts: Vec<ProcessOutput>,
    error: Option<anyhow::Error>,
}

fn execute_transport(
    dir: Option<&Path>,
    args: &[&str],
    transport: &TransportIdentity,
    mode: OutputMode,
) -> TransportRun {
    execute_transport_in(dir, args, transport, mode, None)
}

/// A borrowed execution controls both process setup and configuration across credential retries.
/// The transport retains account state; replacing execution never constructs another client.
fn execute_transport_in(
    dir: Option<&Path>,
    args: &[&str],
    transport: &TransportIdentity,
    mode: OutputMode,
    execution: Option<&frozen::Execution>,
) -> TransportRun {
    if args.first() == Some(&"push")
        && !args.contains(&"--dry-run")
        && let Some(client) = &transport.client
    {
        crate::domain::privacy::service::schedule_sync(client.base());
    }
    execute_transport_receipt(dir, args, transport, mode, execution, None)
}

fn execute_transport_receipt(
    dir: Option<&Path>,
    args: &[&str],
    transport: &TransportIdentity,
    mode: OutputMode,
    execution: Option<&frozen::Execution>,
    receipt: Option<&super::privacy::publication::ReceiveReceipt>,
) -> TransportRun {
    crate::telemetry::allow_uploads();
    let started = std::time::Instant::now();
    let result = execute_transport_inner(dir, args, transport, mode, execution, receipt);
    crate::telemetry::operation(
        crate::telemetry::Operation::GitTransport,
        result.error.is_none()
            && result
                .attempts
                .last()
                .is_some_and(|attempt| attempt.outcome.code == 0),
        started.elapsed(),
        None,
    );
    result
}

fn execute_transport_inner(
    dir: Option<&Path>,
    args: &[&str],
    transport: &TransportIdentity,
    mode: OutputMode,
    execution: Option<&frozen::Execution>,
    receipt: Option<&super::privacy::publication::ReceiveReceipt>,
) -> TransportRun {
    let execution = execution.or(transport.execution.as_ref());
    let mut run = TransportRun {
        attempts: Vec::new(),
        error: None,
    };
    if transport
        .client
        .as_ref()
        .is_some_and(super::Client::access_expired)
        && let Err(error) = transport.refresh()
    {
        run.error = Some(error);
        return run;
    }

    for retry in [false, true] {
        match spawn(dir, args, transport, mode, execution, receipt) {
            Ok(attempt) => {
                let refresh = !retry
                    && attempt.outcome.code != 0
                    && looks_like_auth_failure(&attempt.outcome.stderr);
                run.attempts.push(attempt);
                if !refresh {
                    break;
                }
                match transport.refresh() {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        run.error = Some(error);
                        break;
                    }
                }
            }
            Err(error) => {
                run.error = Some(error);
                break;
            }
        }
    }
    run
}

/// Advertised branches and unpeeled tags from an identity-fenced remote probe.
#[derive(Clone, Default)]
pub struct RemoteRefs {
    pub heads: Vec<String>,
    pub tags: std::collections::BTreeMap<String, String>,
    /// The complete advertised branch and tag namespace is needed when a publication
    /// decides whether its generated refs already exist remotely.
    pub refs: std::collections::BTreeMap<String, String>,
}

/// An unavailable or malformed advertisement is unknown and cannot justify skipping content.
/// Branch tips bound incremental traversal; exact tag objects identify already published tags.
pub fn ls_remote_refs(dir: &Path, url: &str, include_tags: bool) -> Option<RemoteRefs> {
    let repo = Repo::at(dir);
    let identity =
        super::identity::require_current_expected(&repo, &crate::infra::config::hub_url()).ok()?;
    require_transport_url(url, &identity).ok()?;
    let out = capture(dir, &remote_ref_args(url, include_tags), Some(&identity))?;
    parse_remote_refs(&out)
}

fn remote_ref_args(url: &str, include_tags: bool) -> Vec<&str> {
    let mut args = vec!["ls-remote", "--refs", "--heads"];
    if include_tags {
        args.push("--tags");
    }
    args.push(url);
    args
}

fn parse_remote_refs(out: &str) -> Option<RemoteRefs> {
    let mut refs = RemoteRefs::default();
    for line in out.lines() {
        let (oid, name) = line.split_once('\t')?;
        if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        if name.starts_with("refs/heads/") {
            refs.heads.push(oid.to_string());
        } else if name.starts_with("refs/tags/") && !name.ends_with("^{}") {
            if refs
                .tags
                .insert(name.to_string(), oid.to_string())
                .is_some()
            {
                return None;
            }
        } else {
            return None;
        }
        if refs
            .refs
            .insert(name.to_string(), oid.to_string())
            .is_some()
        {
            return None;
        }
    }
    Some(refs)
}

/// How long one read-only probe waits at most.
///
/// This cap is required, not a tuning knob. `GIT_TERMINAL_PROMPT=0` blocks an **interactive**
/// hang; it does not block a network one: when an address is blackholed, TCP connect waits for
/// the kernel's connection timeout, observed at **75 seconds**. And what calls this is
/// `agit scan` / `agit push --dry-run` — a local operation in the user's eyes, and a standalone
/// entry point in CI. Letting one local scan stall that long because the hub is unreachable is the
/// cost most easily overlooked when introducing this network round trip.
///
/// The direction of a timeout is safe: a failed probe → `Destination::Unknown` → **a full scan**.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Initial inactivity budget for a publication's HTTP branch list.
pub const PUBLICATION_REF_READ: std::time::Duration = std::time::Duration::from_secs(60);

/// Run a git command that needs authentication and **take its stdout**. Any failure is `None`.
///
/// Separate from [`run`] because that one leaves stdout to the user (push's progress), while
/// here stdout is the answer itself. A 401 is likewise retried once; the reason is in the module
/// header.
///
/// Carries [`PROBE_TIMEOUT`]: a timeout counts as a failure, and the caller takes the "no
/// answer" path from it.
///
/// # The side waiting out the timeout **cannot** be the only side doing anything
///
/// `try_wait` only asks "has it exited"; it does not read the pipes. stdout and stderr are both
/// pipes, holding on the order of 64 KiB: with nobody draining them during the loop, git fills
/// one, blocks forever in `write()` and **never exits**, so `try_wait` answers `Ok(None)`
/// forever and the timeout is what finally cuts it down.
///
/// This is not rare. The output of `ls-remote --heads` grows linearly with the branch count, and
/// in this product every session line is one `refs/heads/*` ([`ls_remote_refs`]'s own doc is
/// discussing "a repo of a thousand turns has a thousand refs") — observed: 1201 branches →
/// 106 950 bytes → every probe stalls out [`PROBE_TIMEOUT`].
///
/// And once it stalls, more than this one probe is broken: the `Destination::Advertised` path is
/// dead in a repo like that, the scan surface falls back to full forever, so a repo with **not a
/// single secret** — long history and many branches, nothing else — first stalls out
/// [`PROBE_TIMEOUT`] and is then stopped by the full-surface budget, leaving the user no way
/// forward.
///
/// So each pipe gets its own reader thread ([`spawn`] in this file already forwards stderr the
/// same way), and the main thread only waits for exit and kills at the deadline, never blocking
/// on a pipe even once.
///
/// # The timeout path does **not** join
///
/// Git starts helper processes (`git-remote-https` when `ls-remote` goes over https), and a
/// helper **inherits** both pipe write ends. Killing git does not kill the helper: while the
/// helper is still stuck in connect the write ends stay open, the reader threads never see EOF,
/// and a join pins the main thread back onto a pipe — exactly the thing being eliminated here,
/// only somewhere else. So after a timeout the handles are dropped: the answer is not wanted any
/// more, and each thread finishes on its own when the write end closes (nothing leaks, no zombie
/// is left — the helper is git's child, not ours).
fn capture(
    dir: &Path,
    args: &[&str],
    identity: Option<&super::identity::RemoteIdentity>,
) -> Option<String> {
    let transport = identity
        .map(|identity| TransportIdentity::new(Some(dir), args, identity))
        .transpose()
        .ok()?;
    capture_transport(dir, args, transport.as_ref())
}

fn capture_transport(
    dir: &Path,
    args: &[&str],
    transport: Option<&TransportIdentity>,
) -> Option<String> {
    ref_read::capture(dir, args, transport).ok()
}

/// Start a thread that **drains** this pipe, and hand the whole byte run back over a channel.
///
/// Returns a [`Receiver`](std::sync::mpsc::Receiver) rather than a `JoinHandle` so the caller
/// can **give up waiting**: `join` has only the blocking form, and the timeout path must be able
/// to leave without waiting (the reason is in [`capture`]). Dropping the `Receiver` still lets
/// the thread finish — a failed `send` only ends it.
fn drain(mut pipe: impl Read + Send + 'static) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        // A read error is handled the same as end of input, "that is all there is": the verdict
        // itself is on the exit-code side.
        let _ = pipe.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    rx
}

fn checked_transport_path(url: &str) -> Result<()> {
    let rest = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or_default();
    let path = rest
        .split_once('/')
        .map(|(_, path)| path)
        .unwrap_or_default();
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = bytes.next().and_then(|byte| char::from(byte).to_digit(16));
            let low = bytes.next().and_then(|byte| char::from(byte).to_digit(16));
            let (Some(high), Some(low)) = (high, low) else {
                anyhow::bail!("the Git destination has an invalid encoded path");
            };
            let byte = (high * 16 + low) as u8;
            anyhow::ensure!(
                !matches!(byte, b'/' | b'\\'),
                "the Git destination contains an encoded path separator"
            );
            decoded.push(byte);
        } else {
            decoded.push(byte);
        }
    }
    anyhow::ensure!(
        !decoded.iter().any(u8::is_ascii_control)
            && !decoded
                .split(|byte| matches!(byte, b'/' | b'\\'))
                .any(|part| part == b"." || part == b".."),
        "the Git destination contains an unsafe path segment"
    );
    Ok(())
}

fn require_transport_url(
    url: &str,
    identity: &super::identity::RemoteIdentity,
) -> Result<Option<String>> {
    require_transport_hub(url, &identity.hub)
}

fn require_transport_hub(url: &str, hub: &str) -> Result<Option<String>> {
    let scheme = url.split(':').next().unwrap_or_default();
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Ok(None);
    }
    checked_transport_path(hub)?;
    checked_transport_path(url)?;
    let authority = crate::infra::hub_authority::HubAuthority::parse(hub)?;
    anyhow::ensure!(
        authority.matches(url),
        "the Git destination does not belong to the configured Hub"
    );
    let hub = super::identity::normalize_hub(hub)?;
    let destination = super::identity::normalize_hub(url)?;
    anyhow::ensure!(
        destination.starts_with(&format!("{hub}/")),
        "the Git destination does not belong to the configured Hub"
    );
    Ok(Some(destination))
}

/// Clone complete history for callers that resolve their branch only after acquisition, and pin
/// the same remote identity into the new checkout as soon as it succeeds.
pub fn clone(
    url: &str,
    dest: &Path,
    identity: &super::identity::RemoteIdentity,
) -> Result<Outcome> {
    clone_history(url, dest, identity, None, true)
}

pub(crate) fn clone_selected(
    url: &str,
    dest: &Path,
    identity: &super::identity::RemoteIdentity,
    branch: Option<&str>,
) -> Result<Outcome> {
    clone_history(url, dest, identity, branch, false)
}

fn clone_history(
    url: &str,
    dest: &Path,
    identity: &super::identity::RemoteIdentity,
    branch: Option<&str>,
    all_refs: bool,
) -> Result<Outcome> {
    require_transport_url(url, identity)?;
    prepare_clone_destination(dest)?;
    let dest_s = dest.to_string_lossy().to_string();
    let mut transport = TransportIdentity::new(None, &["clone", url, &dest_s], identity)?;
    let scoped = branch
        .map(|branch| transport.select_branch(branch))
        .transpose()?
        .unwrap_or(false);
    let mut args = vec!["clone", "--quiet"];
    if branch.is_none() && !all_refs {
        // Remote HEAD selects the default line; shallow history cannot support publication audit.
        args.extend(["--single-branch", "--no-tags"]);
    } else if scoped {
        args.extend([
            "--no-tags",
            "--branch",
            branch.expect("scoped clone selects a branch"),
        ]);
    }
    args.extend([url, &dest_s]);
    let out = run_transport(None, &args, &transport)?;
    if out.ok() {
        super::identity::pin(&Repo::at(dest), identity)?;
    }
    Ok(out)
}

pub(crate) fn clone_version(
    url: &str,
    dest: &Path,
    identity: &super::identity::RemoteIdentity,
    version: &str,
) -> Result<Option<VersionTransfer>> {
    require_transport_url(url, identity)?;
    let dest_s = dest.to_string_lossy().to_string();
    let mut transport = TransportIdentity::new(None, &["clone", url, &dest_s], identity)?;
    if !transport.select_version(version)? {
        return Ok(None);
    }
    prepare_clone_destination(dest)?;
    let selection = transport
        .fetch_scope
        .as_ref()
        .expect("selected version scope");
    let args = [
        "clone",
        "--quiet",
        if selection.is_tag() {
            "--single-branch"
        } else {
            "--no-tags"
        },
        "--branch",
        selection.clone_name(),
        url,
        &dest_s,
    ];
    let outcome = run_transport(None, &args, &transport)?;
    let commit = if outcome.ok() {
        let repo = Repo::at(dest);
        let commit = selection.verify_version(&repo)?;
        if selection.is_tag() {
            repo.git(&[
                "config",
                "--local",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ])?;
            repo.git(&["config", "--local", "remote.origin.tagOpt", "--no-tags"])?;
        }
        super::identity::pin(&repo, identity)?;
        Some(commit)
    } else {
        None
    };
    Ok(Some(VersionTransfer { outcome, commit }))
}

fn prepare_clone_destination(dest: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dest) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.is_dir()
                    && std::fs::read_dir(dest)
                        .with_context(|| format!(
                            "cannot inspect clone destination {}",
                            dest.display()
                        ))?
                        .next()
                        .transpose()?
                        .is_none(),
                "clone destination {} already exists and is not an empty directory",
                dest.display()
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("cannot inspect clone destination {}", dest.display()));
        }
    }
    if let Some(p) = dest.parent() {
        std::fs::create_dir_all(p).with_context(|| format!("cannot create {}", p.display()))?;
    }
    Ok(())
}

/// Presentation flags belong beside the known command, never beside a matching operand.
fn with_progress<'a>(args: &[&'a str], tty: bool, quiet: bool) -> Vec<&'a str> {
    let mut full: Vec<&'a str> = args.to_vec();
    // Options to Git itself (`-c name=value`) come before the subcommand.
    let mut command = 0;
    while full.get(command) == Some(&"-c") {
        command += 2;
    }
    if matches!(
        full.get(command).copied(),
        Some("fetch" | "clone" | "push" | "pull")
    ) {
        if quiet {
            full.insert(command + 1, "--quiet");
        } else if tty {
            full.insert(command + 1, "--progress");
        }
    }
    full
}

fn spawn(
    dir: Option<&Path>,
    args: &[&str],
    transport: &TransportIdentity,
    mode: OutputMode,
    execution: Option<&frozen::Execution>,
    receipt: Option<&super::privacy::publication::ReceiveReceipt>,
) -> Result<ProcessOutput> {
    let mut cmd = transport.command_in(dir, execution);
    let full = match mode {
        OutputMode::Ordinary => with_progress(
            args,
            std::io::IsTerminal::is_terminal(&std::io::stderr()),
            crate::ui::quiet(),
        ),
        OutputMode::Captured => args.to_vec(),
    };
    cmd.args(&full);
    // Give git no chance to ask for a password interactively: with no usable token it must fail
    // immediately and let us see the authentication marker, instead of hanging on input in a
    // non-interactive environment.
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    let mut environment = transport.environment_in(execution, args.first() == Some(&"lfs"))?;
    if let Some(receipt) = receipt {
        anyhow::ensure!(
            transport.urls.len() == 1 && execution.is_some(),
            "privacy receipt requires one frozen Hub transport"
        );
        let parameters = &mut environment[0].1;
        let key = format!("http.{}.extraHeader", transport.urls[0]);
        for (name, value) in receipt.headers() {
            parameters.push(" ");
            parameters.push(quote_git_parameter(&key));
            parameters.push("=");
            parameters.push(quote_git_parameter(&format!("{name}: {value}")));
        }
        execution.unwrap().validate_parameters(parameters)?;
    }
    for (k, v) in environment {
        cmd.env(k, v);
    }

    if mode == OutputMode::Captured {
        cmd.stdout(Stdio::piped());
        let child = cmd
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to run git {}", args.join(" ")))?;
        return Ok(publication_output::capture(child));
    }

    let mut child = cmd
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to run git {}", args.join(" ")))?;

    let mut captured = Vec::new();
    if let Some(mut err) = child.stderr.take() {
        // Read in byte chunks rather than by line: git's progress refreshes in place with `\r`,
        // so a line-based read waits for a newline and shows nothing of the progress until the
        // end.
        let mut chunk = [0u8; 4096];
        let mut sink = std::io::stderr();
        loop {
            match err.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let _ = sink.write_all(&chunk[..n]);
                    let _ = sink.flush();
                    captured.extend_from_slice(&chunk[..n]);
                }
            }
        }
    }

    let status = child.wait().context("failed to wait for git to exit")?;
    Ok(ProcessOutput {
        outcome: Outcome {
            code: status.code().unwrap_or(1),
            stderr: String::from_utf8_lossy(&captured).into_owned(),
        },
        stdout: Vec::new(),
        complete: true,
        error: None,
    })
}

/// Strip the credentials out of a URL.
///
/// We never write a token into a URL ourselves, but a user may have configured one by hand; and
/// terminal output ends up in CI logs.
pub fn redact_url(url: &str) -> String {
    let Some(i) = url.find("://") else {
        return url.to_string();
    };
    let (scheme, rest) = url.split_at(i + 3);
    match rest.find('@') {
        Some(at) if !rest[..at].contains('/') => format!("{scheme}***@{}", &rest[at + 1..]),
        _ => url.to_string(),
    }
}

#[cfg(test)]
mod progress_tests {
    use super::with_progress;

    /// On a tty a transfer subcommand carries `--progress`, right after the subcommand; every
    /// other case is passed through unchanged.
    #[test]
    fn progress_follows_the_transfer_subcommand_only_on_a_tty() {
        assert_eq!(
            with_progress(&["fetch", "origin", "--tags"], true, false),
            vec!["fetch", "--progress", "origin", "--tags"]
        );
        assert_eq!(
            with_progress(&["fetch", "origin"], false, false),
            vec!["fetch", "origin"]
        );
        assert_eq!(
            with_progress(&["ls-remote", "origin"], true, false),
            vec!["ls-remote", "origin"]
        );
    }

    #[test]
    fn quiet_transfers_use_native_suppression_on_terminals_and_pipes() {
        for command in ["fetch", "clone", "push", "pull"] {
            for tty in [false, true] {
                assert_eq!(
                    with_progress(&[command, "origin", "main"], tty, true),
                    vec![command, "--quiet", "origin", "main"]
                );
            }
        }
    }

    #[test]
    fn presentation_does_not_interpret_operands_or_global_option_values() {
        for args in [
            vec![],
            vec!["ls-remote", "fetch"],
            vec!["config", "fixture.value", "push"],
            vec!["-c", "fixture.value=fetch", "ls-remote", "origin"],
            vec!["-C", "push", "ls-remote", "origin"],
        ] {
            for tty in [false, true] {
                for quiet in [false, true] {
                    assert_eq!(with_progress(&args, tty, quiet), args);
                }
            }
        }
        for args in [
            vec![
                "fetch",
                "origin",
                "refs/heads/push:refs/remotes/origin/fetch",
            ],
            vec![
                "clone",
                "--quiet",
                "file:///owned/--progress/fetch",
                "/owned/push",
            ],
            vec!["fetch", "--upload-pack", "--progress", "origin"],
            vec!["push", "--", "--progress", "refs/heads/fetch"],
        ] {
            let actual = with_progress(&args, true, true);
            assert_eq!(actual[0], args[0]);
            assert_eq!(actual[1], "--quiet");
            assert_eq!(&actual[2..], &args[1..]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lfs_transport_overrides_redirects_and_custom_transfer_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let repo = Repo::init(directory.path()).unwrap();
        let url = "https://lfs.example.test/mount/alice/notes.git";
        let endpoint = format!("{url}/info/lfs");
        repo.set_remote(url).unwrap();
        repo.git(&["config", "lfs.url", "https://foreign.example.test/objects"])
            .unwrap();
        repo.git(&[
            "config",
            "remote.origin.lfspushurl",
            "https://foreign.example.test/push",
        ])
        .unwrap();
        repo.git(&["config", "lfs.standalonetransferagent", "foreign"])
            .unwrap();
        repo.git(&["config", "lfs.allowincompletepush", "true"])
            .unwrap();
        let transport = TransportIdentity::for_hub(
            Some(repo.root()),
            &["lfs", "push", "origin", "main"],
            "https://lfs.example.test/mount",
            None,
        )
        .unwrap();
        assert_eq!(transport.lfs, Some(("origin".into(), endpoint.clone())));
        let mut environment = transport_env_after(None, None, None, &transport.urls, false);
        constrain_lfs_environment(&mut environment, "origin", &endpoint);
        for (key, expected) in [
            ("lfs.url", endpoint.as_str()),
            ("lfs.pushurl", endpoint.as_str()),
            ("remote.origin.lfspushurl", endpoint.as_str()),
            ("lfs.standalonetransferagent", ""),
            ("lfs.basictransfersonly", "true"),
            ("lfs.remote.searchall", "false"),
            ("lfs.allowincompletepush", "false"),
            ("lfs.transfer.enablehrefrewrite", "false"),
        ] {
            let output = Command::new("git")
                .current_dir(repo.root())
                .args(["config", "--get", key])
                .envs(environment.iter().cloned())
                .output()
                .unwrap();
            assert!(output.status.success());
            assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
        }
        repo.git(&["config", "--add", "remote.origin.pushurl", url])
            .unwrap();
        repo.git(&[
            "config",
            "--add",
            "remote.origin.pushurl",
            "https://foreign.example.test/notes.git",
        ])
        .unwrap();
        assert!(
            TransportIdentity::for_hub(
                Some(repo.root()),
                &["lfs", "push", "origin", "main"],
                "https://lfs.example.test/mount",
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn transport_guards_follow_prepared_execution_parameters() {
        let inherited = OsStr::new("'fixture.keep'='unchanged' 'http.extraHeader'='inherited'");
        let environment = transport_env_after(
            Some(inherited),
            Some("synthetic-token"),
            Some("00000000-0000-0000-0000-000000000001"),
            &["https://hub.example.test/alice/notes.git".into()],
            false,
        );
        assert_eq!(environment.len(), 1);
        assert_eq!(environment[0].0, "GIT_CONFIG_PARAMETERS");
        assert!(
            environment[0]
                .1
                .as_encoded_bytes()
                .starts_with(inherited.as_encoded_bytes())
        );
        assert!(
            environment[0].1.to_str().unwrap().ends_with(
                "'http.https://hub.example.test/alice/notes.git.followRedirects'='false'"
            )
        );
    }

    #[test]
    fn scan_probe_omits_tags_without_changing_advertised_branch_tips() {
        let work = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(work.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.test")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.test")
                .output()
                .unwrap();
            assert!(output.status.success(), "local Git fixture must succeed");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "--allow-empty", "--no-gpg-sign", "-m", "base"]);
        let head = git(&["rev-parse", "HEAD"]);
        git(&[
            "-c",
            "tag.gpgSign=false",
            "tag",
            "-a",
            "release",
            "-m",
            "release",
        ]);
        let tag = git(&["rev-parse", "refs/tags/release"]);
        let url = work.path().to_str().unwrap();
        let scan = parse_remote_refs(&git(&remote_ref_args(url, false))).unwrap();
        let push = parse_remote_refs(&git(&remote_ref_args(url, true))).unwrap();
        assert_eq!(scan.heads, [head]);
        assert_eq!(scan.heads, push.heads);
        assert!(scan.tags.is_empty());
        assert_eq!(push.tags.get("refs/tags/release"), Some(&tag));
    }

    #[test]
    fn explicit_transport_urls_preserve_the_pinned_hub_route() {
        let identity = super::super::identity::RemoteIdentity::new(
            "https://hub.example.test:8177/AgentGit",
            "00000000-0000-0000-0000-000000000001",
        )
        .unwrap();
        assert!(
            require_transport_url(
                "HTTPS://HUB.EXAMPLE.TEST:8177/AgentGit/alice/notes.git",
                &identity
            )
            .is_ok()
        );
        for url in [
            "https://other.example.test:8177/AgentGit/alice/notes.git",
            "https://hub.example.test:8178/AgentGit/alice/notes.git",
            "https://hub.example.test/AgentGit/alice/notes.git",
            "http://hub.example.test:8177/AgentGit/alice/notes.git",
            "https://hub.example.test:8177/agentgit/alice/notes.git",
            "https://hub.example.test:8177/AgentGitElsewhere/alice/notes.git",
            "https://hub.example.test:8177/alice/notes.git",
            "https://user:secret@hub.example.test:8177/AgentGit/alice/notes.git",
            "https://hub.example.test:8177/AgentGit/alice/notes.git?private",
            "https://hub.example.test:8177/AgentGit/alice/notes.git#private",
            "https://hub.example.test:8177/AgentGit/../alice/notes.git",
            "https://hub.example.test:8177/AgentGit/./alice/notes.git",
            "https://hub.example.test:8177/AgentGit/%2e%2E/alice/notes.git",
            "https://hub.example.test:8177/AgentGit/.%2e/alice/notes.git",
            "https://hub.example.test:8177/AgentGit/%2e./alice/notes.git",
            "https://hub.example.test:8177/AgentGit/%2e%2e%2falice/notes.git",
            "https://hub.example.test:8177/AgentGit/alice%2fnotes.git",
            "https://hub.example.test:8177/AgentGit/%2f..%2falice/notes.git",
            "https://hub.example.test:8177/AgentGit/%5c..%5calice/notes.git",
            "https://hub.example.test:8177/AgentGit/%00/alice/notes.git",
            "https://hub.example.test:8177/AgentGit/%invalid/alice/notes.git",
        ] {
            assert!(require_transport_url(url, &identity).is_err());
        }
        let temporary = tempfile::tempdir().unwrap();
        let destination = temporary.path().join("missing/clone");
        assert!(
            clone(
                "https://other.example.test/alice/notes.git",
                &destination,
                &identity
            )
            .is_err()
        );
        assert!(!destination.parent().unwrap().exists());
    }

    #[test]
    fn advertised_tags_keep_their_exact_objects_separate_from_branch_tips() {
        let commit = "a".repeat(40);
        let tag = "b".repeat(40);
        let refs = parse_remote_refs(&format!(
            "{commit}\trefs/heads/main\n{tag}\trefs/tags/release\n"
        ))
        .unwrap();
        assert_eq!(refs.heads, [commit]);
        assert_eq!(refs.tags.get("refs/tags/release"), Some(&tag));
        assert!(parse_remote_refs("").unwrap().tags.is_empty());
        for malformed in [
            "bad\trefs/tags/release\n".to_string(),
            format!("{tag}\trefs/tags/release^{{}}\n"),
            format!("{tag}\trefs/tags/release\n{tag}\trefs/tags/release\n"),
        ] {
            assert!(parse_remote_refs(&malformed).is_none());
        }
    }

    #[test]
    fn token_never_appears_in_a_url_or_argv() {
        // The whole reason this module exists: the token lives only in an environment variable.
        let e = transport_env_after(
            None,
            Some("s3cret"),
            Some("00000000-0000-0000-0000-000000000001"),
            &["https://hub.example.test/alice/notes.git".into()],
            false,
        );
        assert!(
            e.iter().all(|(k, _)| k.starts_with("GIT_CONFIG_")),
            "only GIT_CONFIG_* entries are produced"
        );
        // Authentication does not change the URL.
        assert_eq!(
            redact_url("https://hub.corp.com/alice/photo.git"),
            "https://hub.corp.com/alice/photo.git"
        );
    }

    #[test]
    fn auth_markers_cover_the_shapes_git_actually_prints() {
        for line in [
            "fatal: unable to access 'http://h/a.git/': The requested URL returned error: 403",
            "remote: HTTP 401 Unauthorized",
            "fatal: Authentication failed for 'http://h/a.git/'",
            "batch response: Authentication required: Authorization error: http://h/a.git/info/lfs/objects/batch",
            "fatal: could not read Username for 'http://h': terminal prompts disabled",
            "fatal: unable to get password from user",
        ] {
            assert!(
                looks_like_auth_failure(line),
                "must read as an auth failure: {line}"
            );
        }
        // A non-fast-forward is not an authentication problem — misreading it wastes a refresh.
        for line in [
            "! [rejected] main -> main (fetch first)",
            "fatal: repository 'http://h/a.git/' not found",
            "error: failed to push some refs",
        ] {
            assert!(
                !looks_like_auth_failure(line),
                "must not read as an auth failure: {line}"
            );
        }
    }

    fn outcome(stderr: &str) -> Outcome {
        Outcome {
            code: 128,
            stderr: stderr.into(),
        }
    }

    /// The status code is the only server-side semantics a client gets; it must be recovered
    /// from git's own words.
    #[test]
    fn http_status_is_recovered_from_git_stderr() {
        // This is the line `agit push` actually runs into.
        assert_eq!(
            outcome("error: RPC failed; HTTP 422 curl 22 The requested URL returned error: 422")
                .http_status(),
            Some(422)
        );
        assert_eq!(
            outcome("remote: HTTP 401 Unauthorized").http_status(),
            Some(401)
        );
        assert_eq!(
            outcome(
                "fatal: unable to access 'http://h/a.git/': The requested URL returned error: 403"
            )
            .http_status(),
            Some(403)
        );
        // A purely local failure has no status code, and none is invented out of nowhere.
        assert_eq!(
            outcome("! [rejected] main -> main (fetch first)").http_status(),
            None
        );
        // A 2xx is not a failure reason; only 4xx/5xx count.
        assert_eq!(outcome("HTTP 200 OK").http_status(), None);
    }

    /// The Hub's refusal kind is read from the line git prints for a framed refusal, as the Hub
    /// sends it (AgentGit-backend gitsync `printable_refusal`); a bare status names no kind. A
    /// reader that matched the message text, or took curl's words after a bare status for a kind,
    /// would retry on refusals that no new preview cures.
    #[test]
    fn the_hubs_refusal_kind_is_read_from_its_framed_line() {
        let moved = outcome(
            "fatal: remote error: HTTP 409 publication_refs_moved: the repository changed after this publication was previewed; preview it again",
        );
        assert_eq!(moved.refusal_kind(), Some("publication_refs_moved"));
        assert_eq!(moved.http_status(), Some(409));
        assert_eq!(
            outcome("error: RPC failed; HTTP 409 curl 22 The requested URL returned error: 409")
                .refusal_kind(),
            None
        );
        assert_eq!(
            outcome("! [rejected] main -> main (fetch first)").refusal_kind(),
            None
        );
    }

    /// Git ends a refused push with "failed to push some refs", which says nothing of why; the
    /// Hub's line before it does. This stderr is what a Sim run printed for an encrypted push. A
    /// receipt refused for itself is read by its word: taken for a refusal for good, a push would
    /// stop where a new preview passes; taken for one worth a new preview whatever the word, it
    /// would preview the same publication again for a change no new preview undoes.
    #[test]
    fn the_hubs_refusal_is_read_whole_and_told_apart_from_a_moved_repository() {
        let refused = outcome(
            "fatal: remote error: HTTP 422 provenance_rejected: privacy public session contains an unsupported message block\nfatal: the remote end hung up unexpectedly\nerror: failed to push some refs to 'http://h/a/proj.git'\n",
        );
        assert_eq!(
            refused.refusal(),
            Some(
                "HTTP 422 provenance_rejected: privacy public session contains an unsupported message block"
            )
        );
        assert!(refused.refused_for_good());
        // A repository that moved meanwhile takes a new preview, not a change to the content.
        let moved = outcome(
            "fatal: remote error: HTTP 409 publication_refs_moved: the repository changed after this publication was previewed; preview it again",
        );
        assert!(moved.refusal().is_some());
        assert!(!moved.refused_for_good());
        assert!(moved.previews_again());
        // A receipt refused for itself names why in one word. It is no refusal for good, since
        // any new push previews again; only an expired receipt or changed settings are worth a
        // new preview of the same publication within this push.
        for (category, again) in [
            ("expired", true),
            ("binding", true),
            ("policy", false),
            ("snapshot", false),
            ("unavailable", false),
        ] {
            let receipt = outcome(&format!(
                "fatal: remote error: HTTP 409 publication_receipt_invalid: {category}\nfatal: the remote end hung up unexpectedly\n"
            ));
            assert_eq!(receipt.receipt_refusal(), Some(category));
            assert!(receipt.refused_before_refs_moved(), "{category}");
            assert!(!receipt.refused_for_good(), "{category}");
            assert_eq!(receipt.previews_again(), again, "{category}");
        }
        assert_eq!(refused.receipt_refusal(), None);
        assert!(!refused.previews_again());
        // Another write held the repository for the whole wait: turned down before any ref
        // moved, and the same push goes through once that write is done.
        let busy = outcome(
            "fatal: remote error: HTTP 503 repository_busy: another write to this repository is still in progress; nothing was changed. Retry the push.\nfatal: the remote end hung up unexpectedly\n",
        );
        assert_eq!(busy.refusal_kind(), Some(REPOSITORY_BUSY));
        assert!(busy.refused_before_refs_moved());
        assert!(!busy.refused_for_good());
        assert!(!busy.previews_again());
        // A result after the ref transaction may have moved refs; it is not a refusal to rerun.
        assert!(
            !outcome("fatal: remote error: HTTP 503 service_unavailable: try later")
                .refused_for_good()
        );
        let bare =
            outcome("error: RPC failed; HTTP 422 curl 22 The requested URL returned error: 422");
        assert_eq!(bare.refusal(), None);
        assert!(!bare.refused_for_good());
    }

    #[test]
    fn redact_hides_manually_configured_credentials() {
        assert_eq!(
            redact_url("https://user:tok@h/a.git"),
            "https://***@h/a.git"
        );
        assert_eq!(redact_url("http://h/a.git"), "http://h/a.git");
        // An `@` inside the path is not a credential separator.
        assert_eq!(redact_url("http://h/a/b@c.git"), "http://h/a/b@c.git");
        assert_eq!(
            redact_url("git@github.com:o/r.git"),
            "git@github.com:o/r.git"
        );
    }
}

#[cfg(test)]
mod probe_timeout_tests {
    use super::*;

    fn head_oids(out: &str) -> Vec<String> {
        out.lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter(|oid| !oid.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// A read-only probe must be bounded.
    ///
    /// `GIT_TERMINAL_PROMPT=0` blocks an interactive hang, not a network one: when an address is
    /// blackholed, TCP connect waits for the kernel's connection timeout, observed at
    /// **75 seconds**. And what calls this is `agit scan` / `agit push --dry-run` — a local
    /// operation in the user's eyes.
    ///
    /// This pins "bounded", not a particular number of seconds: the assertion sits far below the
    /// kernel's own timeout and still leaves enough margin not to go flaky on a slow machine.
    #[test]
    fn a_blackholed_remote_does_not_hang_the_probe() {
        let d = tempfile::tempdir().unwrap();
        let out = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(d.path())
            .output()
            .unwrap();
        assert!(out.status.success());

        let t0 = std::time::Instant::now();
        // 10.255.255.1 is not routable: connect waits until our cap cuts it off.
        let got = capture(
            d.path(),
            &["ls-remote", "--heads", "https://10.255.255.1/blackhole.git"],
            None,
        );
        let took = t0.elapsed();

        assert!(
            got.is_none(),
            "no answer is \"unknown\", not \"nothing there\""
        );
        assert!(
            took < PROBE_TIMEOUT * 3,
            "an unbounded probe waits out the kernel timeout: took {took:?}, cap {PROBE_TIMEOUT:?}"
        );
    }

    /// A publication's branch-list read that runs out of its time is said as such and counts as a
    /// network failure, so a background retry keeps trying; a read the Hub refused is not one. A
    /// read that folded every failure into one sentence would show a slow Hub as broken history,
    /// and one that made every failure final would stop uploads after one slow moment.
    #[test]
    fn a_branch_list_that_does_not_answer_in_time_is_retried_and_named_as_such() {
        // Accepts the connection and never answers, as a Hub too slow to send its list does.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/alice/app.git", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let held = listener.accept();
            std::thread::sleep(std::time::Duration::from_secs(30));
            drop(held);
        });
        let dir = tempfile::tempdir().unwrap();
        let timeout = std::time::Duration::from_secs(1);
        let failure =
            ref_read::capture_within(dir.path(), &["ls-remote", "--heads", &url], None, timeout)
                .unwrap_err();
        assert!(failure.timed_out && failure.transient, "{failure}");
        let slow = crate::commands::push::branch_list_unread(
            "alice/app",
            AdvertisementUnread::from_read(failure, timeout),
        );
        assert_eq!(
            format!("{slow:#}"),
            "remote request failed: cannot read the Hub's branch list for alice/app: it did not answer within 1 s"
        );
        assert_eq!(
            crate::commands::terminal_error_code(&slow, crate::ExitCode::Failure),
            crate::ExitCode::Network
        );

        let refused = crate::commands::push::branch_list_unread(
            "alice/app",
            AdvertisementUnread::refused("Git destination rejected authentication"),
        );
        assert_eq!(
            crate::commands::terminal_error_code(&refused, crate::ExitCode::Failure),
            crate::ExitCode::Failure
        );
    }

    /// Enough branches to fill the pipe, and the probe still has to come back with the
    /// **complete** answer.
    ///
    /// # This is not an extreme shape
    ///
    /// Every session line is one `refs/heads/*`, so "a repo of a thousand turns has a thousand
    /// refs" is the normal case for this product ([`ls_remote_refs`]'s own doc discusses it).
    /// The advertisement for 1200 branches is about 107 KB while a pipe holds on the order of
    /// 64 KiB — **enough of them and it fills every time**.
    ///
    /// # What it pins is "somebody is draining the pipe"
    ///
    /// With only `try_wait` in the timeout loop and nobody reading the pipes, git fills one,
    /// blocks forever in `write()` and never exits, `try_wait` answers `Ok(None)` forever, and
    /// the timeout cuts it down — the probe degrades to
    /// [`Destination::Unknown`](crate::domain::secrets::Destination), the scan surface goes back
    /// to full forever, and a repo with not a single secret, only many branches, first stalls
    /// out [`PROBE_TIMEOUT`] and is then stopped by the budget.
    ///
    /// So both halves are asserted: **the answer is complete** (the branch count adds up, not a
    /// truncated half), and **the time taken is far below the cap** (it did not come back
    /// because the timeout ended it).
    #[test]
    fn a_large_advertisement_still_fits_through_the_probe() {
        // Past 1200 the advertisement reliably exceeds the pipe buffer; this leaves margin.
        const BRANCHES: usize = 1300;

        let work = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                // Identity and signing go through the environment: this test must not depend
                // on the global git config of whoever runs it.
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        git(work.path(), &["init", "-q"]);
        std::fs::write(work.path().join("a.txt"), "hello").unwrap();
        git(work.path(), &["add", "a.txt"]);
        git(
            work.path(),
            &["commit", "-q", "--no-gpg-sign", "-m", "base"],
        );
        let head = git(work.path(), &["rev-parse", "HEAD"]);

        let bare_s = bare.path().to_string_lossy().to_string();
        git(
            work.path(),
            &["clone", "-q", "--bare", ".", bare_s.as_str()],
        );
        // `update-ref --stdin` creates them all in one pass: one `git branch` each would be
        // 1300 processes. stdin comes from a **file**, not a pipe — this test must not contain
        // the deadlock it exists to catch.
        let script = work.path().join("refs.txt");
        let mut lines = String::new();
        for i in 0..BRANCHES {
            lines.push_str(&format!(
                "create refs/heads/session/agent-run-{i:06}-branch {head}\n"
            ));
        }
        std::fs::write(&script, &lines).unwrap();
        let out = std::process::Command::new("git")
            .args(["-C", bare_s.as_str(), "update-ref", "--stdin"])
            .stdin(std::process::Stdio::from(
                std::fs::File::open(&script).unwrap(),
            ))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "update-ref: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let t0 = std::time::Instant::now();
        let got = capture(work.path(), &["ls-remote", "--heads", &bare_s], None)
            .map(|out| head_oids(&out));
        let took = t0.elapsed();

        let got = got.expect("no answer means the probe blocked on its own pipe");
        assert!(
            got.len() >= BRANCHES,
            "the advertisement is truncated: got {}, the destination has at least {BRANCHES}",
            got.len()
        );
        assert!(
            took < PROBE_TIMEOUT / 2,
            "local probe took {took:?}, cap {PROBE_TIMEOUT:?} — that is the timeout, not an answer"
        );
    }
}

#[cfg(test)]
mod git_credential_lifecycle_tests {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/hub/git/scoped_fetch_tests.rs"
    ));
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/hub/git/frozen_http_tests.rs"
    ));

    use super::{capture, run_for_identity};
    use crate::hub::identity::RemoteIdentity;
    use crate::infra::{config, credentials};
    use std::ffi::OsString;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    const AGENT_ID: &str = "00000000-0000-0000-0000-000000000001";
    const FAKE_OID: &str = "1111111111111111111111111111111111111111";
    const GIT_PATH: &str = "/alice/example.git/info/refs?service=git-upload-pack";

    fn persistent_git_configuration() -> std::path::PathBuf {
        static CONFIGURATIONS: std::sync::OnceLock<std::sync::Mutex<Vec<tempfile::TempDir>>> =
            std::sync::OnceLock::new();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("empty.gitconfig");
        std::fs::write(&path, b"").unwrap();
        // Other Git children can inherit this path without holding the fixture's environment lock.
        CONFIGURATIONS
            .get_or_init(|| std::sync::Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(directory);
        path
    }

    struct IsolatedHome {
        _lock: std::sync::MutexGuard<'static, ()>,
        home: tempfile::TempDir,
        previous: Vec<(String, Option<OsString>)>,
    }

    impl IsolatedHome {
        fn new() -> Self {
            let lock = config::env_lock();
            let home = tempfile::tempdir().unwrap();
            let empty_config = persistent_git_configuration();
            let mut settings: Vec<(String, Option<OsString>)> = [
                "AGIT_HUB_URL",
                "AGIT_EXPECTED_AGENT_ID",
                "AGIT_QUIET",
                "GIT_CONFIG",
                "GIT_CONFIG_COUNT",
                "GIT_CONFIG_PARAMETERS",
                "GIT_DIR",
                "GIT_COMMON_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_OBJECT_DIRECTORY",
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                "GIT_NAMESPACE",
                "GIT_CEILING_DIRECTORIES",
                "GIT_ASKPASS",
                "SSH_ASKPASS",
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
            ]
            .into_iter()
            .map(|name| (name.to_string(), None))
            .collect();
            settings.extend([
                (
                    "HOME".into(),
                    Some(empty_config.parent().unwrap().as_os_str().into()),
                ),
                (
                    "USERPROFILE".into(),
                    Some(empty_config.parent().unwrap().as_os_str().into()),
                ),
                ("AGIT_HOME".into(), Some(home.path().as_os_str().into())),
                ("GIT_CONFIG_NOSYSTEM".into(), Some("1".into())),
                (
                    "GIT_CONFIG_GLOBAL".into(),
                    Some(empty_config.as_os_str().into()),
                ),
                (
                    "GIT_CONFIG_SYSTEM".into(),
                    Some(empty_config.as_os_str().into()),
                ),
                ("GIT_TERMINAL_PROMPT".into(), Some("0".into())),
                ("GCM_INTERACTIVE".into(), Some("never".into())),
                ("NO_PROXY".into(), Some("*".into())),
                ("no_proxy".into(), Some("*".into())),
            ]);
            #[cfg(unix)]
            settings.push(("AGIT_SECRETS_KEYSTORE".into(), Some("file".into())));
            settings.extend(std::env::vars_os().filter_map(|(name, _)| {
                name.to_str()
                    .filter(|name| name.starts_with("GIT_TRACE"))
                    .map(|name| (name.to_string(), None))
            }));
            let previous = settings
                .iter()
                .map(|(name, _)| (name.clone(), std::env::var_os(name)))
                .collect();
            for (name, value) in settings {
                // The shared environment lock outlives the Git children and server threads.
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
            Self {
                _lock: lock,
                home,
                previous,
            }
        }

        fn workspace(&self) -> &Path {
            self.home.path()
        }
    }

    impl Drop for IsolatedHome {
        fn drop(&mut self) {
            for (name, value) in &self.previous {
                // Restoration remains inside the shared environment lock.
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    #[test]
    fn inherited_git_configuration_outlives_the_fixture() {
        let inherited = {
            let _fixture = IsolatedHome::new();
            std::env::vars_os().collect::<Vec<_>>()
        };
        for name in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
            let (_, path) = inherited.iter().find(|(key, _)| key == name).unwrap();
            std::fs::read(path).expect(
                "an inherited Git configuration must remain readable after fixture teardown",
            );
        }
        let output = std::process::Command::new("git")
            .args(["config", "--global", "--list"])
            .env_clear()
            .envs(inherited)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "an inherited Git configuration must remain readable after fixture teardown: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[derive(Clone, Debug)]
    struct WireRequest {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl WireRequest {
        fn header(&self, name: &str) -> Option<&str> {
            let values: Vec<_> = self
                .headers
                .iter()
                .filter(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
                .collect();
            assert!(values.len() <= 1, "the request header must be unambiguous");
            values.first().copied()
        }
    }

    struct Reply {
        status: u16,
        content_type: &'static str,
        body: Vec<u8>,
        headers: Vec<(String, String)>,
    }

    fn denied() -> Reply {
        Reply {
            status: 401,
            content_type: "application/json",
            headers: Vec::new(),
            body: br#"{"error":"expired","kind":"unauthorized"}"#.to_vec(),
        }
    }

    fn advertisement() -> Reply {
        let mut body = Vec::new();
        let mut packet = |line: &str| {
            body.extend_from_slice(format!("{:04x}", line.len() + 4).as_bytes());
            body.extend_from_slice(line.as_bytes());
        };
        packet("# service=git-upload-pack\n");
        body.extend_from_slice(b"0000");
        let line = format!("{FAKE_OID} refs/heads/main\0symref=HEAD:refs/heads/main\n");
        body.extend_from_slice(format!("{:04x}", line.len() + 4).as_bytes());
        body.extend_from_slice(line.as_bytes());
        body.extend_from_slice(b"0000");
        Reply {
            status: 200,
            content_type: "application/x-git-upload-pack-advertisement",
            headers: Vec::new(),
            body,
        }
    }

    fn refreshed() -> Reply {
        Reply {
            status: 200,
            content_type: "application/json",
            headers: Vec::new(),
            body: serde_json::to_vec(&serde_json::json!({
                "access_token": "fake-alice-fresh-access",
                "access_expires_at": "2099-01-01T00:00:00Z",
                "refresh_token": "fake-alice-fresh-refresh",
                "refresh_expires_at": "2099-02-01T00:00:00Z",
            }))
            .unwrap(),
        }
    }

    fn read_request(stream: &mut TcpStream) -> std::io::Result<WireRequest> {
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut bytes = Vec::new();
        let header_end = loop {
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                break end + 4;
            }
            if bytes.len() >= 65536 {
                return Err(std::io::Error::other(
                    "fixture request headers exceed the limit",
                ));
            }
            let mut buffer = [0; 4096];
            let len = stream.read(&mut buffer)?;
            if len == 0 {
                return Err(std::io::Error::other(
                    "fixture request headers are incomplete",
                ));
            }
            bytes.extend_from_slice(&buffer[..len]);
        };
        let header_text = String::from_utf8_lossy(&bytes[..header_end]);
        let mut lines = header_text.lines();
        let mut first = lines
            .next()
            .ok_or_else(|| std::io::Error::other("fixture request line is absent"))?
            .split_whitespace();
        let method = first.next().unwrap_or_default().to_string();
        let path = first.next().unwrap_or_default().to_string();
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(key, value)| (key.to_string(), value.trim().to_string()))
            .collect();
        let body_len = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map(|(_, value)| value.parse::<usize>())
            .transpose()
            .map_err(|_| std::io::Error::other("fixture request length is invalid"))?
            .unwrap_or(0);
        if body_len > 65536 {
            return Err(std::io::Error::other(
                "fixture request body exceeds the limit",
            ));
        }
        while bytes.len() < header_end + body_len {
            let mut buffer = [0; 4096];
            let len = stream.read(&mut buffer)?;
            if len == 0 {
                return Err(std::io::Error::other("fixture request body is incomplete"));
            }
            bytes.extend_from_slice(&buffer[..len]);
        }
        Ok(WireRequest {
            method,
            path,
            headers,
            body: bytes[header_end..header_end + body_len].to_vec(),
        })
    }

    struct FakeHub {
        base: String,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<std::io::Result<Vec<WireRequest>>>>,
    }

    impl FakeHub {
        fn new(respond: impl FnMut(&WireRequest) -> Reply + Send + 'static) -> Self {
            Self::with_timeout(Duration::from_secs(20), respond)
        }

        fn with_timeout(
            timeout: Duration,
            respond: impl FnMut(&WireRequest) -> Reply + Send + 'static,
        ) -> Self {
            Self::serve(timeout, None, respond)
        }

        fn with_config(
            config: serde_json::Value,
            respond: impl FnMut(&WireRequest) -> Reply + Send + 'static,
        ) -> Self {
            Self::serve(Duration::from_secs(20), Some(config), respond)
        }

        fn serve(
            timeout: Duration,
            config: Option<serde_json::Value>,
            mut respond: impl FnMut(&WireRequest) -> Reply + Send + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let thread = std::thread::spawn(move || {
                let deadline = Instant::now() + timeout;
                let mut requests = Vec::new();
                while !stopped.load(Ordering::SeqCst) && Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_nonblocking(false)?;
                            stream.set_write_timeout(Some(Duration::from_secs(2)))?;
                            let request = read_request(&mut stream)?;
                            // A Hub that publishes no push limits; the fixtures pin the requests
                            // a publication makes beyond reading them.
                            if request.path == "/api/hub/config" {
                                if let Some(config) = &config {
                                    let body = serde_json::to_vec(config)?;
                                    write!(
                                        stream,
                                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        body.len()
                                    )?;
                                    stream.write_all(&body)?;
                                } else {
                                    stream.write_all(
                                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    )?;
                                }
                                continue;
                            }
                            let response = respond(&request);
                            requests.push(request);
                            let reason = if response.status == 200 {
                                "OK"
                            } else {
                                "Unauthorized"
                            };
                            // A client that stopped waiting before the answer (a read that timed
                            // out) is the client's outcome, and the server goes on serving.
                            let _ = (|| -> std::io::Result<()> {
                                write!(
                                    stream,
                                    "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                                    response.status,
                                    reason,
                                    response.content_type,
                                    response.body.len()
                                )?;
                                for (name, value) in response.headers {
                                    write!(stream, "{name}: {value}\r\n")?;
                                }
                                stream.write_all(b"\r\n")?;
                                stream.write_all(&response.body)
                            })();
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => return Err(error),
                    }
                }
                Ok(requests)
            });
            Self {
                base,
                stop,
                thread: Some(thread),
            }
        }

        fn finish(mut self) -> Vec<WireRequest> {
            self.stop.store(true, Ordering::SeqCst);
            self.thread
                .take()
                .unwrap()
                .join()
                .expect("the fixture server must not panic")
                .expect("the fixture server must handle complete requests")
        }
    }

    impl Drop for FakeHub {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    #[test]
    fn repair_keeps_the_lookup_account_through_a_stalled_pack_request() {
        let home = IsolatedHome::new();
        let (finished, release_server) = std::sync::mpsc::channel::<()>();
        let hub = FakeHub::new(move |request| match request.path.as_str() {
            "/api/agents/alice/example" => {
                let base = config::hub_url();
                credentials::save(&base, &pair(&base, "bob")).unwrap();
                Reply {
                    status: 200, content_type: "application/json", headers: Vec::new(),
                    body: serde_json::to_vec(&serde_json::json!({"agent_id": AGENT_ID, "owner": "alice", "name": "example", "clone_url": format!("{base}/alice/example.git")})).unwrap(),
                }
            }
            GIT_PATH => advertisement(),
            "/alice/example.git/git-upload-pack" => {
                let _ = release_server.recv_timeout(Duration::from_secs(15));
                denied()
            }
            _ => panic!("unexpected request: {}", request.path),
        });
        config::set_global("hub.url", Some(&hub.base)).unwrap();
        credentials::save(&hub.base, &pair(&hub.base, "alice")).unwrap();
        let repo = crate::domain::repo::Repo::init(&home.workspace().join("repair")).unwrap();
        let url = format!("{}/alice/example.git", hub.base);
        repo.git(&["remote", "add", "origin", &url]).unwrap();
        repo.git(&["config", &format!("http.{url}.lowSpeedTime"), "1"])
            .unwrap();
        let error = super::refetch_objects(&repo, "alice", "example").unwrap_err();
        drop(finished);
        assert!(error.to_string().contains("too slow"), "{error:#}");
        let requests = hub.finish();
        assert_eq!(
            requests
                .iter()
                .map(|request| request.path.as_str())
                .collect::<Vec<_>>(),
            [
                "/api/agents/alice/example",
                GIT_PATH,
                "/alice/example.git/git-upload-pack"
            ]
        );
        for request in &requests {
            assert_eq!(
                request.header("Authorization"),
                Some("Bearer fake-alice-access")
            );
        }
        for request in &requests[1..] {
            assert_eq!(
                request.header(crate::hub::identity::EXPECTED_AGENT_ID_HEADER),
                Some(AGENT_ID)
            );
        }
    }

    fn pair(hub: &str, username: &str) -> credentials::HubCredential {
        credentials::HubCredential {
            account_id: None,
            username: username.into(),
            email: None,
            hub: Some(hub.into()),
            access_token: format!("fake-{username}-access"),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_token: format!("fake-{username}-refresh"),
            refresh_expires_at: "2099-02-01T00:00:00Z".into(),
        }
    }

    #[test]
    fn cold_lfs_reads_use_the_selected_hub_and_leave_existing_output_on_corruption() {
        use sha2::{Digest, Sha256};
        let home = IsolatedHome::new();
        let repo = crate::domain::repo::Repo::init(&home.workspace().join("lfs-read")).unwrap();
        if let Err(error) = crate::domain::lfs::local::require_client(&repo) {
            assert!(
                std::env::var_os("AGIT_TEST_REQUIRE_LFS").is_none(),
                "{error:#}"
            );
            eprintln!("Git LFS integration requires a current client: {error:#}");
            return;
        }
        let payload = b"a large artifact\0\xff";
        let oid = hex::encode(Sha256::digest(payload));
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n",
            payload.len()
        );
        let foreign = FakeHub::new(|_| denied());
        for corrupt in [false, true] {
            let expected_oid = oid.clone();
            let hub = FakeHub::new(move |request| {
                if request.path.ends_with("/objects/batch") {
                    assert_eq!(
                        request.header("Authorization"),
                        Some("Bearer fake-alice-access")
                    );
                    assert_eq!(
                        request.header("X-AgentGit-Expected-Agent-Id"),
                        Some(AGENT_ID)
                    );
                    assert_eq!(request.method, "POST");
                    let batch: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                    assert_eq!(batch["objects"][0]["oid"], expected_oid);
                    let href = format!(
                        "http://{}/alice/example.git/info/lfs/objects/{expected_oid}",
                        request.header("Host").unwrap()
                    );
                    Reply {
                        status: 200, content_type: "application/vnd.git-lfs+json", headers: vec![],
                        body: serde_json::to_vec(&serde_json::json!({"transfer":"basic", "objects":[{
                            "oid":expected_oid, "size":payload.len(), "authenticated":true,
                            "actions":{"download":{"href":href, "header":{"X-Agit-Lfs-Grant":"synthetic-file-grant"}}}
                        }]})).unwrap(),
                    }
                } else {
                    assert_eq!(request.method, "GET");
                    assert_eq!(request.header("Authorization"), None);
                    assert_eq!(request.header("X-AgentGit-Expected-Agent-Id"), None);
                    assert_eq!(
                        request.header("X-Agit-Lfs-Grant"),
                        Some("synthetic-file-grant")
                    );
                    Reply {
                        status: 200,
                        content_type: "application/octet-stream",
                        headers: vec![],
                        body: if corrupt {
                            vec![b'x'; payload.len()]
                        } else {
                            payload.to_vec()
                        },
                    }
                }
            });
            credentials::save(&hub.base, &pair(&hub.base, "alice")).unwrap();
            repo.set_remote(&format!("{}/alice/example.git", hub.base))
                .unwrap();
            repo.git(&["config", "lfs.url", &foreign.base]).unwrap();
            repo.git(&["config", "lfs.fetchinclude", "unrequested/**"])
                .unwrap();
            repo.git(&["config", "lfs.fetchexclude", "*"]).unwrap();
            repo.git(&["config", "lfs.transfer.maxretries", "1"])
                .unwrap();
            repo.git(&[
                "config",
                "lfs.storage",
                if corrupt { "bad-cache" } else { "good-cache" },
            ])
            .unwrap();
            let output = home.workspace().join("report.mp4");
            std::fs::write(&output, b"existing output").unwrap();
            let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
            let result = super::download_lfs_file(
                &repo,
                "report, [one].mp4",
                pointer.as_bytes(),
                &output,
                &identity,
            );
            assert_eq!(result.is_err(), corrupt, "{result:?}");
            assert_eq!(
                std::fs::read(&output).unwrap(),
                if corrupt {
                    b"existing output".as_slice()
                } else {
                    payload.as_slice()
                }
            );
            let requests = hub.finish();
            assert!(
                requests
                    .iter()
                    .any(|request| request.path.ends_with("/objects/batch"))
            );
        }
        assert!(foreign.finish().is_empty());
    }

    /// Selected raw history defines uploads; replacement refs and payload content cannot change it.
    #[test]
    fn lfs_uploads_cover_raw_selected_history_despite_a_foreign_replacement() {
        use crate::domain::{lfs::local, repo::Repo};
        use sha2::{Digest, Sha256};
        let payload = concat!("access = AKIA", "2E7YQXK4NMZ5VJ3T\n")
            .as_bytes()
            .to_vec();
        let home = IsolatedHome::new();
        let repo = Repo::init(&home.workspace().join("lfs-push")).unwrap();
        if let Err(error) = local::require_client(&repo) {
            assert!(
                std::env::var_os("AGIT_TEST_REQUIRE_LFS").is_none(),
                "{error:#}"
            );
            eprintln!("Git LFS integration requires a current client: {error:#}");
            return;
        }
        std::fs::write(repo.root().join("README.md"), b"fixture\n").unwrap();
        repo.add_all().unwrap();
        repo.commit("base").unwrap();
        repo.git(&["branch", "empty"]).unwrap();
        let oid = hex::encode(Sha256::digest(&payload));
        std::fs::write(repo.root().join("video.mp4"), &payload).unwrap();
        local::prepare_tracking(&repo, &["video.mp4".into()]).unwrap();
        repo.add_all().unwrap();
        repo.commit("selected artifact").unwrap();
        repo.git(&["rm", "video.mp4"]).unwrap();
        repo.commit("remove from current tip").unwrap();
        repo.git(&["checkout", "-b", "unselected"]).unwrap();
        std::fs::write(repo.root().join("private.mp4"), b"private artifact\0\xff").unwrap();
        local::prepare_tracking(&repo, &["private.mp4".into()]).unwrap();
        repo.add_all().unwrap();
        repo.commit("unselected artifact").unwrap();
        repo.git(&["replace", "main", "unselected"]).unwrap();
        let selected = vec!["refs/heads/main".into()];
        let pointers = local::reachable(&repo, &selected).unwrap();
        assert_eq!(pointers.len(), 1);
        assert_eq!(pointers[0].oid, oid);
        assert!(
            local::reachable(&repo, &["refs/heads/empty".into()])
                .unwrap()
                .is_empty()
        );
        let expected = oid.clone();
        let expected_payload = payload.clone();
        let hub = FakeHub::new(move |request| {
            assert_eq!(request.header("X-AgentGit-Accept-Secret-Findings"), None);
            assert_eq!(
                request.header("Authorization"),
                Some("Bearer fake-alice-access")
            );
            assert_eq!(
                request.header("X-AgentGit-Expected-Agent-Id"),
                Some(AGENT_ID)
            );
            let base = format!(
                "http://{}/alice/example.git/info/lfs/objects/{expected}",
                request.header("Host").unwrap()
            );
            if request.path == GIT_PATH {
                return advertisement();
            }
            if request.path.ends_with("/locks/verify") {
                return Reply {
                    status: 404,
                    content_type: "application/vnd.git-lfs+json",
                    body: b"{\"message\":\"locking is not supported\"}".to_vec(),
                    headers: vec![],
                };
            }
            let body = if request.path.ends_with("/objects/batch") {
                let batch: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(batch["operation"], "upload");
                assert_eq!(batch["objects"].as_array().unwrap().len(), 1);
                assert_eq!(batch["objects"][0]["oid"], expected);
                let action_headers = serde_json::json!({"Authorization":"Bearer fake-alice-access", "X-AgentGit-Expected-Agent-Id":AGENT_ID});
                serde_json::to_vec(&serde_json::json!({"transfer":"basic", "objects":[{
                        "oid":expected,"size":expected_payload.len(),"authenticated":true,
                        "actions":{"upload":{"href":base,"header":action_headers},"verify":{"href":format!("{base}/verify"),"header":action_headers}}
                    }]}))
                    .unwrap()
            } else if request.method == "PUT" {
                assert_eq!(request.body, expected_payload);
                vec![]
            } else {
                assert!(
                    request.path.ends_with("/verify"),
                    "unexpected LFS request: {} {}",
                    request.method,
                    request.path
                );
                let verify: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(verify["oid"], expected);
                b"{}".to_vec()
            };
            Reply {
                status: 200,
                content_type: "application/vnd.git-lfs+json",
                body,
                headers: vec![],
            }
        });
        credentials::save(&hub.base, &pair(&hub.base, "alice")).unwrap();
        repo.set_remote(&format!("{}/alice/example.git", hub.base))
            .unwrap();
        let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
        local::upload_selected(&repo, &selected, &identity, false).unwrap();
        let requests = hub.finish();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.method == "PUT")
                .count(),
            1
        );
        assert!(
            requests
                .iter()
                .any(|request| request.path.ends_with("/verify"))
        );
    }

    #[test]
    fn cold_lfs_history_requires_local_payloads_only_when_the_destination_needs_them() {
        use crate::domain::{lfs::local, repo::Repo};
        let home = IsolatedHome::new();
        let source = Repo::init(&home.workspace().join("lfs-cold-source")).unwrap();
        if let Err(error) = local::require_client(&source) {
            assert!(
                std::env::var_os("AGIT_TEST_REQUIRE_LFS").is_none(),
                "{error:#}"
            );
            return;
        }
        std::fs::write(source.root().join("video.mp4"), b"historical media\0\xff").unwrap();
        local::prepare_tracking(&source, &["video.mp4".into()]).unwrap();
        source.add_all().unwrap();
        source.commit("historical artifact").unwrap();
        source.git(&["rm", "video.mp4"]).unwrap();
        source.commit("remove artifact from tip").unwrap();
        let clone = home.workspace().join("lfs-cold-clone");
        source
            .git(&[
                "clone",
                source.root().to_str().unwrap(),
                clone.to_str().unwrap(),
            ])
            .unwrap();
        let repo = Repo::at(&clone);
        std::fs::write(repo.root().join("README.md"), b"ordinary text update\n").unwrap();
        repo.add_all().unwrap();
        repo.commit("update text after cold clone").unwrap();
        let selected = vec!["refs/heads/main".into()];
        let pointers = local::reachable(&repo, &selected).unwrap();
        assert_eq!(pointers.len(), 1);
        assert!(!local::object_path(&repo, &pointers[0]).unwrap().exists());
        for mode in [
            "present",
            "missing",
            "wrong-size",
            "omitted",
            "duplicate",
            "error",
        ] {
            let pointer = pointers[0].clone();
            let hub = FakeHub::new(move |request| {
                assert_eq!(request.method, "POST");
                assert!(request.path.ends_with("/objects/batch"));
                assert_eq!(
                    request.header("Authorization"),
                    Some("Bearer fake-alice-access")
                );
                assert_eq!(
                    request.header("X-AgentGit-Expected-Agent-Id"),
                    Some(AGENT_ID)
                );
                let batch: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                assert_eq!(batch["objects"], serde_json::json!([pointer]));
                let mut object = serde_json::json!(pointer);
                match mode {
                    "missing" => {
                        object["actions"] =
                            serde_json::json!({"upload":{"href":"https://unused.invalid/object"}})
                    }
                    "wrong-size" => object["size"] = serde_json::json!(pointer.size + 1),
                    "error" => {
                        object["error"] = serde_json::json!({"code":404,"message":"missing"})
                    }
                    _ => {}
                }
                let objects = match mode {
                    "omitted" => vec![],
                    "duplicate" => vec![object.clone(), object],
                    _ => vec![object],
                };
                Reply {
                    status: 200,
                    content_type: "application/vnd.git-lfs+json",
                    headers: vec![],
                    body: serde_json::to_vec(
                        &serde_json::json!({"transfer":"basic","objects":objects}),
                    )
                    .unwrap(),
                }
            });
            credentials::save(&hub.base, &pair(&hub.base, "alice")).unwrap();
            repo.set_remote(&format!("{}/alice/example.git", hub.base))
                .unwrap();
            let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
            let result = local::upload_selected(&repo, &selected, &identity, false);
            assert_eq!(result.is_ok(), mode == "present", "{mode}: {result:?}");
            assert_eq!(hub.finish().len(), 1);
        }
    }

    #[test]
    fn lfs_checkout_keeps_pointers_without_contacting_repository_controlled_endpoints() {
        use crate::domain::{lfs::local, repo::Repo};
        let home = IsolatedHome::new();
        let repo = Repo::init(&home.workspace().join("lfs-source")).unwrap();
        if let Err(error) = local::require_client(&repo) {
            assert!(
                std::env::var_os("AGIT_TEST_REQUIRE_LFS").is_none(),
                "{error:#}"
            );
            return;
        }
        let foreign = FakeHub::new(|_| denied());
        std::fs::write(repo.root().join("video.mp4"), b"artifact\0\xff").unwrap();
        local::prepare_tracking(&repo, &["video.mp4".into()]).unwrap();
        std::fs::write(
            repo.root().join(".lfsconfig"),
            format!("[lfs]\nurl = {}\n", foreign.base),
        )
        .unwrap();
        repo.add_all().unwrap();
        repo.commit("record artifact").unwrap();
        let clone = home.workspace().join("lfs-clone");
        let output = super::transport_command()
            .args([
                "-c",
                "filter.lfs.process=git-lfs filter-process",
                "-c",
                "filter.lfs.required=true",
                "clone",
                "--",
                repo.root().to_str().unwrap(),
                clone.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let expected = repo.git_bytes_result(&["show", "HEAD:video.mp4"]).unwrap();
        assert_eq!(std::fs::read(clone.join("video.mp4")).unwrap(), expected);
        let cloned = Repo::at(&clone);
        cloned
            .git(&["config", "filter.lfs.process", "git-lfs filter-process"])
            .unwrap();
        std::fs::remove_file(clone.join("video.mp4")).unwrap();
        cloned.git(&["checkout", "--", "video.mp4"]).unwrap();
        assert_eq!(std::fs::read(clone.join("video.mp4")).unwrap(), expected);
        assert!(foreign.finish().is_empty());
    }

    #[derive(Clone, Copy)]
    enum EntryPoint {
        Run,
        Capture,
    }

    fn execute(entry: EntryPoint, dir: &Path, url: &str, identity: &RemoteIdentity) -> bool {
        let args = [
            "-c",
            "credential.helper=",
            "-c",
            "http.proxy=",
            "-c",
            "http.lowSpeedLimit=1",
            "-c",
            "http.lowSpeedTime=3",
            "-c",
            "protocol.version=0",
            "ls-remote",
            url,
        ];
        match entry {
            EntryPoint::Run => run_for_identity(Some(dir), &args, identity)
                .expect("the Git subprocess must start")
                .ok(),
            EntryPoint::Capture => {
                let output = capture(dir, &args, Some(identity));
                if let Some(output) = &output {
                    assert_eq!(output, &format!("{FAKE_OID}\trefs/heads/main\n"));
                }
                output.is_some()
            }
        }
    }

    fn assert_git_request(request: &WireRequest, token: Option<&str>, identity: bool) {
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, GIT_PATH);
        assert_eq!(
            request.header("Authorization"),
            token.map(|token| format!("Bearer {token}")).as_deref()
        );
        assert_eq!(
            request.header("X-AgentGit-Expected-Agent-Id"),
            identity.then_some(AGENT_ID)
        );
        assert_eq!(request.header("X-AgentGit-Accept-Secret-Findings"), None);
        assert_eq!(request.header(super::COMMAND_HEADER), None);
        assert!(request.body.is_empty());
    }

    /// Pins the download attribution contract: every Hub request of a Git fetch and clone, the
    /// pack request after the advertisement included, names the dispatched agit command and
    /// carries one version-4 UUID shared by the whole process. The dispatched names differ from
    /// the Git verbs, so a command taken from the verb fails the grouping below; an identifier
    /// minted per Git call or per request, or a pack request without the headers, fails the
    /// equalities.
    #[test]
    fn hub_requests_name_the_command_and_share_one_operation_per_process() {
        let home = IsolatedHome::new();
        let hub = FakeHub::new(|request| {
            if request.method == "GET" {
                advertisement()
            } else {
                Reply {
                    status: 500,
                    content_type: "text/plain",
                    headers: Vec::new(),
                    body: Vec::new(),
                }
            }
        });
        config::set_global("hub.url", Some(&hub.base)).unwrap();
        credentials::save(&hub.base, &pair(&hub.base, "alice")).unwrap();
        let repo = crate::domain::repo::Repo::init(&home.workspace().join("fetched")).unwrap();
        repo.git(&["config", "--global", "protocol.version", "0"])
            .unwrap();
        let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
        let url = format!("{}/alice/example.git", hub.base);
        let dispatched = [("pull", "fetch"), ("new", "clone")];
        for (command, verb) in dispatched {
            let cli =
                <crate::commands::Cli as clap::Parser>::try_parse_from(["agit", command]).unwrap();
            let _dispatch =
                crate::commands::echo::Invocation::enter(cli.command.as_ref().unwrap(), false);
            let outcome = if verb == "fetch" {
                run_for_identity(Some(repo.root()), &["fetch", &url, "main"], &identity)
            } else {
                super::clone(&url, &home.workspace().join("cloned"), &identity)
            };
            assert!(!outcome.unwrap().ok(), "the fixture refuses every pack");
        }
        let requests = hub.finish();
        let operation = requests[0].header(super::OPERATION_HEADER).unwrap();
        assert_eq!(
            uuid::Uuid::parse_str(operation).unwrap().get_version_num(),
            4
        );
        for request in &requests {
            assert_eq!(request.header(super::OPERATION_HEADER), Some(operation));
        }
        for (command, _) in dispatched {
            let methods: Vec<_> = requests
                .iter()
                .filter(|request| request.header(super::COMMAND_HEADER) == Some(command))
                .map(|request| request.method.as_str())
                .collect();
            assert!(
                methods.contains(&"GET") && methods.contains(&"POST"),
                "{command}: {methods:?}"
            );
        }
        assert!(
            requests
                .iter()
                .all(|request| request.header(super::COMMAND_HEADER).is_some())
        );
    }

    #[test]
    fn ordinary_transport_authenticates_without_a_persistent_pin() {
        for stored in [None, Some("stale"), Some("malformed")] {
            let home = IsolatedHome::new();
            let hub = FakeHub::new(|_| advertisement());
            config::set_global("hub.url", Some(&hub.base)).unwrap();
            credentials::save(&hub.base, &pair(&hub.base, "alice")).unwrap();
            let repo = crate::domain::repo::Repo::init(home.workspace()).unwrap();
            if let Some(stored) = stored {
                let pin = if stored == "malformed" {
                    "invalid-json".into()
                } else {
                    serde_json::to_string(
                        &RemoteIdentity::new(&hub.base, "00000000-0000-0000-0000-000000000002")
                            .unwrap(),
                    )
                    .unwrap()
                };
                repo.git(&["config", "--local", "agit.remoteIdentity", &pin])
                    .unwrap();
            }
            let url = format!("{}/alice/example.git", hub.base);
            let args = ["-c", "protocol.version=0", "ls-remote", &url];
            assert!(super::run(&repo, &args).unwrap().ok());
            let requests = hub.finish();
            assert_eq!(requests.len(), 1);
            assert_git_request(&requests[0], Some("fake-alice-access"), false);
        }
    }

    #[test]
    fn quiet_transfer_keeps_authenticated_retry_and_failure_evidence() {
        for quiet in [None, Some(""), Some("1")] {
            let home = IsolatedHome::new();
            // The fixture owns the environment lock until its Git children have exited.
            unsafe {
                match quiet {
                    Some(value) => std::env::set_var("AGIT_QUIET", value),
                    None => std::env::remove_var("AGIT_QUIET"),
                }
            }
            let hub = FakeHub::new(|request| {
                if request.path == GIT_PATH {
                    denied()
                } else {
                    assert_eq!(request.path, "/api/auth/refresh");
                    refreshed()
                }
            });
            config::set_global("hub.url", Some(&hub.base)).unwrap();
            credentials::save(&hub.base, &pair(&hub.base, "alice")).unwrap();
            let git = |args: &[&str]| {
                let output = std::process::Command::new("git")
                    .current_dir(home.workspace())
                    .args(args)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
                output.stdout
            };
            git(&["init", "--quiet"]);
            for (key, value) in [
                ("credential.helper", ""),
                ("http.proxy", ""),
                ("http.lowSpeedLimit", "1"),
                ("http.lowSpeedTime", "3"),
                ("protocol.version", "0"),
            ] {
                git(&["config", "--local", key, value]);
            }
            let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
            let url = format!("{}/alice/example.git", hub.base);
            let output =
                run_for_identity(Some(home.workspace()), &["fetch", &url, "main"], &identity)
                    .unwrap();
            assert!(!output.ok());
            assert!(super::looks_like_auth_failure(&output.stderr));
            assert!(git(&["for-each-ref", "--format=%(refname)"]).is_empty());
            let saved = credentials::load_checked(&hub.base).unwrap().unwrap();
            assert_eq!(saved.username, "alice");
            assert_eq!(saved.access_token, "fake-alice-fresh-access");
            let requests = hub.finish();
            assert_eq!(requests.len(), 3);
            assert_git_request(&requests[0], Some("fake-alice-access"), true);
            assert_eq!(requests[1].method, "POST");
            assert_eq!(requests[1].path, "/api/auth/refresh");
            assert_eq!(requests[1].header("Authorization"), None);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&requests[1].body).unwrap(),
                serde_json::json!({"refresh_token":"fake-alice-refresh"})
            );
            assert_git_request(&requests[2], Some("fake-alice-fresh-access"), true);
        }
    }

    #[cfg(unix)]
    #[test]
    fn quiet_transfers_preserve_remote_hook_warnings_and_refusal() {
        use std::os::unix::fs::PermissionsExt;

        for quiet in [None, Some(""), Some("1")] {
            let home = IsolatedHome::new();
            // Child transfer settings remain inside the fixture's shared environment lock.
            unsafe {
                match quiet {
                    Some(value) => std::env::set_var("AGIT_QUIET", value),
                    None => std::env::remove_var("AGIT_QUIET"),
                }
            }
            let source = crate::domain::repo::Repo::init(&home.workspace().join("source")).unwrap();
            std::fs::write(source.root().join("fixture"), b"synthetic transfer data").unwrap();
            source.add_all().unwrap();
            assert!(source.commit("synthetic transfer root").unwrap());
            let head = source.git(&["rev-parse", "HEAD"]).unwrap();
            let identity = RemoteIdentity::new("http://hub.example.test", AGENT_ID).unwrap();
            for reject in [false, true] {
                let remote =
                    home.workspace()
                        .join(if reject { "reject.git" } else { "accept.git" });
                let initialized = std::process::Command::new("git")
                    .args(["init", "--bare", "--quiet"])
                    .arg(&remote)
                    .output()
                    .unwrap();
                assert!(initialized.status.success(), "{initialized:?}");
                let hook = remote.join("hooks/pre-receive");
                std::fs::write(
                    &hook,
                    format!(
                        "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' 'SYNTHETIC-REMOTE-NOTICE' >&2\nexit {}\n",
                        i32::from(reject)
                    ),
                )
                .unwrap();
                std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
                let outcome = run_for_identity(
                    Some(source.root()),
                    &["push", remote.to_str().unwrap(), "HEAD:refs/heads/main"],
                    &identity,
                )
                .unwrap();
                assert_eq!(outcome.ok(), !reject, "{}", outcome.stderr);
                assert!(outcome.stderr.contains("SYNTHETIC-REMOTE-NOTICE"));
                if quiet.is_some() {
                    assert!(!outcome.stderr.contains("Counting objects"));
                    assert!(!outcome.stderr.contains("Writing objects"));
                    assert!(!outcome.stderr.contains("[new branch]"));
                }
                let observed = std::process::Command::new("git")
                    .arg("--git-dir")
                    .arg(&remote)
                    .args(["show-ref", "--verify", "--hash", "refs/heads/main"])
                    .output()
                    .unwrap();
                assert_eq!(observed.status.success(), !reject, "{observed:?}");
                if !reject {
                    assert_eq!(String::from_utf8(observed.stdout).unwrap().trim(), head);
                }
            }
        }
    }

    fn hub_change_during_git_keeps_the_captured_identity(entry: EntryPoint) {
        let home = IsolatedHome::new();
        let other = FakeHub::new(|_| denied());
        let other_base = other.base.clone();
        let mut git_requests = 0;
        let hub = FakeHub::new(move |request| {
            if request.path == GIT_PATH {
                git_requests += 1;
                if git_requests == 1 {
                    config::set_global("hub.url", Some(&other_base)).unwrap();
                    return denied();
                }
                return advertisement();
            }
            assert_eq!(request.path, "/api/auth/refresh");
            refreshed()
        });
        config::set_global("hub.url", Some(&hub.base)).unwrap();
        credentials::save(&hub.base, &pair(&hub.base, "alice")).unwrap();
        credentials::save(&other.base, &pair(&other.base, "bob")).unwrap();
        let other_path = config::credentials_path(&other.base).unwrap();
        let other_before = std::fs::read(&other_path).unwrap();
        let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
        let url = format!("{}/alice/example.git", hub.base);
        assert!(execute(entry, home.workspace(), &url, &identity));
        assert_eq!(config::hub_url(), other.base);
        let saved = credentials::load_checked(&hub.base).unwrap().unwrap();
        assert_eq!(saved.username, "alice");
        assert_eq!(saved.access_token, "fake-alice-fresh-access");
        assert_eq!(saved.refresh_token, "fake-alice-fresh-refresh");
        assert_eq!(std::fs::read(&other_path).unwrap(), other_before);
        let requests = hub.finish();
        assert_eq!(requests.len(), 3);
        assert_git_request(&requests[0], Some("fake-alice-access"), true);
        assert_eq!(requests[1].method, "POST");
        assert_eq!(requests[1].path, "/api/auth/refresh");
        assert_eq!(requests[1].header("Authorization"), None);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&requests[1].body).unwrap(),
            serde_json::json!({ "refresh_token": "fake-alice-refresh" })
        );
        assert_git_request(&requests[2], Some("fake-alice-fresh-access"), true);
        assert!(other.finish().is_empty());
    }

    fn account_change_during_git_refuses_refresh_and_retry(entry: EntryPoint) {
        let home = IsolatedHome::new();
        let saved_by_login = Arc::new(std::sync::Mutex::new(None));
        let login_snapshot = saved_by_login.clone();
        let hub = FakeHub::new(move |request| {
            assert_eq!(request.path, GIT_PATH);
            let base = format!("http://{}", request.header("host").unwrap());
            credentials::save(&base, &pair(&base, "bob")).unwrap();
            *login_snapshot.lock().unwrap() =
                Some(std::fs::read(config::credentials_path(&base).unwrap()).unwrap());
            denied()
        });
        config::set_global("hub.url", Some(&hub.base)).unwrap();
        credentials::save(&hub.base, &pair(&hub.base, "alice")).unwrap();
        let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
        let url = format!("{}/alice/example.git", hub.base);
        assert!(!execute(entry, home.workspace(), &url, &identity));
        let saved = credentials::load_checked(&hub.base).unwrap().unwrap();
        assert_eq!(saved.username, "bob");
        assert_eq!(saved.access_token, "fake-bob-access");
        assert_eq!(saved.refresh_token, "fake-bob-refresh");
        assert_eq!(
            std::fs::read(config::credentials_path(&hub.base).unwrap()).unwrap(),
            saved_by_login.lock().unwrap().as_ref().unwrap().clone()
        );
        let requests = hub.finish();
        assert_eq!(requests.len(), 1);
        assert_git_request(&requests[0], Some("fake-alice-access"), true);
    }

    fn sibling_refresh_during_git_keeps_the_account_and_skips_another_exchange(entry: EntryPoint) {
        let home = IsolatedHome::new();
        let mut git_requests = 0;
        let hub = FakeHub::new(move |request| {
            assert_eq!(request.path, GIT_PATH);
            git_requests += 1;
            if git_requests == 1 {
                let base = format!("http://{}", request.header("host").unwrap());
                let mut fresh = pair(&base, "alice");
                fresh.access_token = "fake-alice-sibling-access".into();
                fresh.refresh_token = "fake-alice-sibling-refresh".into();
                credentials::save(&base, &fresh).unwrap();
                return denied();
            }
            advertisement()
        });
        config::set_global("hub.url", Some(&hub.base)).unwrap();
        credentials::save(&hub.base, &pair(&hub.base, "alice")).unwrap();
        let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
        let url = format!("{}/alice/example.git", hub.base);
        assert!(execute(entry, home.workspace(), &url, &identity));
        let saved = credentials::load_checked(&hub.base).unwrap().unwrap();
        assert_eq!(saved.username, "alice");
        assert_eq!(saved.access_token, "fake-alice-sibling-access");
        assert_eq!(saved.refresh_token, "fake-alice-sibling-refresh");
        let requests = hub.finish();
        assert_eq!(requests.len(), 2);
        assert_git_request(&requests[0], Some("fake-alice-access"), true);
        assert_git_request(&requests[1], Some("fake-alice-sibling-access"), true);
    }

    #[test]
    fn streaming_git_adopts_a_siblings_rotation_for_the_same_account() {
        sibling_refresh_during_git_keeps_the_account_and_skips_another_exchange(EntryPoint::Run);
    }

    #[test]
    fn captured_git_adopts_a_siblings_rotation_for_the_same_account() {
        sibling_refresh_during_git_keeps_the_account_and_skips_another_exchange(
            EntryPoint::Capture,
        );
    }

    #[test]
    fn streaming_git_keeps_its_hub_after_persistent_selection_changes() {
        hub_change_during_git_keeps_the_captured_identity(EntryPoint::Run);
    }

    #[test]
    fn captured_git_keeps_its_hub_after_persistent_selection_changes() {
        hub_change_during_git_keeps_the_captured_identity(EntryPoint::Capture);
    }

    #[test]
    fn streaming_git_cannot_retry_as_a_concurrent_login() {
        account_change_during_git_refuses_refresh_and_retry(EntryPoint::Run);
    }

    #[test]
    fn captured_git_cannot_retry_as_a_concurrent_login() {
        account_change_during_git_refuses_refresh_and_retry(EntryPoint::Capture);
    }

    #[test]
    fn capture_without_identity_ignores_corrupt_saved_credentials() {
        let home = IsolatedHome::new();
        let hub = FakeHub::new(|_| advertisement());
        config::set_global("hub.url", Some(&hub.base)).unwrap();
        let path = config::credentials_path(&hub.base).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let malformed = b"invalid fake credential record";
        std::fs::write(&path, malformed).unwrap();
        let url = format!("{}/alice/example.git", hub.base);
        let output = capture(
            home.workspace(),
            &[
                "-c",
                "credential.helper=",
                "-c",
                "http.proxy=",
                "-c",
                "http.lowSpeedLimit=1",
                "-c",
                "http.lowSpeedTime=3",
                "-c",
                "protocol.version=0",
                "ls-remote",
                &url,
            ],
            None,
        );
        assert_eq!(output, Some(format!("{FAKE_OID}\trefs/heads/main\n")));
        assert_eq!(std::fs::read(&path).unwrap(), malformed);
        let requests = hub.finish();
        assert_eq!(requests.len(), 1);
        assert_git_request(&requests[0], None, false);
    }

    fn pinned_repo(home: &IsolatedHome, hub: &str) -> crate::domain::repo::Repo {
        let repo = crate::domain::repo::Repo::init(&home.workspace().join("repo")).unwrap();
        let identity = RemoteIdentity::new(hub, AGENT_ID).unwrap();
        crate::hub::identity::pin(&repo, &identity).unwrap();
        repo.set_remote(&format!("{hub}/alice/example.git"))
            .unwrap();
        config::set_global("hub.url", Some(hub)).unwrap();
        credentials::save(hub, &pair(hub, "alice")).unwrap();
        repo
    }

    #[test]
    fn explicit_foreign_http_destinations_never_start_a_transfer() {
        let home = IsolatedHome::new();
        let hub = FakeHub::new(|_| advertisement());
        let other = FakeHub::new(|_| advertisement());
        let repo = pinned_repo(&home, &hub.base);
        let url = format!("{}/alice/example.git", other.base);
        let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
        assert!(super::ls_remote_refs(repo.root(), &url, false).is_none());
        let destination = home.workspace().join("missing/clone");
        assert!(super::clone(&url, &destination, &identity).is_err());
        assert!(!destination.parent().unwrap().exists());
        assert!(hub.finish().is_empty());
        assert!(other.finish().is_empty());
    }

    #[test]
    fn rewritten_http_and_push_urls_must_match_the_pinned_hub() {
        let home = IsolatedHome::new();
        let hub = FakeHub::new(|_| advertisement());
        let other = FakeHub::new(|_| advertisement());
        let repo = pinned_repo(&home, &hub.base);
        let url = format!("{}/alice/example.git", hub.base);
        let foreign = format!("{}/alice/example.git", other.base);
        repo.git(&["config", "remote.origin.pushurl", &foreign])
            .unwrap();
        assert!(super::run(&repo, &["push", "origin", "main"]).is_err());
        repo.git(&[
            "config",
            "--global",
            &format!("url.{}/.insteadOf", other.base),
            &format!("{}/", hub.base),
        ])
        .unwrap();
        assert!(super::ls_remote_refs(repo.root(), &url, false).is_none());
        assert!(super::run(&repo, &["fetch", "origin"]).is_err());
        let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
        assert!(super::clone(&url, &home.workspace().join("clone"), &identity).is_err());
        assert!(hub.finish().is_empty());
        assert!(other.finish().is_empty());
    }

    /// Credential refresh preserves an explicit push decision through branch and tag consumers.
    #[test]
    fn explicit_branch_and_tag_acceptance_survives_refresh_without_persisting() {
        const PUSH_PATH: &str = "/alice/example.git/info/refs?service=git-receive-pack";
        for tags in [false, true] {
            let home = IsolatedHome::new();
            let mut git_requests = 0;
            let hub = FakeHub::new(move |request| {
                if request.path == "/api/auth/refresh" {
                    return refreshed();
                }
                assert_eq!(request.path, PUSH_PATH);
                git_requests += 1;
                if git_requests == 1 {
                    return denied();
                }
                Reply {
                    status: 400,
                    content_type: "text/plain",
                    headers: Vec::new(),
                    body: b"synthetic transport response".to_vec(),
                }
            });
            let repo = pinned_repo(&home, &hub.base);
            repo.git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.test",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-qm",
                "transport fixture",
            ])
            .unwrap();
            repo.git(&["tag", "selected"]).unwrap();
            let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
            for accepted in [true, false] {
                let outcome = if tags {
                    crate::commands::push::push_tags_for_test(
                        &repo,
                        &["selected".into()],
                        &identity,
                        accepted,
                    )
                    .unwrap_err()
                } else {
                    super::push_for_remote(
                        &repo,
                        &["push", "origin", "HEAD:main"],
                        &identity,
                        accepted,
                    )
                    .unwrap()
                };
                assert!(!outcome.ok());
            }
            let saved = credentials::load_checked(&hub.base).unwrap().unwrap();
            assert_eq!(saved.access_token, "fake-alice-fresh-access");
            let requests = hub.finish();
            assert_eq!(requests.len(), 4);
            let refresh = &requests[1];
            assert_eq!(refresh.method, "POST");
            assert_eq!(refresh.path, "/api/auth/refresh");
            assert_eq!(refresh.header("Authorization"), None);
            assert_eq!(refresh.header("X-AgentGit-Accept-Secret-Findings"), None);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&refresh.body).unwrap(),
                serde_json::json!({"refresh_token": "fake-alice-refresh"}),
            );
            for (index, token, accepted) in [
                (0, "fake-alice-access", true),
                (2, "fake-alice-fresh-access", true),
                (3, "fake-alice-fresh-access", false),
            ] {
                let request = &requests[index];
                assert_eq!(request.method, "GET");
                assert_eq!(request.path, PUSH_PATH);
                assert_eq!(
                    request.header("Authorization"),
                    Some(format!("Bearer {token}").as_str())
                );
                assert_eq!(
                    request.header("X-AgentGit-Expected-Agent-Id"),
                    Some(AGENT_ID)
                );
                assert_eq!(
                    request.header("X-AgentGit-Accept-Secret-Findings"),
                    accepted.then_some("true")
                );
                assert!(request.body.is_empty());
            }
        }
    }

    #[test]
    fn secret_acceptance_is_explicit_and_does_not_persist_to_later_requests() {
        let home = IsolatedHome::new();
        let hub = FakeHub::new(|_| Reply {
            status: 400,
            content_type: "text/plain",
            headers: Vec::new(),
            body: b"synthetic transport response".to_vec(),
        });
        let repo = pinned_repo(&home, &hub.base);
        repo.git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "--allow-empty",
            "-qm",
            "transport fixture",
        ])
        .unwrap();
        let url = format!("{}/alice/example.git", hub.base);
        repo.git(&[
            "config",
            "--local",
            &format!("http.{url}.extraHeader"),
            "X-AgentGit-Accept-Secret-Findings: true",
        ])
        .unwrap();
        let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
        for accepted in [false, true, false] {
            let result = super::push_for_remote(
                &repo,
                &["push", "origin", "HEAD:main"],
                &identity,
                accepted,
            )
            .unwrap();
            assert!(!result.ok());
        }
        assert!(super::push_for_remote(&repo, &["fetch", "origin"], &identity, true).is_err());
        let requests = hub.finish();
        assert_eq!(requests.len(), 3);
        for (request, accepted) in requests.iter().zip([false, true, false]) {
            assert_eq!(
                request.header("X-AgentGit-Accept-Secret-Findings"),
                accepted.then_some("true")
            );
            assert_eq!(
                request.path,
                "/alice/example.git/info/refs?service=git-receive-pack"
            );
            assert_eq!(
                request.header("Authorization"),
                Some("Bearer fake-alice-access")
            );
            assert_eq!(
                request.header("X-AgentGit-Expected-Agent-Id"),
                Some(AGENT_ID)
            );
        }
    }

    #[test]
    fn repository_scoped_headers_override_inherited_headers_without_duplicates() {
        let home = IsolatedHome::new();
        let hub = FakeHub::new(|_| advertisement());
        let repo = pinned_repo(&home, &hub.base);
        let url = format!("{}/alice/example.git", hub.base);
        let key = format!("http.{url}.extraHeader");
        for value in [
            "Authorization: Bearer inherited",
            "X-AgentGit-Expected-Agent-Id: inherited",
        ] {
            repo.git(&["config", "--global", "--add", &key, value])
                .unwrap();
            repo.git(&["config", "--local", "--add", &key, value])
                .unwrap();
        }
        let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
        assert!(execute(EntryPoint::Capture, repo.root(), &url, &identity));
        // Ref probes need Git authority even when the retained transport has prepared LFS.
        let transport =
            super::TransportIdentity::new(Some(repo.root()), &["lfs", "push", "origin"], &identity)
                .unwrap();
        let refs = super::capture_transport(
            repo.root(),
            &["ls-remote", "--refs", "--", &url],
            Some(&transport),
        )
        .unwrap();
        assert_eq!(refs.trim(), format!("{FAKE_OID}\trefs/heads/main"));
        let requests = hub.finish();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_git_request(request, Some("fake-alice-access"), true);
        }
    }

    #[test]
    fn repository_scoped_redirect_refusal_overrides_inherited_redirects() {
        let home = IsolatedHome::new();
        let other = FakeHub::new(|_| advertisement());
        let destination = format!(
            "{}/alice/example.git/info/refs?service=git-upload-pack",
            other.base
        );
        let hub = FakeHub::new(move |_| Reply {
            status: 302,
            content_type: "text/plain",
            body: Vec::new(),
            headers: vec![("Location".into(), destination.clone())],
        });
        let repo = pinned_repo(&home, &hub.base);
        let url = format!("{}/alice/example.git", hub.base);
        let key = format!("http.{url}.followRedirects");
        repo.git(&["config", "--global", &key, "true"]).unwrap();
        repo.git(&["config", "--local", &key, "true"]).unwrap();
        let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
        assert!(!execute(EntryPoint::Capture, repo.root(), &url, &identity));
        let requests = hub.finish();
        assert_eq!(requests.len(), 1);
        assert_git_request(&requests[0], Some("fake-alice-access"), true);
        assert!(other.finish().is_empty());
    }

    #[test]
    fn local_clones_do_not_load_or_refresh_hub_credentials() {
        let home = IsolatedHome::new();
        let hub = FakeHub::new(|_| denied());
        let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
        let path = config::credentials_path(&hub.base).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"invalid saved identity").unwrap();
        let source = crate::domain::repo::Repo::init(&home.workspace().join("source")).unwrap();
        let destination = home.workspace().join("clone");
        let result =
            super::clone(source.root().to_str().unwrap(), &destination, &identity).unwrap();
        assert!(result.ok());
        let cloned = crate::domain::repo::Repo::at(&destination);
        assert_eq!(crate::hub::identity::read(&cloned).unwrap(), Some(identity));
        assert_eq!(std::fs::read(path).unwrap(), b"invalid saved identity");
        assert!(hub.finish().is_empty());
    }

    fn inherited_parameters(settings: &[(&str, &str)]) -> OsString {
        settings
            .iter()
            .map(|(key, value)| {
                format!(
                    "{}={}",
                    super::quote_git_parameter(key),
                    super::quote_git_parameter(value)
                )
            })
            .collect::<Vec<_>>()
            .join(" ")
            .into()
    }

    #[test]
    fn scoped_git_helper_answers_only_without_a_hub_bearer() {
        let home = IsolatedHome::new();
        let url = "https://hub.example.test/repo.git";
        for token in [Some("test-token"), None] {
            let mut child = std::process::Command::new("git")
                .args(["credential", "fill"])
                .current_dir(home.workspace())
                .env("GIT_CONFIG_COUNT", "4")
                .env("GIT_CONFIG_KEY_0", format!("credential.{url}.username"))
                .env("GIT_CONFIG_VALUE_0", "test")
                .env("GIT_CONFIG_KEY_1", format!("credential.{url}.useHttpPath"))
                .env("GIT_CONFIG_VALUE_1", "true")
                .env("GIT_CONFIG_KEY_2", format!("credential.{url}.helper"))
                .env("GIT_CONFIG_VALUE_2", "")
                .env("GIT_CONFIG_KEY_3", format!("credential.{url}.helper"))
                .env("GIT_CONFIG_VALUE_3", "!f() { cat > helper-called; grep -qx 'path=repo.git' helper-called && grep -qx 'username=test' helper-called && echo password=synthetic; }; f")
                .envs(super::transport_env_after(None, token, None, &[url.into()], false))
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn().unwrap();
            writeln!(child.stdin.take().unwrap(), "url={url}\n").unwrap();
            let output = child.wait_with_output().unwrap();
            assert_eq!(output.status.success(), token.is_none());
            assert_eq!(
                home.workspace().join("helper-called").exists(),
                token.is_none()
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line == "password=synthetic"),
                token.is_none()
            );
        }
    }

    fn configuration_values(
        home: &IsolatedHome,
        token: &str,
        url: &str,
        key: &str,
    ) -> std::process::Output {
        super::transport_command()
            .args(["config", "--null", "--get-all", key])
            .current_dir(home.workspace())
            .envs(super::transport_env_after(
                None,
                Some(token),
                Some(AGENT_ID),
                &[url.into()],
                false,
            ))
            .output()
            .unwrap()
    }

    #[test]
    fn transport_parameters_roundtrip_quoted_keys_and_values() {
        let home = IsolatedHome::new();
        let url = "https://hub.example.test/mount=one's!/alice/example.git";
        let key = format!("http.{url}.extraHeader");
        for token in [
            "",
            "plain",
            "apostrophe'and!bang",
            "space tab\tline\nslash\\",
            r#"equals=quote"dollar$backtick`"#,
            "nonascii-ä-λ",
        ] {
            let output = configuration_values(&home, token, url, &key);
            assert!(
                output.status.success(),
                "Git must parse each quoted key and value"
            );
            let expected = format!(
                "\0Authorization: Bearer {token}\0X-AgentGit-Expected-Agent-Id: {AGENT_ID}\0X-AgentGit-Operation: {}\0",
                super::operation_id()
            );
            assert_eq!(output.stdout, expected.as_bytes());
            let redirect = format!("http.{url}.followRedirects");
            assert_eq!(
                configuration_values(&home, token, url, &redirect).stdout,
                b"false\0"
            );
        }
    }

    #[test]
    fn inherited_parameters_cannot_reenable_same_origin_redirects_or_headers() {
        let home = IsolatedHome::new();
        let hub = FakeHub::new(|request| {
            if request.path == GIT_PATH {
                Reply {
                    status: 302,
                    content_type: "text/plain",
                    body: Vec::new(),
                    headers: vec![(
                        "Location".into(),
                        "/outside/example.git/info/refs?service=git-upload-pack".into(),
                    )],
                }
            } else {
                advertisement()
            }
        });
        let repo = pinned_repo(&home, &hub.base);
        let url = format!("{}/alice/example.git", hub.base);
        let redirect = format!("http.{url}.followRedirects");
        let headers = format!("http.{url}.extraHeader");
        let mut parameters = OsString::from(format!("'{redirect}=true' "));
        parameters.push(inherited_parameters(&[
            (&headers, "X-Inherited: must-not-escape"),
            (&headers, "X-AgentGit-Expected-Agent-Id: inherited"),
            ("http.userAgent", "preserved inherited agent"),
        ]));
        // The fixture's environment lock and restoration cover the inherited parameter value.
        unsafe { std::env::set_var("GIT_CONFIG_PARAMETERS", parameters) };
        let identity = RemoteIdentity::new(&hub.base, AGENT_ID).unwrap();
        assert!(!execute(EntryPoint::Capture, repo.root(), &url, &identity));
        let requests = hub.finish();
        assert_eq!(requests.len(), 1);
        assert_git_request(&requests[0], Some("fake-alice-access"), true);
        assert_eq!(requests[0].header("X-Inherited"), None);
        assert_ne!(
            requests[0].header("User-Agent"),
            Some("preserved inherited agent")
        );
    }

    #[test]
    fn injected_rewrites_do_not_change_the_requested_quoted_mount() {
        let home = IsolatedHome::new();
        let hub = FakeHub::new(|_| advertisement());
        let mount = format!("{}/mount=one's!", hub.base);
        let identity = RemoteIdentity::new(&mount, AGENT_ID).unwrap();
        credentials::save(&mount, &pair(&mount, "alice")).unwrap();
        let requested = format!("{mount}/alice/requested.git");
        let effective = format!("{mount}/alice/example.git");
        let rewrite = format!("url.{effective}.insteadOf");
        let headers = format!("http.{effective}.extraHeader");
        let redirect = format!("http.{effective}.followRedirects");
        let parameters = inherited_parameters(&[
            (&rewrite, &requested),
            (&headers, "X-Inherited: must-not-escape"),
            (&redirect, "true"),
            ("http.userAgent", "preserved inherited agent"),
        ]);
        unsafe { std::env::set_var("GIT_CONFIG_PARAMETERS", parameters) };
        assert!(execute(
            EntryPoint::Capture,
            home.workspace(),
            &requested,
            &identity
        ));
        let requests = hub.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].path,
            "/mount=one's!/alice/requested.git/info/refs?service=git-upload-pack"
        );
        assert_eq!(
            requests[0].header("Authorization"),
            Some("Bearer fake-alice-access")
        );
        assert_eq!(
            requests[0].header("X-AgentGit-Expected-Agent-Id"),
            Some(AGENT_ID)
        );
        assert_eq!(requests[0].header("X-Inherited"), None);
        assert_ne!(
            requests[0].header("User-Agent"),
            Some("preserved inherited agent")
        );
    }
}
