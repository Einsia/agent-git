//! HTTP client implementation.
//!
//! Every call to the hub goes through here, so the auth header, the timeouts and the error
//! wording exist in exactly one place.

use super::*;
use crate::Result;
use crate::infra::config;
use crate::infra::credentials;
use crate::infra::hub_authority::HubAuthority;
use anyhow::Context;
use std::time::{Duration, Instant};

#[cfg(feature = "rc")]
mod project_agent;

/// Request configuration is local even when the caller expects a network operation.
#[derive(Debug)]
pub(crate) struct RequestConfiguration;

impl std::fmt::Display for RequestConfiguration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid Hub request configuration")
    }
}

/// A response the hub answered explicitly, with an error status.
///
/// # Why the server's wording is carried through
///
/// A hardcoded explanation per status code turns 409 into "that name is taken (409). Pick
/// another name." — right for `POST /api/agents`, thoroughly misleading anywhere else, and the
/// misleading one is usually the one the user most needs to understand.
///
/// The server already puts `error` (human wording) and `kind` (a machine-readable category) in
/// the body; relaying that verbatim is more accurate than guessing the semantics client-side.
/// The status code stays in the type because it goes into the sentence the user sees.
#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    /// The server's machine-readable category: `not_found` / `conflict` / `provenance_rejected` ...
    pub kind: String,
    /// The server's human-readable wording. Empty when the body cannot be read.
    pub detail: String,
    base: String,
    remedies: Vec<Remediation>,
    /// Refs a `refs_withdrawn` refusal names; the Hub names only refs the request proposed.
    refused_refs: Vec<String>,
    /// The repository (`owner/name`) a lookup asked for, so a "not found" names it in the
    /// product's words rather than the server's.
    subject: Option<String>,
    /// The new repository a 409 `repository_choice` answer suggests.
    suggested: Option<String>,
}

/// A server recipe names a local capability; it never supplies executable arguments or routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Remediation {
    Authenticate {},
}

impl ApiError {
    /// The new repository a 409 `repository_choice` answer suggests, if this is one.
    pub(crate) fn suggested_repository(&self) -> Option<&str> {
        (self.status == 409 && self.kind == "repository_choice")
            .then_some(self.suggested.as_deref())
            .flatten()
    }

    /// A Hub refusal with `status`, for tests elsewhere in the crate.
    #[cfg(test)]
    pub(crate) fn for_test(status: u16, detail: &str) -> Self {
        Self {
            status,
            kind: String::new(),
            detail: detail.into(),
            base: "http://hub.invalid".into(),
            remedies: Vec::new(),
            refused_refs: Vec::new(),
            subject: None,
            suggested: None,
        }
    }

    pub(crate) fn base(&self) -> &str {
        &self.base
    }

    pub(crate) fn remedies(&self) -> &[Remediation] {
        &self.remedies
    }

    pub(crate) fn refused_refs(&self) -> &[String] {
        &self.refused_refs
    }

    /// The repository a lookup that met this error asked for.
    pub(crate) fn subject(&self) -> Option<&str> {
        self.subject.as_deref()
    }

    /// The Hub's name as a person reads it: its host, without the scheme or a path.
    pub(crate) fn hub_name(&self) -> &str {
        let rest = self
            .base
            .split_once("://")
            .map_or(self.base.as_str(), |(_, rest)| rest);
        rest.split('/').next().unwrap_or(rest)
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A repository that isn't found is told in one sentence naming it and the Hub. It never
        // says which of the two it is: a private repository must read exactly as a missing one
        // to an account without access, or names could be enumerated.
        if self.status == 404
            && let Some(repository) = &self.subject
        {
            return write!(
                f,
                "Repository {repository} isn't on {}, or it's private and this account can't see it.",
                self.hub_name()
            );
        }
        // Say what the server said first, then what you can do about it. The order is
        // deliberate: a status code means nothing to the user, the server's sentence does.
        let said = if self.detail.trim().is_empty() {
            format!("the hub returned HTTP {}", self.status)
        } else {
            self.detail.trim().to_string()
        };
        write!(f, "{said}")?;
        // 404 carries a special meaning in this product: a private agent must be
        // indistinguishable from "does not exist" to a user without access (otherwise agent
        // names can be enumerated), so the wording deliberately does not separate the two.
        let hint = match self.status {
            401 if self.remedies.contains(&Remediation::Authenticate {}) => {
                Some(crate::ui::login_hint(&self.base))
            }
            404 => Some(
                "it may not exist, or it may be a private repository you can't access".to_string(),
            ),
            _ => None,
        };
        if let Some(h) = hint {
            write!(f, "\n  {h}")?;
        }
        write!(f, "\n  current hub: {}", self.base)
    }
}

impl std::error::Error for ApiError {}

/// One row of the collaborator list.
///
/// Defined at module level rather than inside the method so a test can pin "this is the element
/// of a bare array".
#[derive(Deserialize)]
struct Collaborator {
    username: String,
    role: String,
}

/// The body of a hub error response. One-to-one with the hub's `infra::error::Body`.
#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    fix: serde_json::Value,
    #[serde(default)]
    refused_refs: Vec<String>,
    /// A `repository_choice` answer's suggested new repository (`owner/name`).
    #[serde(default)]
    suggested: Option<String>,
}

impl ErrorBody {
    fn remedies(&self, status: u16) -> Vec<Remediation> {
        if status != 401 || self.kind != "unauthorized" {
            return Vec::new();
        }
        self.fix
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
            .collect()
    }
}

#[derive(Clone)]
pub struct Client {
    base: String,
    credential_binding_valid: bool,
    /// The current access token.
    ///
    /// `RefCell` because every request method takes `&self`, while a 401 has to swap in a new
    /// one (refresh) in place. Changing the signature to `&mut self` forces every call site to
    /// declare mut over a mutability that is purely an internal detail.
    token: std::cell::RefCell<Option<String>>,
    /// The credentials a 401 exchanges for a new access token — **this client's own**, not the
    /// "current hub" ones. `logout --all` builds one client per hub, and the wrong refresh token
    /// misreads a live server-side session as expired. `None` = this client does not refresh
    /// (the login flow, the PAT flow).
    cred: std::cell::RefCell<Option<credentials::HubCredential>>,
    agent: ureq::Agent,
    /// Recent answers to the repository probes a publication repeats. See [`PROBE_REUSE`].
    probes: std::cell::RefCell<Probes>,
}

/// How long one client reuses a receive-pack probe or a repository lookup.
///
/// One publication asks both at several checkpoints, and the receive-pack advertisement is the
/// Hub's slowest answer for a repository with many refs. Reuse within the window cannot widen
/// authority: every upload request authenticates again and carries the expected repository
/// identity, so a revocation or a replacement inside the window is still refused at the Hub.
/// Only successful answers are kept, so a failure is always asked again.
const PROBE_REUSE: Duration = Duration::from_secs(60);

/// Repository, expected identity and secret acceptance, to when the probe answered and with what.
type ReceivePackProbes =
    std::collections::HashMap<(String, String, bool), (Instant, u16, Option<String>)>;

#[derive(Clone, Default)]
struct Probes {
    receive_pack: ReceivePackProbes,
    agents: std::collections::HashMap<(String, String), (Instant, super::RemoteAgent)>,
}

/// After a failed exchange, wait for a sibling process to persist the new pair: each wait is
/// this long ...
const REFRESH_SETTLE_STEP: Duration = Duration::from_millis(100);
/// ... and there are at most this many of them. The total has to cover the window where the
/// server has already rotated but the local write has not finished, without holding a command
/// up for long on a credential that is genuinely dead.
const REFRESH_SETTLE_POLLS: usize = 20;

/// How long one sign-in renewal may wait for the Hub's answer, whatever this client's patience
/// allows otherwise. A renewal whose answer is lost is sent again at once with the same refresh
/// token, and the Hub answers a just-replaced token with the pair it already gave only for a short
/// window after the rotation, so both attempts together must end inside that window. A deadline a
/// background client sets for itself can be shorter than a slow Hub's commit, so it never bounds a
/// renewal.
const RENEWAL_DEADLINE: Duration = Duration::from_secs(30);

/// What a sign-out's renewal of its own credential came to (see [`Client::renew_for_sign_out`]).
pub(crate) enum SignOutRenewal {
    /// The Hub answered the credential's refresh token with `pair`, the same session renewed, and
    /// `saving` says where the pair went.
    Renewed {
        pair: credentials::HubCredential,
        saving: Saving,
    },
    /// The Hub refused the refresh token, now or when it was offered before.
    Refused,
    /// Nothing that says either.
    Failed(anyhow::Error),
}

/// Where a sign-out's renewed pair went.
pub(crate) enum Saving {
    /// It replaced the credential on disk.
    Saved,
    /// The disk no longer held the credential, so the pair was not saved over what it holds.
    Replaced,
    /// Saving it failed: the pair is held nowhere but in this process.
    Failed(anyhow::Error),
}

/// What one renewal of a refresh token came to.
enum Renewal {
    /// The Hub answered with a new pair.
    Renewed(super::TokenPair),
    /// The Hub refused the refresh token and asked for a new sign-in. Sending it again changes
    /// nothing.
    Refused(anyhow::Error),
    /// No answer to read: a timeout, a dropped connection, an answer that can't be read, or a
    /// server error a gateway may have sent while the Hub went on. The Hub may have rotated.
    Unanswered(anyhow::Error),
    /// Any other answer: the token stays, and nothing is recorded about it.
    Failed(anyhow::Error),
}

/// The in-process renewal gate: one client exchanges a token at a time (see
/// [`Client::try_refresh`]).
fn refresh_gate() -> &'static std::sync::Mutex<()> {
    static GATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    &GATE
}

fn credential_matches_hub(base: &str, cred: &credentials::HubCredential) -> bool {
    HubAuthority::parse(base).is_ok_and(|authority| {
        cred.hub
            .as_deref()
            .is_some_and(|hub| authority.matches(hub))
    })
}

/// How long one request may take.
#[derive(Debug, Clone, Copy)]
enum Patience {
    /// Commands: a bounded connection, then no total deadline while the hub keeps the exchange
    /// moving, so a request takes as long as its size needs. See [`super::transport::transfer`].
    Transfer,
    /// Incidental work bounded by one total deadline, so it never makes a command feel hung.
    Deadline(Duration),
}

impl Client {
    /// Build from the environment and the credentials file. The single construction entry point.
    pub fn from_env() -> Client {
        Self::stored_hub(config::hub_url(), Patience::Transfer)
    }

    /// Build a client whose every request must finish within `timeout`.
    ///
    /// For incidental work such as the startup version nudge, which must fail fast and never
    /// make the user's command feel hung. Commands use [`Self::from_env`].
    pub fn from_env_with_timeout(timeout: Duration) -> Client {
        Self::stored_hub(config::hub_url(), Patience::Deadline(timeout))
    }

    pub(crate) fn for_stored_hub(hub: &str) -> Client {
        Self::stored_hub(hub.to_string(), Patience::Transfer)
    }

    pub(crate) fn for_stored_hub_with_timeout(hub: &str, timeout: Duration) -> Client {
        Self::stored_hub(hub.to_string(), Patience::Deadline(timeout))
    }

    fn stored_hub(base: String, patience: Patience) -> Client {
        match credentials::load_checked(&base) {
            Ok(cred) => Self::new(base, cred, patience),
            Err(_) => {
                let mut client = Self::new(base, None, patience);
                client.credential_binding_valid = false;
                client
            }
        }
    }

    fn new(base: String, cred: Option<credentials::HubCredential>, patience: Patience) -> Client {
        let base = if HubAuthority::parse(&base).is_ok() {
            base.trim().trim_end_matches('/').to_string()
        } else {
            base
        };
        let credential_binding_valid = cred
            .as_ref()
            .is_none_or(|cred| credential_matches_hub(&base, cred));
        let cred = cred.filter(|_| credential_binding_valid);
        let cfg = ureq::Agent::config_builder()
            .accept_encoding("identity")
            .user_agent(super::transport::USER_AGENT);
        // Every wait is bounded: hanging on an unresponsive hub buys nothing, and the user reads
        // it as agit being dead. A total deadline would also cut a large upload that is still
        // moving, so commands bound the connection and each wait instead.
        let cfg = match patience {
            Patience::Transfer => super::transport::transfer(cfg),
            Patience::Deadline(timeout) => cfg.timeout_global(Some(timeout)),
        };
        let cfg = cfg
            // 4xx/5xx are not transport errors: by default ureq turns a status code into
            // `Error::StatusCode`, and that variant **drops the response body** — the refusal
            // the server wrote into the body disappears with it. With it off, status codes go
            // through [`Client::decode`] and the body reaches the user.
            .http_status_as_error(false)
            .build();
        Client {
            base,
            credential_binding_valid,
            token: std::cell::RefCell::new(cred.as_ref().map(|c| c.access_token.clone())),
            cred: std::cell::RefCell::new(cred),
            agent: super::transport::agent(cfg),
            probes: Default::default(),
        }
    }

    /// Use stored access credentials for a disposable background read.
    ///
    /// A caller that can exit without joining the request must not rotate a single-use refresh
    /// token: process exit could interrupt persistence after the server invalidates the old pair.
    pub(crate) fn from_env_without_refresh(timeout: Duration) -> Client {
        let mut client = Self::from_env_with_timeout(timeout);
        *client.cred.get_mut() = None;
        client
    }

    /// A terminable privacy worker must never consume a single-use refresh credential.
    pub(crate) fn for_privacy(hub: &str) -> Client {
        let mut client =
            Self::stored_hub(hub.to_owned(), Patience::Deadline(Duration::from_secs(2)));
        *client.cred.get_mut() = None;
        client
    }

    /// [`Self::from_env_without_refresh`] for a request that must speak for the signed-in
    /// account or not be sent at all.
    ///
    /// `None` when the saved access token has expired: without a renewal the Hub refuses the
    /// token, and sending the request without it would attribute the account's own work to
    /// nobody. Signed out, the client is anonymous as usual.
    pub(crate) fn from_env_with_live_access(timeout: Duration) -> Option<Client> {
        let mut client = Self::from_env_with_timeout(timeout);
        if client.access_expired() {
            return None;
        }
        *client.cred.get_mut() = None;
        Some(client)
    }

    /// A named hub plus a whole credential: requests carry its access token, and a 401 renews
    /// with its own refresh token and stores the new pair back under **its** hub.
    pub fn for_credential(hub: &str, cred: &credentials::HubCredential) -> Client {
        Self::new(hub.to_string(), Some(cred.clone()), Patience::Transfer)
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// A named hub with no credentials (the constructor for the browser / device login flow).
    pub fn for_hub(hub: &str) -> Client {
        Self::new(hub.to_string(), None, Patience::Transfer)
    }

    /// [`Self::for_hub`] whose every request must finish within `timeout`.
    pub(crate) fn for_hub_with_timeout(hub: &str, timeout: Duration) -> Client {
        Self::new(hub.to_string(), None, Patience::Deadline(timeout))
    }

    /// A named hub plus a ready-made token (the constructor for `login --with-token`).
    pub fn for_hub_with_token(hub: &str, token: &str) -> Client {
        let c = Self::for_hub(hub);
        if HubAuthority::parse(hub).is_ok() {
            *c.token.borrow_mut() = Some(token.to_string());
        }
        c
    }

    /// [`Self::for_hub_with_token`] whose every request must finish within `timeout`. The token
    /// is used as it stands and never renewed.
    pub(crate) fn for_hub_with_token_and_timeout(
        hub: &str,
        token: &str,
        timeout: Duration,
    ) -> Client {
        let c = Self::for_hub_with_timeout(hub, timeout);
        if HubAuthority::parse(hub).is_ok() {
            *c.token.borrow_mut() = Some(token.to_string());
        }
        c
    }

    /// Exchange a PAT for a proper pair of session tokens.
    pub fn login_with_pat(&self, pat: &str) -> Result<LoginResponse> {
        self.post_public("api/auth/login", &serde_json::json!({ "token": pat }))
    }

    pub fn has_token(&self) -> bool {
        self.token.borrow().is_some()
    }

    /// Reports use the identity renewed by this client, not a concurrent account switch on disk.
    pub(crate) fn credential_snapshot(&self) -> Option<credentials::HubCredential> {
        self.cred.borrow().clone()
    }

    /// Namespace shortcuts and request tokens must use the same loaded credential identity.
    pub(crate) fn credential_username(&self) -> Option<String> {
        self.cred
            .borrow()
            .as_ref()
            .map(|cred| cred.username.clone())
    }

    pub(crate) fn checked_access_token(&self) -> Result<Option<String>> {
        self.ensure_destination()?;
        Ok(self.token.borrow().clone())
    }

    pub(crate) fn access_expired(&self) -> bool {
        self.cred
            .borrow()
            .as_ref()
            .is_some_and(credentials::HubCredential::access_expired)
    }

    fn ensure_destination(&self) -> Result<()> {
        let check = || -> Result<()> {
            HubAuthority::parse(&self.base)?;
            anyhow::ensure!(
                self.credential_binding_valid,
                "credentials do not belong to the selected Hub"
            );
            Ok(())
        };
        check().context(RequestConfiguration)
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{}", self.base, path.trim_start_matches('/'))
    }

    pub(super) fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.get_expected(path, None)
    }

    pub(super) fn get_expected<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        expected_agent_id: Option<&str>,
    ) -> Result<T> {
        self.get_with(path, expected_agent_id, &[])
    }

    /// [`Self::get_expected`] that also sends `headers`.
    pub(super) fn get_with<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        expected_agent_id: Option<&str>,
        headers: &[(&str, &str)],
    ) -> Result<T> {
        self.with_retry(path, |t| {
            let mut req = self.agent.get(self.url(path));
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            if let Some(id) = expected_agent_id {
                req = req
                    .config()
                    .max_redirects(0)
                    .build()
                    .header(super::identity::EXPECTED_AGENT_ID_HEADER, id)
                    .header("Cache-Control", "no-store");
            }
            if !path.trim_start_matches('/').starts_with("api/auth/") {
                req = req.header("Accept-Encoding", "gzip");
            }
            if let Some(t) = t {
                req = req.header("Authorization", &format!("Bearer {t}"));
            }
            req.call()
        })
    }

    pub(super) fn post<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        // A change this client makes must be visible to its next probe.
        self.forget_probes();
        self.post_expected(path, body, None)
    }

    pub(super) fn post_expected<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        expected_agent_id: Option<&str>,
    ) -> Result<T> {
        // A change this client makes must be visible to its next probe.
        self.forget_probes();
        self.post_with(path, body, expected_agent_id, &[])
    }

    /// [`Self::post_expected`] that also sends `headers`.
    fn post_with<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        expected_agent_id: Option<&str>,
        headers: &[(&str, &str)],
    ) -> Result<T> {
        self.with_retry(path, |t| {
            let mut req = self.agent.post(self.url(path));
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            if let Some(id) = expected_agent_id {
                req = req
                    .config()
                    .max_redirects(0)
                    .build()
                    .header(super::identity::EXPECTED_AGENT_ID_HEADER, id);
            }
            if let Some(t) = t {
                req = req.header("Authorization", &format!("Bearer {t}"));
            }
            req.send_json(body)
        })
    }

    /// Content-key replies remain request-scoped and cannot opt into shared or persistent caches.
    pub(super) fn post_private<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        expected_agent_id: &str,
    ) -> Result<T> {
        // A change this client makes must be visible to its next probe.
        self.forget_probes();
        let uri: http::Uri = self
            .base
            .parse()
            .context("invalid private request destination")?;
        anyhow::ensure!(
            uri.scheme_str() == Some("https")
                || (uri.scheme_str() == Some("http")
                    && uri.host().is_some_and(|host| host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback()))),
            "content-key delivery requires HTTPS"
        );
        anyhow::ensure!(
            self.has_token(),
            "content-key delivery requires authentication"
        );
        self.with_retry_checked(
            path,
            |token| {
                let mut request = self
                    .agent
                    .post(self.url(path))
                    .config()
                    .max_redirects(0)
                    .build()
                    .header(super::identity::EXPECTED_AGENT_ID_HEADER, expected_agent_id)
                    .header("Cache-Control", "no-store");
                if let Some(token) = token {
                    request = request.header("Authorization", &format!("Bearer {token}"));
                }
                request.send_json(body)
            },
            |response| {
                let directives: Vec<_> = response
                    .headers()
                    .get_all("Cache-Control")
                    .iter()
                    .filter_map(|value| value.to_str().ok())
                    .flat_map(|value| value.split(','))
                    .map(|value| value.trim().to_ascii_lowercase())
                    .collect();
                anyhow::ensure!(
                    directives.iter().any(|value| value == "private")
                        && directives.iter().any(|value| value == "no-store")
                        && !directives.iter().any(|value| value == "public"),
                    "content-key response must declare private, no-store"
                );
                Ok(())
            },
        )
    }

    /// Retry an unauthorized request after renewing or adopting saved credentials.
    /// Renewal failures retain their own cause, and a rejected retry is returned to the
    /// caller without another exchange.
    fn with_retry<T, F>(&self, path: &str, send: F) -> Result<T>
    where
        T: serde::de::DeserializeOwned,
        F: Fn(Option<&str>) -> std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    {
        self.with_retry_checked(path, send, |_| Ok(()))
    }

    fn with_retry_checked<T, F, C>(&self, path: &str, send: F, check: C) -> Result<T>
    where
        T: serde::de::DeserializeOwned,
        F: Fn(Option<&str>) -> std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
        C: Fn(&ureq::http::Response<ureq::Body>) -> Result<()>,
    {
        crate::telemetry::allow_uploads();
        crate::telemetry::measure(crate::telemetry::Operation::HubRequest, || {
            self.with_retry_telemetry_inner(path, send, check)
        })
    }

    fn with_retry_telemetry_inner<T, F, C>(&self, path: &str, send: F, check: C) -> Result<T>
    where
        T: serde::de::DeserializeOwned,
        F: Fn(Option<&str>) -> std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
        C: Fn(&ureq::http::Response<ureq::Body>) -> Result<()>,
    {
        let resp = self.send_with_refresh(path, send)?;
        if resp.status().is_success() {
            check(&resp)?;
        }
        self.decode(resp, path)
    }

    fn send_with_refresh<F>(&self, path: &str, send: F) -> Result<ureq::http::Response<ureq::Body>>
    where
        F: Fn(Option<&str>) -> std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    {
        self.ensure_destination()?;
        let mut resp = {
            let t = self.token.borrow();
            send(t.as_deref())
        }
        .map_err(|e| self.explain(e, path))?;

        // A status code is no longer a transport error (see why `from_env` turns
        // `http_status_as_error` off), so the 401 is tested here and not in the `Err` arm.
        if resp.status() == 401 && self.try_refresh()? {
            let t = self.token.borrow();
            resp = send(t.as_deref()).map_err(|e| self.explain(e, path))?;
        }

        Ok(resp)
    }

    /// Turn the response into a result: a non-2xx becomes an [`ApiError`] carrying the
    /// server's wording.
    fn decode<T: serde::de::DeserializeOwned>(
        &self,
        resp: ureq::http::Response<ureq::Body>,
        path: &str,
    ) -> Result<T> {
        if !resp.status().is_success() {
            return Err(self.api_error(resp, path));
        }
        super::json_response::read::<T>(resp)
            .with_context(|| format!("the JSON returned by hub {path} could not be parsed"))
    }

    /// A request that only cares whether it succeeded (DELETE / logout).
    fn expect_ok(&self, resp: ureq::http::Response<ureq::Body>, path: &str) -> Result<()> {
        if resp.status().is_success() {
            return Ok(());
        }
        Err(self.api_error(resp, path))
    }

    fn api_error(&self, resp: ureq::http::Response<ureq::Body>, path: &str) -> anyhow::Error {
        let status = resp.status().as_u16();
        // Left empty when the body cannot be read (not JSON, rewritten by a proxy). Display
        // then falls back to "the hub returned HTTP <code>" — imprecise, but more honest than
        // inventing an explanation.
        let (kind, detail, remedies, refused_refs, suggested) =
            match super::json_response::read::<ErrorBody>(resp) {
                Ok(b) => {
                    let remedies = b.remedies(status);
                    (b.kind, b.error, remedies, b.refused_refs, b.suggested)
                }
                Err(_) => (
                    String::new(),
                    format!("the hub returned HTTP {status} ({path})"),
                    Vec::new(),
                    Vec::new(),
                    None,
                ),
            };
        anyhow::Error::new(ApiError {
            status,
            kind,
            detail,
            base: self.base.clone(),
            remedies,
            refused_refs,
            subject: None,
            suggested,
        })
    }

    /// Exchange for a new access token on demand.
    ///
    /// For [`super::git`]: a git subprocess that hits a 401 cannot go through `with_retry`
    /// itself (it sends no HTTP request, it only gets a header injected), so it needs an
    /// explicit entry point.
    pub fn refresh_access(&self) -> Result<bool> {
        self.try_refresh()
    }

    /// Renew this client's credential for a sign-out, which deletes a credential only once the
    /// Hub has settled its session. Only the credential's own refresh token is offered, even when
    /// this computer's clock counts it as expired, since only the Hub's refusal shows the session
    /// is over; one the Hub refused before is not offered again. Unlike a request's renewal, no
    /// pair is taken from disk in its place: a pair saved there meanwhile may be another sign-in
    /// to the same account, and nothing shows it continues this session.
    pub(crate) fn renew_for_sign_out(&self) -> SignOutRenewal {
        let Some(cred) = self.cred.borrow().clone() else {
            return SignOutRenewal::Failed(anyhow::anyhow!("no saved sign-in to renew"));
        };
        if let Err(error) = self.ensure_destination() {
            return SignOutRenewal::Failed(error);
        }
        if cred.refused() {
            return SignOutRenewal::Refused;
        }
        // Renewals take turns with every other client's (see [`Client::try_refresh`]).
        let _gate = refresh_gate().lock().unwrap_or_else(|e| e.into_inner());
        let _process_gate = match credentials::refresh_guard(&self.base) {
            Ok(guard) => guard,
            Err(error) => return SignOutRenewal::Failed(error),
        };
        match self.renew(&cred.refresh_token) {
            Renewal::Renewed(pair) => {
                let fresh = credentials::HubCredential {
                    access_token: pair.access_token,
                    access_expires_at: pair.access_expires_at,
                    refresh_token: pair.refresh_token,
                    refresh_expires_at: pair.refresh_expires_at,
                    ..cred.clone()
                };
                match credentials::save_refreshed(&self.base, &cred, &fresh) {
                    Ok(Some(saved)) => SignOutRenewal::Renewed {
                        pair: saved,
                        saving: Saving::Saved,
                    },
                    Ok(None) => SignOutRenewal::Renewed {
                        pair: fresh,
                        saving: Saving::Replaced,
                    },
                    Err(error) => SignOutRenewal::Renewed {
                        pair: fresh,
                        saving: Saving::Failed(error),
                    },
                }
            }
            Renewal::Refused(_) => {
                let _ = credentials::record_refused(&self.base, &cred);
                SignOutRenewal::Refused
            }
            Renewal::Unanswered(error) | Renewal::Failed(error) => SignOutRenewal::Failed(error),
        }
    }

    /// Exchange the refresh token for a new pair and persist it. Returns whether it worked.
    ///
    /// Refresh credentials are single-use. Processes hold the authority's renewal lock until
    /// persistence completes, then adopt the saved successor before spending a token.
    /// An adopted access token may itself be expired and still require renewal.
    fn try_refresh(&self) -> Result<bool> {
        let Some(mut cred) = self.cred.borrow().clone() else {
            return Ok(false);
        };
        if self.ensure_destination().is_err() || !credential_matches_hub(&self.base, &cred) {
            return Ok(false);
        }
        // One client renews at a time in-process: latecomers wait outside the gate, and by the
        // time they get in the one that went first has persisted the new pair, so they adopt
        // it — two clients never spend the same single-use refresh token.
        let _gate = refresh_gate().lock().unwrap_or_else(|e| e.into_inner());
        if !cred.renewable() {
            if !self.adopt_newer_from_disk(&cred).unwrap_or(false) {
                return Ok(false);
            }
            cred = self.cred.borrow().clone().expect("adopted credential");
            if !cred.access_expired() {
                return Ok(true);
            }
        }
        let _process_gate = credentials::refresh_guard(&self.base)?;
        match self.adopt_newer_from_disk(&cred) {
            Ok(true) => {
                cred = self.cred.borrow().clone().expect("adopted credential");
                if !cred.access_expired() {
                    return Ok(true);
                }
            }
            Ok(false) => {}
            Err(_) => return Ok(false),
        }
        if !cred.renewable() {
            return Ok(false);
        }

        let pair = match self.renew(&cred.refresh_token) {
            Renewal::Renewed(pair) => pair,
            Renewal::Refused(error) => {
                if self.wait_for_a_sibling_to_land(&cred) {
                    return Ok(true);
                }
                // Unrecorded, the next command asks again and is refused again; the refusal is
                // what this command reports either way.
                let _ = credentials::record_refused(&self.base, &cred);
                return Err(error);
            }
            Renewal::Unanswered(error) | Renewal::Failed(error) => {
                if self.wait_for_a_sibling_to_land(&cred) {
                    return Ok(true);
                }
                return Err(error);
            }
        };

        let fresh = credentials::HubCredential {
            account_id: cred.account_id.clone(),
            username: cred.username.clone(),
            email: cred.email.clone(),
            hub: cred.hub.clone(),
            access_token: pair.access_token.clone(),
            access_expires_at: pair.access_expires_at,
            refresh_token: pair.refresh_token,
            refresh_expires_at: pair.refresh_expires_at,
        };
        let saved = match credentials::save_refreshed(&self.base, &cred, &fresh) {
            Ok(Some(saved)) => saved,
            Ok(None) => return Ok(self.adopt_newer_from_disk(&cred).unwrap_or(false)),
            Err(error) => return Err(error.context("cannot save renewed Hub credentials")),
        };
        *self.token.borrow_mut() = Some(saved.access_token.clone());
        *self.cred.borrow_mut() = Some(saved);
        Ok(true)
    }

    /// If the credentials on disk for this hub are newer than `ours` (a different access token,
    /// refresh not yet expired), switch to them and return true. This holds only for clients
    /// allowed to renew — a bare-token client never gets here.
    ///
    /// **It must be the same account.** The user may have signed in to the same hub as another
    /// account just as this 401 arrived; that pair on disk is also "newer and valid", but
    /// replaying the original request with it puts a different principal behind something the
    /// user started under another identity.
    fn adopt_newer_from_disk(&self, ours: &credentials::HubCredential) -> Result<bool> {
        anyhow::ensure!(
            credential_matches_hub(&self.base, ours),
            "credentials do not belong to the selected Hub"
        );
        let disk = credentials::load_checked(&self.base)?
            .ok_or_else(|| anyhow::anyhow!("the saved Hub credentials are no longer available"))?;
        anyhow::ensure!(
            credential_matches_hub(&self.base, &disk)
                && disk.username == ours.username
                && (ours.account_id.is_none() || disk.account_id == ours.account_id),
            "the saved Hub identity changed"
        );
        if disk.access_token == ours.access_token || !disk.renewable() {
            return Ok(false);
        }
        *self.token.borrow_mut() = Some(disk.access_token.clone());
        *self.cred.borrow_mut() = Some(disk);
        Ok(true)
    }

    /// Where a failed exchange of our own converges: a refresh token is single-use, and the
    /// commonest reason an exchange fails is that **another process** just spent it while the
    /// new pair is not written to disk yet. This waits for that write, bounded — adopt it if it
    /// lands, admit failure only if it does not. The bound is [`REFRESH_SETTLE_POLLS`] ×
    /// [`REFRESH_SETTLE_STEP`]; sibling clients inside this process never get here, they are
    /// already serialized outside [`refresh_gate`].
    fn wait_for_a_sibling_to_land(&self, ours: &credentials::HubCredential) -> bool {
        for _ in 0..REFRESH_SETTLE_POLLS {
            match self.adopt_newer_from_disk(ours) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => return false,
            }
            std::thread::sleep(REFRESH_SETTLE_STEP);
        }
        false
    }

    /// Exchanges `refresh_token` for a new pair, sending it once more at once when no answer comes:
    /// the Hub may have rotated, and within its window it answers the same token with the same
    /// pair. The token is kept until a pair arrives. Each attempt is bounded by
    /// [`RENEWAL_DEADLINE`].
    fn renew(&self, refresh_token: &str) -> Renewal {
        const PATH: &str = "api/auth/refresh";
        if let Err(error) = self.ensure_destination() {
            return Renewal::Failed(error);
        }
        let body = serde_json::json!({ "refresh_token": refresh_token });
        let attempt = || {
            self.forget_probes();
            crate::telemetry::allow_uploads();
            let mut outcome = None;
            // The refresh endpoint carries no auth header — the access token is the expired one.
            let _ = crate::telemetry::measure(crate::telemetry::Operation::HubRequest, || {
                let renewal = match self
                    .agent
                    .post(self.url(PATH))
                    .config()
                    .timeout_global(Some(RENEWAL_DEADLINE))
                    .build()
                    .send_json(&body)
                {
                    Err(error) => Renewal::Unanswered(self.explain(error, PATH)),
                    Ok(resp) if resp.status() == 401 => {
                        let error = self.api_error(resp, PATH);
                        // Only the Hub's own refusal ends the sign-in; a 401 that does not ask
                        // for a new sign-in may come from something in front of the Hub.
                        if error.downcast_ref::<ApiError>().is_some_and(|api| {
                            api.remedies().contains(&Remediation::Authenticate {})
                        }) {
                            Renewal::Refused(error)
                        } else {
                            Renewal::Failed(error)
                        }
                    }
                    Ok(resp) if resp.status().is_server_error() => {
                        Renewal::Unanswered(self.api_error(resp, PATH))
                    }
                    Ok(resp) if !resp.status().is_success() => {
                        Renewal::Failed(self.api_error(resp, PATH))
                    }
                    Ok(resp) => match super::json_response::read::<super::TokenPair>(resp) {
                        Ok(pair) => Renewal::Renewed(pair),
                        Err(error) => Renewal::Unanswered(error.context(format!(
                            "the JSON returned by hub {PATH} could not be parsed"
                        ))),
                    },
                };
                let landed = matches!(renewal, Renewal::Renewed(_));
                outcome = Some(renewal);
                if landed { Ok(()) } else { Err(()) }
            });
            outcome.expect("the attempt ran")
        };
        match attempt() {
            Renewal::Unanswered(_) => attempt(),
            renewal => renewal,
        }
    }

    /// The decision, so that "this call is deliberately unauthenticated" is visible in the code.
    pub fn post_public<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        // A change this client makes must be visible to its next probe.
        self.forget_probes();
        crate::telemetry::allow_uploads();
        crate::telemetry::measure(crate::telemetry::Operation::HubRequest, || {
            self.post_public_telemetry_inner(path, body)
        })
    }

    fn post_public_telemetry_inner<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.ensure_destination()?;
        let resp = self
            .agent
            .post(self.url(path))
            .send_json(body)
            .map_err(|e| self.explain(e, path))?;
        self.decode(resp, path)
    }

    fn delete(&self, path: &str) -> Result<()> {
        // A change this client makes must be visible to its next probe.
        self.forget_probes();
        self.delete_inner(path, None)
    }

    fn delete_expected(&self, path: &str, expected_agent_id: &str) -> Result<()> {
        self.delete_inner(path, Some(expected_agent_id))
    }

    fn delete_inner(&self, path: &str, expected_agent_id: Option<&str>) -> Result<()> {
        self.send_expecting_success(path, |token| {
            let mut req = self.agent.delete(self.url(path));
            if let Some(expected_agent_id) = expected_agent_id {
                req = req.header(super::identity::EXPECTED_AGENT_ID_HEADER, expected_agent_id);
            }
            if let Some(token) = token {
                req = req.header("Authorization", &format!("Bearer {token}"));
            }
            req.call()
        })
    }

    /// A POST whose success carries no body (`204 No Content`), which [`Self::post`] would fail
    /// to decode as JSON.
    fn post_expecting_success<B: serde::Serialize>(&self, path: &str, body: &B) -> Result<()> {
        self.send_expecting_success(path, |token| {
            let mut req = self.agent.post(self.url(path));
            if let Some(token) = token {
                req = req.header("Authorization", &format!("Bearer {token}"));
            }
            req.send_json(body)
        })
    }

    /// A request that only cares whether it succeeded. A 401 renews the token once and retries,
    /// like [`Self::with_retry`].
    fn send_expecting_success<F>(&self, path: &str, send: F) -> Result<()>
    where
        F: Fn(Option<&str>) -> std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    {
        crate::telemetry::allow_uploads();
        crate::telemetry::measure(crate::telemetry::Operation::HubRequest, || {
            self.send_expecting_success_telemetry_inner(path, send)
        })
    }

    fn send_expecting_success_telemetry_inner<F>(&self, path: &str, send: F) -> Result<()>
    where
        F: Fn(Option<&str>) -> std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    {
        self.ensure_destination()?;
        let mut resp = {
            let token = self.token.borrow();
            send(token.as_deref())
        }
        .map_err(|e| self.explain(e, path))?;
        if resp.status() == 401 && self.try_refresh()? {
            let token = self.token.borrow();
            resp = send(token.as_deref()).map_err(|e| self.explain(e, path))?;
        }
        self.expect_ok(resp, path)
    }

    fn patch<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        // A change this client makes must be visible to its next probe.
        self.forget_probes();
        self.with_retry(path, |t| {
            let mut req = self.agent.patch(self.url(path));
            if let Some(t) = t {
                req = req.header("Authorization", &format!("Bearer {t}"));
            }
            req.send_json(body)
        })
    }

    pub(super) fn put<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        // A change this client makes must be visible to its next probe.
        self.forget_probes();
        self.with_retry(path, |t| {
            let mut req = self.agent.put(self.url(path));
            if let Some(t) = t {
                req = req.header("Authorization", &format!("Bearer {t}"));
            }
            req.send_json(body)
        })
    }

    // ── Month summaries ────────────────────────────────────────────

    fn month_path(org: &str, month: &str) -> String {
        format!(
            "api/orgs/{}/activity/months/{}",
            urlencode(org),
            urlencode(month)
        )
    }

    /// The caller's own month in `org`; `None` while it was never built.
    pub fn month(&self, org: &str, month: &str) -> Result<Option<serde_json::Value>> {
        match self.get(&Self::month_path(org, month)) {
            Ok(view) => Ok(Some(view)),
            Err(error)
                if error
                    .downcast_ref::<ApiError>()
                    .is_some_and(|api| api.status == 404) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Asks the Hub to build, or rebuild, the caller's own month in `org`.
    pub fn month_build(&self, org: &str, month: &str) -> Result<serde_json::Value> {
        self.post(&Self::month_path(org, month), &serde_json::json!({}))
    }

    /// Puts the caller's own text on the section of repository `repository_id` in their month,
    /// naming the sessions it was written from and the section `version` their draft read. The
    /// Hub refuses it with 409 when the section changed since.
    pub fn month_put_authored(
        &self,
        org: &str,
        month: &str,
        repository_id: &str,
        version: &str,
        text: &str,
        sources: &[String],
    ) -> Result<serde_json::Value> {
        self.put(
            &format!(
                "{}/sections/{}/author",
                Self::month_path(org, month),
                urlencode(repository_id)
            ),
            &serde_json::json!({ "text": text, "sources": sources, "version": version }),
        )
    }

    // ── PR ─────────────────────────────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    pub fn pr_create(
        &self,
        to_owner: &str,
        to_name: &str,
        from_owner: &str,
        from_name: &str,
        expected_source_agent_id: &str,
        branch: &str,
        source_head: &str,
        target_branch: &str,
        message: Option<&str>,
    ) -> Result<super::Pr> {
        self.post(
            &format!("api/agents/{to_owner}/{to_name}/prs"),
            &pr_create_request(
                from_owner,
                from_name,
                expected_source_agent_id,
                branch,
                source_head,
                target_branch,
                message,
            ),
        )
    }

    pub fn pr_list(&self, owner: &str, name: &str) -> Result<Vec<super::Pr>> {
        self.get(&format!("api/agents/{owner}/{name}/prs"))
    }

    pub fn pr_get(&self, id: u64) -> Result<super::Pr> {
        self.get(&format!("api/prs/{id}"))
    }

    pub fn pr_merge(&self, id: u64, adopt: Option<&str>) -> Result<super::PrMergeResponse> {
        self.post(
            &format!("api/prs/{id}/merge"),
            &serde_json::json!({ "adopt": adopt }),
        )
    }

    // ── repo governance ────────────────────────────────────────────

    /// Change visibility (owner only).
    pub fn set_visibility(
        &self,
        owner: &str,
        name: &str,
        public: bool,
        expected_agent_id: &str,
    ) -> Result<()> {
        let _: serde_json::Value = self.patch(
            &format!("api/agents/{owner}/{name}"),
            &serde_json::json!({
                "visibility": if public { "public" } else { "private" },
                "expected_agent_id": expected_agent_id,
            }),
        )?;
        Ok(())
    }

    /// The pre-publish scan.
    ///
    /// `expected_agent_id` is the immutable identity, not a slug: `owner/name` can be deleted
    /// and rebuilt under the same name, and what this command makes public is **the object the
    /// local checkout points at**. Without it, the scan and the publish that follows land on a
    /// different repo of the same name — a GET precheck cannot close that window, the test has
    /// to travel with the request into the server's own lock.
    pub fn prepare_public_visibility(
        &self,
        owner: &str,
        name: &str,
        expected_agent_id: &str,
    ) -> Result<super::PreparePublicResponse> {
        self.post(
            &format!("api/agents/{owner}/{name}/visibility/public/prepare"),
            &serde_json::json!({ "expected_agent_id": expected_agent_id }),
        )
    }

    /// Confirm and go public. `expected_agent_id` has the same source as in prepare; the
    /// reasoning is there.
    pub fn confirm_public_visibility(
        &self,
        owner: &str,
        name: &str,
        intent_id: &str,
        confirmation: &str,
        accept_secret_findings: bool,
        expected_agent_id: &str,
    ) -> Result<super::RemoteAgent> {
        self.post(
            &format!("api/agents/{owner}/{name}/visibility/public/confirm"),
            &serde_json::json!({
                "intent_id": intent_id,
                "confirmation": confirmation,
                "accept_secret_findings": accept_secret_findings,
                "expected_agent_id": expected_agent_id,
            }),
        )
    }

    /// Rename on the remote (carries the far side's human wording when the server does not
    /// support it).
    pub fn rename_agent(
        &self,
        owner: &str,
        name: &str,
        new_name: &str,
        expected_agent_id: &str,
    ) -> Result<()> {
        let _: serde_json::Value = self.patch(
            &format!("api/agents/{owner}/{name}"),
            &serde_json::json!({
                "name": new_name,
                "expected_agent_id": expected_agent_id,
            }),
        )?;
        Ok(())
    }

    /// Delete on the remote.
    pub fn delete_agent(&self, owner: &str, name: &str, expected_agent_id: &str) -> Result<()> {
        self.delete_expected(&format!("api/agents/{owner}/{name}"), expected_agent_id)
    }

    /// The collaborator list. Returns (user, role).
    ///
    /// The server answers with a **bare array**, not `{"collaborators": [...]}`. Decoding one
    /// wrapper layer too many makes `agit repo collab list` report "invalid type: map, expected
    /// a sequence" — serde's internal wording, which never mentions collaborators at all.
    pub fn list_collaborators(&self, owner: &str, name: &str) -> Result<Vec<(String, String)>> {
        let rows: Vec<Collaborator> =
            self.get(&format!("api/agents/{owner}/{name}/collaborators"))?;
        Ok(rows.into_iter().map(|c| (c.username, c.role)).collect())
    }

    pub fn add_collaborator(
        &self,
        owner: &str,
        name: &str,
        user: &str,
        role: &str,
        expected_agent_id: &str,
    ) -> Result<()> {
        let _: serde_json::Value = self.put(
            &format!("api/agents/{owner}/{name}/collaborators/{user}"),
            &serde_json::json!({
                "role": role,
                "expected_agent_id": expected_agent_id,
            }),
        )?;
        Ok(())
    }

    pub fn remove_collaborator(
        &self,
        owner: &str,
        name: &str,
        user: &str,
        expected_agent_id: &str,
    ) -> Result<()> {
        self.delete_expected(
            &format!("api/agents/{owner}/{name}/collaborators/{user}"),
            expected_agent_id,
        )
    }

    /// Mint an invitation link (owners only; anyone else gets the same 404 as a missing repo).
    ///
    /// `session_id` is the session the link opens, when it opens one; the Hub counts the
    /// invitation against that session. A Hub that does not know the field ignores it.
    pub fn create_invitation(
        &self,
        owner: &str,
        name: &str,
        role: &str,
        expected_agent_id: &str,
        session_id: Option<&str>,
    ) -> Result<super::CreatedInvitation> {
        self.post(
            &format!("api/agents/{owner}/{name}/invitations"),
            &invitation_request(role, expected_agent_id, session_id),
        )
    }

    /// How many sessions `owner/name` holds, by who started them.
    pub fn session_authors(&self, owner: &str, name: &str) -> Result<super::SessionAuthors> {
        self.get(&format!("api/agents/{owner}/{name}/sessions/authors"))
    }

    /// Record that this process starts work from a session: `receipt` names the repository,
    /// the source session and commit, and whether the work continues that line or forks it.
    /// The Hub decides whether the caller reuses someone else's session.
    pub fn record_session_reuse(&self, receipt: &super::reuse::SessionReuse) -> Result<()> {
        self.post_expecting_success(
            &format!(
                "api/agents/{}/{}/sessions/{}/reuses",
                receipt.owner(),
                receipt.name(),
                receipt.session_id()
            ),
            &session_reuse_request(receipt, super::git::operation_id()),
        )
    }

    /// Translate a **transport-layer** error into something useful to the user.
    ///
    /// Only unreachable, timed out and TLS problems are left — status codes go through
    /// [`Client::api_error`]. A raw `ureq` error ("Connection refused") gives the user nothing
    /// to act on; what they need is which address they are connecting to and how to change it.
    fn explain(&self, e: ureq::Error, path: &str) -> anyhow::Error {
        use ureq::Timeout;
        let idle = super::transport::IDLE_TIMEOUT.as_secs();
        match e {
            ureq::Error::Timeout(Timeout::SendRequest | Timeout::SendBody) => anyhow::anyhow!(
                "hub {} stopped accepting the request to {path} for {idle}s; nothing more was \
                 sent. Check the network, then retry.",
                self.base
            ),
            ureq::Error::Timeout(Timeout::RecvResponse | Timeout::RecvBody) => anyhow::anyhow!(
                "hub {} sent nothing for {idle}s while answering {path}. The request may still \
                 complete on the hub; check its effect before retrying.",
                self.base
            ),
            ureq::Error::Timeout(Timeout::Global | Timeout::PerCall) => anyhow::anyhow!(
                "hub {} did not answer {path} before the timeout this check allows",
                self.base
            ),
            e => anyhow::anyhow!(
                "cannot reach hub {}: {e}\n  \
                 Is the hub running? Point AGIT_HUB_URL at another address.",
                self.base
            ),
        }
    }

    // ── API ─────────────────────────────────────────────────────────

    pub fn health(&self) -> Result<Health> {
        self.get("api/health")
    }

    /// The push bounds this hub enforces; see [`super::PushLimits`].
    pub fn push_limits(&self) -> Result<super::PushLimits> {
        self.get::<super::HubConfig>("api/hub/config")?
            .push_limits()
    }

    /// The configuration this Hub publishes.
    pub(crate) fn hub_config(&self) -> Result<super::HubConfig> {
        self.get::<super::HubConfig>("api/hub/config")
    }

    /// Whether this Hub accepts this client's declaration that it ran the carried-record proof. An
    /// unreadable configuration counts as no.
    pub fn accepts_carried_records_proof(&self) -> bool {
        self.get::<super::HubConfig>("api/hub/config")
            .is_ok_and(|config| config.accepts_carried_records_proof())
    }

    /// [`Self::post_expected`] that also sends `headers`.
    pub(super) fn post_expected_with<B: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        expected_agent_id: Option<&str>,
        headers: &[(&str, &str)],
    ) -> Result<T> {
        self.forget_probes();
        self.post_with(path, body, expected_agent_id, headers)
    }

    /// Whether this Hub takes `planned_refs` on a publication preview. An older one refuses the
    /// field outright, so an unreadable configuration counts as no.
    pub fn accepts_planned_refs(&self) -> bool {
        self.get::<super::HubConfig>("api/hub/config")
            .is_ok_and(|config| config.accepts_planned_refs())
    }

    /// "What the newest version is right now" — the source for self-upgrade. A failure must not
    /// block the main flow: the caller decides whether this Err is swallowed (an incidental
    /// hint) or propagated (agit upgrade).
    pub fn cli_version(&self) -> Result<CliVersion> {
        self.get("api/cli/version")
    }

    pub fn reachable(&self) -> bool {
        self.health().is_ok()
    }

    /// "Who this token is on the server" — the one call that exists only to verify credentials.
    ///
    /// `health` is a public endpoint: a forged or revoked token still gets a 200 out of it. Only
    /// an endpoint that requires authentication can answer whether the credentials are still
    /// valid.
    pub fn me(&self) -> Result<super::Me> {
        let me: super::Me = self.get("api/auth/me")?;
        let expected = self.cred.borrow().clone();
        if let (Some(expected), Some(account_id)) = (expected, me.account_id.as_deref())
            && credentials::save_verified_account(&self.base, &expected, account_id)
                .unwrap_or(false)
        {
            let mut verified = expected;
            verified.account_id = Some(account_id.to_owned());
            *self.cred.borrow_mut() = Some(verified);
            crate::telemetry::account_saved(&self.base, Some(account_id));
        }
        Ok(me)
    }

    /// Whether `<owner>/<name>` can be pushed to.
    ///
    /// It asks the first step of a push — `info/refs?service=git-receive-pack` — which already
    /// has to pass the hub's write gate (an org owner, a member writing through the organization's
    /// base permission and a person granted write on this agent all fall under that one
    /// decision). The CLI does not infer from "which orgs I am in": org membership and "can write
    /// this agent" are different things. Ordinary receive advertisement can validate and durably
    /// register existing history before returning its status.
    ///
    /// Behind the write gate sits an identity fence: whoever can write must also carry
    /// Expected-Agent-Id — missing is 428, mismatched is 412. The probe asks "can I write", not
    /// "is the local checkout this one", so it carries the current id the hub just answered
    /// with; the fence's question is compared by push itself before it pushes.
    pub fn push_access(
        &self,
        owner: &str,
        name: &str,
        expected_agent_id: &str,
    ) -> Result<super::PushAccess> {
        self.push_access_with_secret_acceptance(owner, name, expected_agent_id, false)
    }

    /// Writing to `owner/name` is allowed, or a [`super::WriteRefused`] that keeps which refusal
    /// the probe answered.
    pub(crate) fn require_push_access(
        &self,
        owner: &str,
        name: &str,
        expected_agent_id: &str,
    ) -> Result<()> {
        match self.push_access(owner, name, expected_agent_id)? {
            super::PushAccess::Writable => Ok(()),
            refused => Err(super::WriteRefused(refused).into()),
        }
    }

    /// Existing ordinary history is reconciled under the same explicit acceptance as the push.
    /// Callers must not inherit that acceptance for automatic publication or unrelated probes.
    pub(crate) fn push_access_with_secret_acceptance(
        &self,
        owner: &str,
        name: &str,
        expected_agent_id: &str,
        accept_secret_findings: bool,
    ) -> Result<super::PushAccess> {
        let (status, _) =
            self.receive_pack_probe(owner, name, expected_agent_id, accept_secret_findings)?;
        super::PushAccess::from_status(status).ok_or_else(|| {
            anyhow::anyhow!(
                "{} answered {status} to the push-access probe for {owner}/{name}",
                self.base
            )
        })
    }

    /// My identity in this org; 404 when I am not a member (or the org does not exist).
    pub fn get_org(&self, name: &str) -> Result<super::OrgView> {
        self.get(&format!("api/orgs/{name}"))
    }

    /// The invitation-only endpoint cannot change an existing member's role. Redirects and
    /// member-PUT fallbacks would lose that contract; transport failures must not replay it.
    pub fn invite_org_member(
        &self,
        org: &str,
        username: &str,
    ) -> Result<super::OrgInvitationResult> {
        let path = format!("api/orgs/{}/invitations", urlencode(org));
        let result: super::OrgInvitationResult = self.with_retry(&path, |token| {
            let mut request = self
                .agent
                .post(self.url(&path))
                .config()
                .max_redirects(0)
                .build();
            if let Some(token) = token {
                request = request.header("Authorization", &format!("Bearer {token}"));
            }
            request.send_json(serde_json::json!({ "username": username, "role": "member" }))
        })?;
        anyhow::ensure!(
            result.invitation.org.eq_ignore_ascii_case(org)
                && result.invitation.username.eq_ignore_ascii_case(username)
                && result.invitation.role == "member"
                && chrono::DateTime::parse_from_rfc3339(&result.invitation.expires_at).is_ok(),
            "the Hub returned an invitation receipt that does not match the requested member invitation"
        );
        Ok(result)
    }

    /// The organization's teams and their members; only members may list them.
    pub fn org_teams(&self, org: &str) -> Result<Vec<super::TeamView>> {
        self.get(&format!("api/orgs/{}/teams", urlencode(org)))
    }

    /// Lets `team` read and upload to the organization's repository `name`; owners only.
    pub fn grant_team(&self, org: &str, team: &str, name: &str) -> Result<serde_json::Value> {
        self.put(
            &format!(
                "api/orgs/{}/teams/{}/agents/{}",
                urlencode(org),
                urlencode(team),
                urlencode(name)
            ),
            &serde_json::json!({}),
        )
    }

    /// The status code only. On a 401 it exchanges the token once and retries, like
    /// [`Self::with_retry`]; a second 401 is reported as expired credentials, not as "no
    /// permission".
    fn status_with(
        &self,
        path: &str,
        expected_agent_id: Option<&str>,
        accept_secret_findings: bool,
        inspect: impl FnOnce(&ureq::http::Response<ureq::Body>),
    ) -> Result<u16> {
        self.ensure_destination()?;
        let send = |t: Option<&str>| {
            let mut req = self.agent.get(self.url(path));
            if let Some(t) = t {
                req = req.header("Authorization", &format!("Bearer {t}"));
            }
            if let Some(id) = expected_agent_id {
                req = req.header(super::identity::EXPECTED_AGENT_ID_HEADER, id);
            }
            if accept_secret_findings {
                req = req.header("X-AgentGit-Accept-Secret-Findings", "true");
            }
            req.call()
        };
        let mut resp = {
            let t = self.token.borrow();
            send(t.as_deref())
        }
        .map_err(|e| self.explain(e, path))?;
        if resp.status() == 401 && self.try_refresh()? {
            let t = self.token.borrow();
            resp = send(t.as_deref()).map_err(|e| self.explain(e, path))?;
        }
        if resp.status() == 401 {
            return Err(self.api_error(resp, path));
        }
        inspect(&resp);
        Ok(resp.status().as_u16())
    }

    /// Revoke the current session.
    pub fn logout(&self) -> Result<()> {
        let _: serde_json::Value = self.post("api/auth/logout", &serde_json::json!({}))?;
        Ok(())
    }

    /// Sign in with username and password, exchanging for a pair of tokens.
    pub fn login(&self, username: &str, password: &str) -> Result<LoginResponse> {
        self.post(
            "api/auth/login",
            &LoginRequest {
                username: username.to_string(),
                password: password.to_string(),
            },
        )
    }

    /// List the agents visible to the current user.
    pub fn list_agents(&self) -> Result<Vec<RemoteAgent>> {
        self.get("api/agents")
    }

    /// List visible repositories in one namespace without loading the rest of the Hub.
    pub fn agents_owned_by(&self, owner: &str) -> Result<Vec<RemoteAgent>> {
        self.get(&format!("api/agents?owner={}", urlencode(owner)))
    }

    /// A repository lookup, reused within [`PROBE_REUSE`].
    pub fn get_agent(&self, owner: &str, name: &str) -> Result<RemoteAgent> {
        let key = (owner.to_owned(), name.to_owned());
        if let Some((at, agent)) = self.probes.borrow().agents.get(&key)
            && at.elapsed() < PROBE_REUSE
        {
            return Ok(agent.clone());
        }
        let agent: RemoteAgent =
            self.get(&format!("api/agents/{owner}/{name}"))
                .map_err(|error| match error.downcast::<ApiError>() {
                    Ok(mut api) => {
                        api.subject = Some(format!("{owner}/{name}"));
                        anyhow::Error::new(api)
                    }
                    Err(error) => error,
                })?;
        self.observe_agent(owner, name, &agent);
        self.probes
            .borrow_mut()
            .agents
            .insert(key, (Instant::now(), agent.clone()));
        Ok(agent)
    }

    /// Forget reused probe answers, for a caller that must observe a change it just made.
    pub(crate) fn forget_probes(&self) {
        *self.probes.borrow_mut() = Probes::default();
    }

    /// [`Self::get_agent`] as this Hub alone answers it: a redirect is an error rather than
    /// followed, and no cache may answer instead. A followed redirect would let a repository of
    /// the same name on another Hub stand in for this one.
    pub fn get_agent_unredirected(&self, owner: &str, name: &str) -> Result<RemoteAgent> {
        let path = format!("api/agents/{owner}/{name}");
        let agent = self.with_retry(&path, |token| {
            let mut request = self
                .agent
                .get(self.url(&path))
                .config()
                .max_redirects(0)
                .build()
                .header("Cache-Control", "no-store");
            if let Some(token) = token {
                request = request.header("Authorization", &format!("Bearer {token}"));
            }
            request.call()
        })?;
        self.observe_agent(owner, name, &agent);
        Ok(agent)
    }

    fn observe_agent(&self, owner: &str, name: &str, agent: &RemoteAgent) {
        if agent.owner == owner && agent.name.eq_ignore_ascii_case(name) {
            crate::domain::privacy::association::observe(self, owner, name, &agent.agent_id);
        }
    }

    /// Whether the signed-in account writes `owner/name` only through its organization's base
    /// permission, which the Hub says with its push advertisement. A Hub without the base
    /// permission never says so.
    pub(crate) fn writes_only_through_base(
        &self,
        owner: &str,
        name: &str,
        expected_agent_id: &str,
    ) -> Result<bool> {
        let (status, route) = self.receive_pack_probe(owner, name, expected_agent_id, false)?;
        Ok(status == 200 && route.as_deref() == Some(super::git::PUSH_ROUTE_BASE))
    }

    /// The receive-pack advertisement's status and push route, reused within [`PROBE_REUSE`].
    fn receive_pack_probe(
        &self,
        owner: &str,
        name: &str,
        expected_agent_id: &str,
        accept_secret_findings: bool,
    ) -> Result<(u16, Option<String>)> {
        let key = (
            format!("{owner}/{name}"),
            expected_agent_id.to_owned(),
            accept_secret_findings,
        );
        if let Some((at, status, route)) = self.probes.borrow().receive_pack.get(&key)
            && at.elapsed() < PROBE_REUSE
        {
            return Ok((*status, route.clone()));
        }
        let path = format!("{owner}/{name}.git/info/refs?service=git-receive-pack");
        let mut route = None;
        let status = self.status_with(
            &path,
            Some(expected_agent_id),
            accept_secret_findings,
            |response| {
                route = response
                    .headers()
                    .get(super::git::PUSH_ROUTE_HEADER)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
            },
        )?;
        if status == 200 {
            self.probes
                .borrow_mut()
                .receive_pack
                .insert(key, (Instant::now(), status, route.clone()));
        }
        Ok((status, route))
    }

    pub fn secret_allowances(
        &self,
        owner: &str,
        name: &str,
        agent_id: &str,
    ) -> Result<crate::domain::secrets::repository_policy::PolicySnapshot> {
        self.get(&format!(
            "/api/agents/{}/{}/secret-allowances?expected_agent_id={}",
            urlencode(owner),
            urlencode(name),
            urlencode(agent_id)
        ))
    }

    pub fn change_secret_allowance(
        &self,
        owner: &str,
        name: &str,
        change: &crate::domain::secrets::repository_policy::PolicyChange,
    ) -> Result<crate::domain::secrets::repository_policy::PolicyChangeResponse> {
        self.post(
            &format!(
                "/api/agents/{}/{}/secret-allowances",
                urlencode(owner),
                urlencode(name)
            ),
            change,
        )
    }

    /// **A server-side reverse lookup**: which agents have worked in this code repo.
    ///
    /// This is the entry point for `agit clone` with no arguments, and the server-side duty that
    /// comes with the decision not to write a binding file into the code repo.
    pub fn agents_for_repo(&self, repo_origin: &str) -> Result<Vec<RemoteAgent>> {
        let encoded = urlencode(repo_origin);
        self.get(&format!("api/agents/for-repo?origin={encoded}"))
    }

    /// Publish: create the agent and get the push address.
    pub fn publish(&self, req: &PublishRequest) -> Result<PublishResponse> {
        self.post("api/agents", req)
    }

    /// Copy an agent into your own namespace.
    ///
    /// The server does a `clone --bare`, so the full git history (including the author of every
    /// snapshot) is in the copy. An empty `as_name` keeps the original name.
    pub fn clone_agent(
        &self,
        owner: &str,
        name: &str,
        as_name: Option<&str>,
        expected_source_agent_id: &str,
    ) -> Result<PublishResponse> {
        self.post(
            &format!("api/agents/{owner}/{name}/clone"),
            &clone_agent_request(as_name, expected_source_agent_id),
        )
    }

    pub fn create_share(&self, req: &ShareRequest) -> Result<ShareResponse> {
        self.post("api/shares/privacy", req)
    }

    pub fn list_shares(&self) -> Result<Vec<ShareResponse>> {
        self.get("api/shares")
    }

    pub fn revoke_share(&self, slug: &str) -> Result<()> {
        self.delete(&format!("api/shares/{slug}"))
    }

    /// Accepted publication facts for a local query, bound to the pinned repository identity.
    /// Attribution replies are the same under every contract this client reads; only the echo
    /// differs.
    pub fn activity_attribution(
        &self,
        owner: &str,
        name: &str,
        expected_agent_id: &str,
        request: &crate::domain::activity::AttributionRequest,
    ) -> Result<crate::domain::activity::AttributionBody> {
        let schema = crate::domain::activity::SCHEMA_VERSION.to_string();
        let reply: crate::domain::activity::AttributionReply = self.post_with(
            &format!(
                "api/agents/{}/{}/activity/attribution",
                urlencode(owner),
                urlencode(name)
            ),
            request,
            Some(expected_agent_id),
            &[(crate::domain::activity::SCHEMA_HEADER, schema.as_str())],
        )?;
        anyhow::ensure!(
            crate::domain::activity::readable(reply.schema_version)
                && reply.repository_id == expected_agent_id,
            "the Hub did not acknowledge the requested activity attribution contract"
        );
        Ok(reply.body)
    }

    pub fn activity(
        &self,
        owner: &str,
        name: &str,
        query: &crate::domain::activity::Query,
    ) -> Result<crate::domain::activity::Page> {
        let selection = query.selection()?;
        let mut path = format!(
            "api/agents/{}/{}/activity?author={}&since={}&before={}&limit={}",
            urlencode(owner),
            urlencode(name),
            urlencode(&selection.author),
            urlencode(&selection.since),
            urlencode(&selection.before),
            query
                .limit
                .unwrap_or(crate::domain::activity::DEFAULT_LIMIT)
        );
        for (key, value) in [("session", &selection.session), ("cursor", &query.cursor)] {
            if let Some(value) = value {
                path.push_str(&format!("&{key}={}", urlencode(value)));
            }
        }
        if selection.assistant == crate::domain::activity::Assistant::Last {
            path.push_str("&assistant=last");
        }
        let schema = crate::domain::activity::SCHEMA_VERSION.to_string();
        let page: serde_json::Value = self.get_with(
            &path,
            None,
            &[(crate::domain::activity::SCHEMA_HEADER, schema.as_str())],
        )?;
        crate::domain::activity::Page::from_hub(page, &format!("{owner}/{name}"), &selection)
    }

    /// Cross-session search (the legacy shape, a bare array).
    ///
    /// Kept because **an already-released CLI parses exactly this shape**: `/api/search` returns
    /// an array, and switching to an envelope makes those CLIs fail at the parse step. New code
    /// goes through [`Self::search_page`].
    ///
    /// Permission filtering happens on the server, and it has to be a query condition rather
    /// than a post-filter — a post-filter lets the hit count itself leak the existence of
    /// content the user cannot read.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        self.get(&format!("api/search?q={}&limit={limit}", urlencode(query)))
    }

    /// Search by category, with a paging envelope.
    ///
    /// `kind` is `sessions` / `agents` / `prs` / `people`. The type parameter decides how
    /// `items` is parsed: a caller that picks the wrong one gets a deserialization error rather
    /// than an empty list — which is why nothing is type-erased here.
    pub fn search_page<T: serde::de::DeserializeOwned>(
        &self,
        kind: &str,
        query: &str,
        sort: Option<&str>,
        page: usize,
        per: usize,
    ) -> Result<SearchPage<T>> {
        self.search_page_filtered(kind, query, sort, page, per, &SearchFilters::default())
    }

    /// Require acknowledgement so an older Hub cannot silently omit a requested filter.
    #[allow(clippy::too_many_arguments)]
    pub fn search_page_filtered<T: serde::de::DeserializeOwned>(
        &self,
        kind: &str,
        query: &str,
        sort: Option<&str>,
        page: usize,
        per: usize,
        filters: &SearchFilters,
    ) -> Result<SearchPage<T>> {
        self.search_page_filtered_with_scope(kind, query, sort, page, per, filters, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_page_filtered_with_scope<T: serde::de::DeserializeOwned>(
        &self,
        kind: &str,
        query: &str,
        sort: Option<&str>,
        page: usize,
        per: usize,
        filters: &SearchFilters,
        scope: Option<&str>,
    ) -> Result<SearchPage<T>> {
        let filters = filters.normalized()?;
        let mut path = format!("api/search/{kind}?q={}", urlencode(query));
        if let Some(origin) = &filters.code_origin {
            path.push_str(&format!("&code_origin={}", urlencode(origin)));
        }
        if let Some(scope) = scope {
            path.push_str(&format!("&scope={}", urlencode(scope)));
        }
        if let Some(s) = sort {
            path.push_str(&format!("&sort={}", urlencode(s)));
        }
        if page > 1 {
            path.push_str(&format!("&page={page}"));
        }
        if per > 0 {
            path.push_str(&format!("&per={per}"));
        }
        for (key, value) in [
            ("author", &filters.author),
            ("since", &filters.since),
            ("before", &filters.before),
        ] {
            if let Some(value) = value {
                path.push_str(&format!("&{key}={}", urlencode(value)));
            }
        }
        let response: SearchPage<T> = self.get(&path)?;
        if filters.code_origin.is_some()
            && response.applied_filters.code_origin != filters.code_origin
        {
            return Err(super::CodeOriginNotConfirmed.into());
        }
        anyhow::ensure!(
            response.applied_filters == filters,
            "the Hub did not acknowledge the requested author/time filters; upgrade the Hub before relying on these results"
        );
        Ok(response)
    }

    /// How many hits each of the four categories has.
    ///
    /// The session number means actually scanning the corpus, so this costs more than a
    /// single-category request — do not call it in a loop.
    pub fn search_counts(&self, query: &str) -> Result<SearchCounts> {
        self.get(&format!("api/search/counts?q={}", urlencode(query)))
    }
}

/// `session_id` is left out rather than sent as null when the link opens no session, so the
/// body of a repository invitation stays what every Hub already accepts.
fn invitation_request(
    role: &str,
    expected_agent_id: &str,
    session_id: Option<&str>,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "role": role,
        "expected_agent_id": expected_agent_id,
    });
    if let Some(session_id) = session_id {
        body["session_id"] = serde_json::json!(session_id);
    }
    body
}

/// The operation id lets the Hub record one receipt per invocation however often it arrives.
fn session_reuse_request(
    receipt: &super::reuse::SessionReuse,
    operation_id: &str,
) -> serde_json::Value {
    serde_json::json!({
        "mode": receipt.mode().as_str(),
        "commit": receipt.commit(),
        "operation_id": operation_id,
    })
}

fn clone_agent_request(as_name: Option<&str>, expected_source_agent_id: &str) -> serde_json::Value {
    serde_json::json!({
        "name": as_name,
        "expected_source_agent_id": expected_source_agent_id,
    })
}

#[allow(clippy::too_many_arguments)]
fn pr_create_request(
    source_owner: &str,
    source_name: &str,
    expected_source_agent_id: &str,
    source_branch: &str,
    source_head: &str,
    target_branch: &str,
    message: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "source_owner": source_owner,
        "source_name": source_name,
        "expected_source_agent_id": expected_source_agent_id,
        "source_branch": source_branch,
        "source_head": source_head,
        "target_branch": target_branch,
        "message": message,
    })
}

impl Default for Client {
    fn default() -> Self {
        Self::from_env()
    }
}

/// Minimal URL encoding.
///
/// Hand-written rather than pulling in the urlencoding crate: it is used on two query parameters
/// and the logic is a few lines. RFC 3986's unreserved set is kept as is, everything else is
/// percent-encoded byte by byte (correct for UTF-8).
pub(super) fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

impl crate::domain::privacy::sync::Transport for Client {
    fn ensure_key(&self) -> Result<crate::domain::privacy::keys::CloudKey> {
        self.post("api/me/privacy/key", &serde_json::json!({}))
    }

    fn key(&self, version: i64) -> Result<crate::domain::privacy::keys::CloudKey> {
        anyhow::ensure!(version > 0, "invalid privacy key version");
        self.get(&format!("api/me/privacy/keys/{version}"))
    }

    fn upload(
        &self,
        id: &str,
        envelope: &crate::domain::privacy::crypto::Envelope,
    ) -> Result<crate::domain::privacy::sync::Receipt> {
        uuid::Uuid::parse_str(id)?;
        self.put(&format!("api/me/privacy/packages/{id}"), envelope)
    }

    fn inventory(&self, after: i64) -> Result<crate::domain::privacy::sync::Inventory> {
        self.get(&format!(
            "api/me/privacy/packages?after={}&limit=100",
            after.max(0)
        ))
    }

    fn download(&self, id: &str) -> Result<crate::domain::privacy::crypto::Envelope> {
        uuid::Uuid::parse_str(id)?;
        self.get(&format!("api/me/privacy/packages/{id}"))
    }
    fn upload_policy(
        &self,
        id: &str,
        envelope: &crate::domain::privacy::crypto::Envelope,
    ) -> Result<crate::domain::privacy::sync::Receipt> {
        uuid::Uuid::parse_str(id)?;
        self.put(&format!("api/me/privacy/policy/packages/{id}"), envelope)
    }

    fn policy_inventory(&self, after: i64) -> Result<crate::domain::privacy::sync::Inventory> {
        self.get(&format!(
            "api/me/privacy/policy/packages?after={}&limit=100",
            after.max(0)
        ))
    }

    fn download_policy(&self, id: &str) -> Result<crate::domain::privacy::crypto::Envelope> {
        uuid::Uuid::parse_str(id)?;
        self.get(&format!("api/me/privacy/policy/packages/{id}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(base: &str) -> Client {
        Client {
            base: base.into(),
            credential_binding_valid: true,
            token: std::cell::RefCell::new(None),
            cred: std::cell::RefCell::new(None),
            agent: ureq::Agent::new_with_defaults(),
            probes: Default::default(),
        }
    }

    /// A fake hub: accepts `n` connections in order, reads one HTTP/1.1 request from each and
    /// lets `answer` decide the reply; collects the request text it saw, in order.
    /// `Connection: close` makes ureq reconnect for every request, so "the nth connection" is
    /// "the nth request".
    pub(super) fn fake_hub(
        n: usize,
        answer: impl Fn(&str) -> (u16, String) + Send + 'static,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        fake_hub_encoded(n, move |request| {
            let (status, body) = answer(request);
            (status, None, body.into_bytes())
        })
    }

    fn fake_hub_encoded(
        n: usize,
        answer: impl Fn(&str) -> (u16, Option<&'static str>, Vec<u8>) + Send + 'static,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..n {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head_end, body_len) = loop {
                    let k = sock.read(&mut chunk).unwrap();
                    if k == 0 {
                        break (buf.len(), 0);
                    }
                    buf.extend_from_slice(&chunk[..k]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (pos + 4, len);
                    }
                };
                while buf.len() < head_end + body_len {
                    let k = sock.read(&mut chunk).unwrap();
                    if k == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..k]);
                }
                let req = String::from_utf8_lossy(&buf).into_owned();
                let (status, encoding, body) = answer(&req);
                // Status 0 closes the connection without an answer, as a lost response does.
                if status == 0 {
                    seen.push(req);
                    continue;
                }
                let encoding = encoding
                    .map(|value| format!("Content-Encoding: {value}\r\n"))
                    .unwrap_or_default();
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{encoding}Connection: close\r\n\r\n",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).unwrap();
                sock.write_all(&body).unwrap();
                seen.push(req);
            }
            seen
        });
        (base, handle)
    }

    #[test]
    fn gzip_reads_preserve_json_errors_and_auth_negotiation() {
        use std::io::Write;

        let (base, hub) = fake_hub_encoded(4, |request| {
            let auth = request.lines().next().unwrap().contains("/api/auth/");
            let headers = request.to_ascii_lowercase();
            assert!(headers.contains(if auth {
                "accept-encoding: identity\r\n"
            } else {
                "accept-encoding: gzip\r\n"
            }));
            let missing = request.starts_with("GET /api/agents/missing ");
            let body = if missing {
                br#"{"kind":"not_found","error":"repository unavailable"}"#.to_vec()
            } else {
                br#"{"name":"repository"}"#.to_vec()
            };
            if auth {
                (200, None, body)
            } else {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                encoder.write_all(&body).unwrap();
                (
                    if missing { 404 } else { 200 },
                    Some("gzip"),
                    encoder.finish().unwrap(),
                )
            }
        });
        let client = Client::for_hub(&base);
        let value: serde_json::Value = client.get("api/agents").unwrap();
        assert_eq!(value["name"], "repository");
        let error = client
            .get::<serde_json::Value>("api/agents/missing")
            .unwrap_err();
        let error = error.downcast_ref::<ApiError>().unwrap();
        assert_eq!(error.status, 404);
        assert_eq!(error.kind, "not_found");
        assert_eq!(error.detail, "repository unavailable");
        let _: serde_json::Value = client.post_public("api/auth/login", &()).unwrap();
        let _: serde_json::Value = client.get("api/auth/me").unwrap();
        hub.join().unwrap();
    }

    /// `logout --all` builds one client per hub; after a 401 the renewal must use **that hub's
    /// own** refresh token, and the new pair it yields must be stored back under that hub.
    #[test]
    fn a_client_refreshes_with_its_own_hub_credential() {
        let (base, hub) = fake_hub(3, |req| {
            let first = req.lines().next().unwrap_or("").to_string();
            if first.starts_with("POST /api/auth/refresh") {
                assert!(req.contains("rt-other-hub"), "{req}");
                return (
                    200,
                    r#"{"access_token":"at-new","access_expires_at":"2099-01-01T00:00:00Z","refresh_token":"rt-new","refresh_expires_at":"2099-02-01T00:00:00Z"}"#.into(),
                );
            }
            assert!(first.starts_with("POST /api/auth/logout"), "{first}");
            if req.contains("Bearer at-new") {
                (200, "{}".into())
            } else {
                (401, r#"{"error":"expired","kind":"unauthorized"}"#.into())
            }
        });

        let _env = crate::infra::config::env_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("AGIT_HOME");
        unsafe {
            std::env::set_var("AGIT_HOME", home.path());
        }
        let cred = credentials::HubCredential {
            account_id: None,
            username: "alice".into(),
            email: None,
            hub: Some(base.clone()),
            access_token: "at-old".into(),
            access_expires_at: "2000-01-01T00:00:00Z".into(),
            refresh_token: "rt-other-hub".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        };
        credentials::save(&base, &cred).unwrap();
        let client = Client::for_credential(&base, &cred);
        let result = client.logout();
        let saved = credentials::load(&base);
        unsafe {
            match old_home {
                Some(v) => std::env::set_var("AGIT_HOME", v),
                None => std::env::remove_var("AGIT_HOME"),
            }
        }
        result.unwrap();
        let seen = hub.join().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen[0].contains("Bearer at-old"), "{}", seen[0]);
        assert!(seen[1].starts_with("POST /api/auth/refresh"), "{}", seen[1]);
        assert!(seen[2].contains("Bearer at-new"), "{}", seen[2]);
        let saved = saved.expect("the refreshed pair is stored under that hub");
        assert_eq!(saved.access_token, "at-new");
        assert_eq!(saved.refresh_token, "rt-new");
        assert_eq!(saved.hub.as_deref(), Some(base.as_str()));
    }

    /// Two clients hold the same old pair: once A has exchanged it, B's refresh token is void —
    /// on its 401 B adopts the new pair A left on disk instead of handing the original 401 back.
    #[test]
    fn a_second_client_adopts_the_pair_its_sibling_already_refreshed() {
        let refreshed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen_by_hub = refreshed.clone();
        let (base, hub) = fake_hub(5, move |req| {
            let first = req.lines().next().unwrap_or("").to_string();
            if first.starts_with("POST /api/auth/refresh") {
                // A refresh token is single-use: the second use of the same one is a 401.
                if seen_by_hub.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    return (401, r#"{"error":"used","kind":"unauthorized"}"#.into());
                }
                return (
                    200,
                    r#"{"access_token":"at-new","access_expires_at":"2099-01-01T00:00:00Z","refresh_token":"rt-new","refresh_expires_at":"2099-02-01T00:00:00Z"}"#.into(),
                );
            }
            if req.contains("Bearer at-new") {
                (200, "{}".into())
            } else {
                (401, r#"{"error":"expired","kind":"unauthorized"}"#.into())
            }
        });

        let _env = crate::infra::config::env_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("AGIT_HOME");
        unsafe {
            std::env::set_var("AGIT_HOME", home.path());
        }
        let cred = credentials::HubCredential {
            account_id: None,
            username: "alice".into(),
            email: None,
            hub: Some(base.clone()),
            access_token: "at-old".into(),
            access_expires_at: "2000-01-01T00:00:00Z".into(),
            refresh_token: "rt-old".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        };
        credentials::save(&base, &cred).unwrap();
        let a = Client::for_credential(&base, &cred);
        let b = Client::for_credential(&base, &cred);
        let ra = a.logout();
        let rb = b.logout();
        unsafe {
            match old_home {
                Some(v) => std::env::set_var("AGIT_HOME", v),
                None => std::env::remove_var("AGIT_HOME"),
            }
        }
        ra.unwrap();
        rb.unwrap();
        let seen = hub.join().unwrap();
        let firsts: Vec<String> = seen
            .iter()
            .map(|r| r.lines().next().unwrap_or("").to_string())
            .collect();
        // A: old token 401 → exchange → new token 200. B: old token 401 → adopt the new pair
        // from disk → new token 200, with **no** second call to refresh in between.
        assert!(firsts[0].starts_with("POST /api/auth/logout"), "{firsts:?}");
        assert!(
            firsts[1].starts_with("POST /api/auth/refresh"),
            "{firsts:?}"
        );
        assert!(
            firsts[2].starts_with("POST /api/auth/logout") && seen[2].contains("Bearer at-new")
        );
        assert!(
            firsts[3].starts_with("POST /api/auth/logout") && seen[3].contains("Bearer at-old")
        );
        assert!(
            firsts[4].starts_with("POST /api/auth/logout") && seen[4].contains("Bearer at-new")
        );
        assert_eq!(seen.len(), 5, "no second refresh attempt");
    }

    fn old_pair(base: &str, username: &str) -> credentials::HubCredential {
        credentials::HubCredential {
            account_id: None,
            username: username.into(),
            email: None,
            hub: Some(base.to_string()),
            access_token: "at-old".into(),
            access_expires_at: "2000-01-01T00:00:00Z".into(),
            refresh_token: "rt-old".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        }
    }

    #[test]
    fn a_newer_expired_access_pair_is_refreshed_before_retry() {
        let _home = CredentialTestHome::new();
        let (base, hub) = fake_hub(3, |request| {
            if request.starts_with("POST /api/auth/refresh ") {
                assert!(request.contains("rt-sibling"));
                return (
                    200,
                    serde_json::to_string(&new_pair(&request_hub(request), "alice")).unwrap(),
                );
            }
            if request.contains("Bearer at-new") {
                (200, "{}".into())
            } else {
                (401, r#"{"error":"expired","kind":"unauthorized"}"#.into())
            }
        });
        let cred = old_pair(&base, "alice");
        let sibling = credentials::HubCredential {
            access_token: "at-sibling".into(),
            refresh_token: "rt-sibling".into(),
            ..cred.clone()
        };
        credentials::save(&base, &sibling).unwrap();
        let result = Client::for_credential(&base, &cred).logout();
        result.unwrap();
        assert_eq!(credentials::load(&base).unwrap().access_token, "at-new");
        assert_eq!(hub.join().unwrap().len(), 3);
    }

    #[test]
    fn refresh_service_failure_is_not_reported_as_expired_login() {
        let _home = CredentialTestHome::new();
        let (base, hub) = fake_hub(3, |request| {
            if request.starts_with("POST /api/auth/refresh ") {
                (
                    503,
                    r#"{"error":"temporarily unavailable","kind":"unavailable"}"#.into(),
                )
            } else {
                (
                    401,
                    r#"{"error":"expired","kind":"unauthorized","fix":[{"kind":"authenticate"}]}"#
                        .into(),
                )
            }
        });
        let cred = old_pair(&base, "alice");
        credentials::save(&base, &cred).unwrap();
        let error = Client::for_credential(&base, &cred).logout().unwrap_err();
        let api = error.downcast_ref::<ApiError>().unwrap();
        assert_eq!(api.status, 503);
        assert!(api.remedies().is_empty());
        assert_eq!(
            credentials::load(&base).unwrap().refresh_token,
            cred.refresh_token
        );
        assert!(credentials::load(&base).unwrap().renewable());
        assert_eq!(hub.join().unwrap().len(), 3);
    }

    /// A renewal whose answer is lost is sent again at once with the same refresh token, and the
    /// pair that attempt gets is saved and used, as the Hub answers a just-replaced token for a
    /// short window after it rotated. A renewal the Hub refuses is recorded: the sign-in no
    /// longer counts as renewable, also once account details are saved with the same token, and
    /// the next command sends that token no more. A client that
    /// gave up on the lost answer fails the request with the old pair kept; one that recorded
    /// nothing sends the refused token again on every later command, so the second command here
    /// would reach for a fourth connection the Hub never accepts.
    #[test]
    fn a_lost_renewal_is_sent_again_and_a_refused_one_never_is() {
        let _home = CredentialTestHome::new();
        let renewals = std::sync::atomic::AtomicUsize::new(0);
        let (base, hub) = fake_hub(4, move |request| {
            if request.starts_with("POST /api/auth/refresh ") {
                assert!(request.contains("rt-old"), "{request}");
                if renewals.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    return (0, String::new());
                }
                return (
                    200,
                    serde_json::to_string(&new_pair(&request_hub(request), "alice")).unwrap(),
                );
            }
            if request.contains("Bearer at-new") {
                (200, "{}".into())
            } else {
                (401, r#"{"error":"expired","kind":"unauthorized"}"#.into())
            }
        });
        let cred = old_pair(&base, "alice");
        credentials::save(&base, &cred).unwrap();
        Client::for_credential(&base, &cred).logout().unwrap();
        assert_eq!(credentials::load(&base).unwrap().access_token, "at-new");
        assert_eq!(hub.join().unwrap().len(), 4);

        let refusal = r#"{"error":"refresh token invalid or expired","kind":"unauthorized","fix":[{"kind":"authenticate"}]}"#;
        let (base, hub) = fake_hub(3, move |request| {
            assert!(
                !request.starts_with("POST /api/auth/refresh ") || request.contains("rt-old"),
                "{request}"
            );
            (401, refusal.into())
        });
        let cred = old_pair(&base, "alice");
        credentials::save(&base, &cred).unwrap();
        let first = Client::for_credential(&base, &cred).logout().unwrap_err();
        assert_eq!(first.downcast_ref::<ApiError>().unwrap().status, 401);
        let saved = credentials::load(&base).unwrap();
        assert_eq!(saved.refresh_token, "rt-old", "the account name stays");
        assert!(!saved.renewable());
        // Account details saved with the same token leave it refused.
        assert!(credentials::save_verified_account(&base, &saved, "alice-account").unwrap());
        let saved = credentials::load(&base).unwrap();
        assert_eq!(saved.account_id.as_deref(), Some("alice-account"));
        assert!(!saved.renewable());
        let second = Client::for_credential(&base, &saved).logout().unwrap_err();
        assert_eq!(second.downcast_ref::<ApiError>().unwrap().status, 401);
        let seen = hub.join().unwrap();
        assert!(seen[2].starts_with("POST /api/auth/logout "), "{}", seen[2]);
    }

    #[test]
    #[ignore = "subprocess entry point for concurrent refresh verification"]
    fn refresh_child_process() {
        assert_eq!(std::env::var("AGIT_REFRESH_CHILD").as_deref(), Ok("1"));
        Client::from_env().logout().unwrap();
    }

    #[test]
    fn processes_share_a_slow_refresh_without_spending_it_twice() {
        use std::io::{Read, Write};
        use std::process::{Command, Stdio};
        use std::time::Instant;

        fn reply(socket: &mut std::net::TcpStream, status: u16, body: &str) {
            write!(socket, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }

        let _home = CredentialTestHome::new();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        credentials::save(&base, &old_pair(&base, "alice")).unwrap();
        let body = serde_json::to_string(&new_pair(&base, "alice")).unwrap();
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        let hub = std::thread::spawn(move || {
            let mut pending = None;
            let mut exchanges = 0;
            let deadline = Instant::now() + Duration::from_secs(20);
            while !stopped.load(std::sync::atomic::Ordering::Acquire) {
                assert!(
                    Instant::now() < deadline,
                    "synthetic Hub exceeded its deadline"
                );
                if release_rx.try_recv().is_ok() {
                    reply(pending.as_mut().unwrap(), 200, &body);
                    pending = None;
                }
                let (mut socket, _) = match listener.accept() {
                    Ok(value) => value,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("synthetic Hub accept failed: {error}"),
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut byte = [0];
                while !bytes.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    bytes.push(byte[0]);
                    assert!(bytes.len() < 16384);
                }
                let header = String::from_utf8(bytes).unwrap();
                let length = header
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                    .unwrap_or(0);
                assert!(length < 16384);
                socket.read_exact(&mut vec![0; length]).unwrap();
                if header.starts_with("POST /api/auth/refresh ") {
                    exchanges += 1;
                    if exchanges == 1 {
                        pending = Some(socket);
                        event_tx.send("refresh").unwrap();
                    } else {
                        reply(
                            &mut socket,
                            401,
                            r#"{"error":"spent","kind":"unauthorized"}"#,
                        );
                    }
                } else if header.contains("Bearer at-new") {
                    reply(&mut socket, 200, "{}");
                } else {
                    reply(
                        &mut socket,
                        401,
                        r#"{"error":"expired","kind":"unauthorized"}"#,
                    );
                    event_tx.send("expired").unwrap();
                }
            }
            exchanges
        });
        let child = || {
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "hub::client::tests::refresh_child_process",
                    "--ignored",
                    "--nocapture",
                ])
                .env("AGIT_REFRESH_CHILD", "1")
                .env("AGIT_HUB_URL", &base)
                .env("NO_PROXY", "*")
                .env("no_proxy", "*")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let first = child();
        assert_eq!(
            event_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "expired"
        );
        assert_eq!(
            event_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "refresh"
        );
        let second = child();
        assert_eq!(
            event_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "expired"
        );
        std::thread::sleep(REFRESH_SETTLE_STEP * (REFRESH_SETTLE_POLLS as u32 + 5));
        release_tx.send(()).unwrap();
        let mut outputs = Vec::new();
        for mut child in [first, second] {
            let deadline = Instant::now() + Duration::from_secs(10);
            while child.try_wait().unwrap().is_none() {
                if Instant::now() >= deadline {
                    child.kill().unwrap();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            outputs.push(child.wait_with_output().unwrap());
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        let exchanges = hub.join().unwrap();
        for output in outputs {
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert_eq!(
            exchanges, 1,
            "processes must share the successor credential"
        );
    }

    fn new_pair(base: &str, username: &str) -> credentials::HubCredential {
        credentials::HubCredential {
            account_id: None,
            username: username.into(),
            email: None,
            hub: Some(base.to_string()),
            access_token: "at-new".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_token: "rt-new".into(),
            refresh_expires_at: "2099-02-01T00:00:00Z".into(),
        }
    }

    struct CredentialTestHome {
        _lock: std::sync::MutexGuard<'static, ()>,
        _home: tempfile::TempDir,
        previous_home: Option<std::ffi::OsString>,
        previous_hub: Option<std::ffi::OsString>,
    }

    impl CredentialTestHome {
        fn new() -> Self {
            let lock = config::env_lock();
            let home = tempfile::tempdir().unwrap();
            let previous_home = std::env::var_os("AGIT_HOME");
            let previous_hub = std::env::var_os("AGIT_HUB_URL");
            unsafe { std::env::set_var("AGIT_HOME", home.path()) };
            Self {
                _lock: lock,
                _home: home,
                previous_home,
                previous_hub,
            }
        }
    }

    impl Drop for CredentialTestHome {
        fn drop(&mut self) {
            unsafe {
                match &self.previous_home {
                    Some(value) => std::env::set_var("AGIT_HOME", value),
                    None => std::env::remove_var("AGIT_HOME"),
                }
                match &self.previous_hub {
                    Some(value) => std::env::set_var("AGIT_HUB_URL", value),
                    None => std::env::remove_var("AGIT_HUB_URL"),
                }
            }
        }
    }

    #[test]
    fn publication_reads_use_the_named_hubs_saved_account() {
        let _home = CredentialTestHome::new();
        let identity = agit_peer::Identity::generate().unwrap();
        let device = agit_peer::cloud::Device {
            id: "device".into(),
            owner: agit_peer::access::Principal {
                issuer: "https://cloud.example".into(),
                account_id: "account".into(),
            },
            machine_id: "machine".into(),
            display_name: "Fixture".into(),
            certificate: identity.certificate().clone(),
            credential_epoch: 1,
        };
        let target = serde_json::json!({
            "web_workspace_id":"workspace", "web_project_id":"project",
            "workspace_id":"local-owner", "project_id":"executor-project",
            "local_path":"/project", "repository":"owner/project",
            "repository_id":"repository",
        });
        let (base, hub) = fake_hub(2, move |request| {
            assert!(request.contains("Bearer at-new"));
            assert!(!request.contains("foreign-account-token"));
            // Without it the Hub withholds who made each binding, and none is taken as the
            // device's own.
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("x-agit-publication-plan: 2")
            );
            let body =
                if request.starts_with("GET /api/peer/devices/device/project-publications ") {
                    serde_json::json!({"device":device,"entries":[target],"next_cursor":null})
                } else {
                    assert!(request.starts_with(
                        "GET /api/workspaces/workspace/projects/project/publication "
                    ));
                    serde_json::json!({"device":device,"entry":target})
                };
            (200, body.to_string())
        });
        credentials::save(&base, &new_pair(&base, "owner")).unwrap();
        let foreign_hub = "https://foreign.example";
        let mut foreign = new_pair(foreign_hub, "other");
        foreign.access_token = "foreign-account-token".into();
        credentials::save(foreign_hub, &foreign).unwrap();
        unsafe { std::env::set_var("AGIT_HUB_URL", foreign_hub) };
        let client = Client::for_stored_hub_with_timeout(&base, Duration::from_secs(5));
        let page = client.project_publication_plan("device", None).unwrap();
        assert_eq!(page.entries.len(), 1);
        let verified = client
            .current_project_publication(&page.entries[0])
            .unwrap();
        assert_eq!(verified.entry, page.entries[0]);
        assert_eq!(hub.join().unwrap().len(), 2);
    }

    /// A push-access probe that the Hub refuses with 403 or 404 comes back as a typed refusal
    /// that still says which, through the real probe request.
    #[test]
    fn a_refused_push_probe_keeps_which_refusal_it_was() {
        let _home = CredentialTestHome::new();
        for (status, refused) in [
            (403, super::super::PushAccess::ReadOnly),
            (404, super::super::PushAccess::Missing),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 4096];
                let read = std::io::Read::read(&mut stream, &mut request).unwrap();
                let line = String::from_utf8_lossy(&request[..read])
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                std::io::Write::write_all(
                    &mut stream,
                    format!("HTTP/1.1 {status} Refused\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").as_bytes(),
                )
                .unwrap();
                line
            });
            let client = Client::for_stored_hub_with_timeout(&base, Duration::from_secs(5));
            let error = client
                .require_push_access("owner", "repo", "agent-1")
                .unwrap_err();
            assert_eq!(
                error.downcast_ref::<super::super::WriteRefused>(),
                Some(&super::super::WriteRefused(refused)),
                "{status}: {error:#}"
            );
            assert!(
                server
                    .join()
                    .unwrap()
                    .contains("/owner/repo.git/info/refs?service=git-receive-pack"),
                "{status}"
            );
        }
    }

    #[test]
    fn an_invalid_saved_identity_cannot_become_an_anonymous_request() {
        let _home = CredentialTestHome::new();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        unsafe { std::env::set_var("AGIT_HUB_URL", &base) };
        assert!(Client::from_env().ensure_destination().is_ok());
        let path = config::credentials_path(&base).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"invalid credential").unwrap();
        let client = Client::from_env();
        assert_eq!(client.base(), base);
        assert!(!client.has_token());
        assert!(client.health().is_err());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"invalid credential");
    }

    #[test]
    fn explicit_credentials_require_the_requested_authority_before_any_request() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let foreign = format!("HTTP://{}", other.local_addr().unwrap());
        for recorded_hub in [
            None,
            Some(foreign),
            Some("https://user:private-sentinel@example.test".into()),
        ] {
            let mut cred = old_pair(&base, "alice");
            cred.hub = recorded_hub;
            let client = Client::for_credential(&base, &cred);
            assert!(!client.has_token());
            let error = client.logout().unwrap_err().to_string();
            assert!(!error.contains("private-sentinel"));
            assert!(!client.refresh_access().unwrap());
        }
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn invalid_destinations_never_send_explicit_tokens_or_login_bodies() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        for base in [
            format!("http://{address}/?private-sentinel"),
            format!("http://{address}/#private-sentinel"),
            format!("http://private-sentinel@{address}"),
            format!("http://{address}\n"),
        ] {
            let public = Client::for_hub(&base);
            assert!(!public.has_token());
            let error = public.login_with_pat("fake-pat").unwrap_err().to_string();
            assert!(!error.contains("private-sentinel"));
            let token = Client::for_hub_with_token(&base, "fake-access-token");
            assert!(!token.has_token());
            assert!(token.logout().is_err());
            assert!(token.delete("api/agents/alice/example").is_err());
            assert!(
                token
                    .status_with("api/health", None, false, |_| {})
                    .is_err()
            );
        }
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn equivalent_recorded_authority_retains_the_selected_routing() {
        let (base, hub) = fake_hub(1, |request| {
            assert!(request.starts_with("POST /chosen/api/auth/logout "));
            assert!(request.contains("Bearer at-old"));
            (200, "{}".into())
        });
        let mut cred = old_pair(&base, "alice");
        cred.hub = Some(format!("{}/recorded", base.replace("http://", "HTTPS://")));
        let client = Client::for_credential(&format!("{base}/chosen/"), &cred);
        assert!(client.has_token());
        client.logout().unwrap();
        assert_eq!(hub.join().unwrap().len(), 1);
    }

    #[test]
    fn missing_or_invalid_saved_credentials_cannot_be_refreshed() {
        let _home = CredentialTestHome::new();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let client = Client::for_credential(&base, &old_pair(&base, "alice"));
        assert!(!client.refresh_access().unwrap());
        let path = config::credentials_path(&base).unwrap();
        assert!(!path.exists());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"invalid credential").unwrap();
        assert!(!client.refresh_access().unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"invalid credential");
        credentials::save_at(&path, &new_pair("http://elsewhere.test", "alice")).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(!client.refresh_access().unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    fn request_hub(request: &str) -> String {
        let host = request
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("host"))
            .map(|(_, value)| value.trim())
            .unwrap();
        format!("http://{host}")
    }

    fn refresh_with_verified_account(verify_during_exchange: bool) {
        let _home = CredentialTestHome::new();
        let (base, hub) = fake_hub(1, move |request| {
            assert!(request.starts_with("POST /api/auth/refresh "));
            assert!(request.contains("rt-old"));
            let base = request_hub(request);
            if verify_during_exchange {
                let expected = credentials::load(&base).unwrap();
                assert!(
                    credentials::save_verified_account(&base, &expected, "alice-account").unwrap()
                );
            }
            (
                200,
                serde_json::to_string(&new_pair(&base, "alice")).unwrap(),
            )
        });
        let cred = old_pair(&base, "alice");
        credentials::save(&base, &cred).unwrap();
        let client = Client::for_credential(&base, &cred);
        if !verify_during_exchange {
            assert!(credentials::save_verified_account(&base, &cred, "alice-account").unwrap());
        }
        let refreshed = client.refresh_access().unwrap();
        assert_eq!(hub.join().unwrap().len(), 1);
        assert!(
            refreshed,
            "verified metadata must not discard the exchanged pair"
        );
        let saved = credentials::load(&base).unwrap();
        for value in [&saved, client.cred.borrow().as_ref().unwrap()] {
            assert_eq!(value.access_token, "at-new");
            assert_eq!(value.refresh_token, "rt-new");
            assert_eq!(value.account_id.as_deref(), Some("alice-account"));
        }
        assert_eq!(client.token.borrow().as_deref(), Some("at-new"));
    }

    #[test]
    fn account_verification_before_refresh_preserves_the_exchanged_pair() {
        refresh_with_verified_account(false);
    }

    #[test]
    fn account_verification_during_refresh_preserves_the_exchanged_pair() {
        refresh_with_verified_account(true);
    }

    #[test]
    fn a_login_during_refresh_cannot_be_overwritten_or_used_for_retry() {
        let _home = CredentialTestHome::new();
        let (base, hub) = fake_hub(2, |request| {
            assert!(!request.contains("Bearer at-new"));
            if request.starts_with("POST /api/auth/refresh ") {
                let base = request_hub(request);
                credentials::save(&base, &new_pair(&base, "bob")).unwrap();
                return (
                    200,
                    serde_json::to_string(&new_pair(&base, "alice")).unwrap(),
                );
            }
            (401, r#"{"error":"expired","kind":"unauthorized"}"#.into())
        });
        let cred = old_pair(&base, "alice");
        credentials::save(&base, &cred).unwrap();
        let client = Client::for_credential(&base, &cred);
        let error = client.logout().unwrap_err();
        assert_eq!(error.downcast_ref::<ApiError>().unwrap().status, 401);
        assert_eq!(credentials::load(&base).unwrap().username, "bob");
        assert_eq!(client.cred.borrow().as_ref().unwrap().username, "alice");
        assert_eq!(hub.join().unwrap().len(), 2);
    }

    #[test]
    fn a_sibling_pair_landing_during_refresh_wins_without_an_overwrite() {
        let _home = CredentialTestHome::new();
        let (base, hub) = fake_hub(3, |request| {
            if request.starts_with("POST /api/auth/refresh ") {
                let base = request_hub(request);
                let mut sibling = new_pair(&base, "alice");
                sibling.access_token = "at-sibling".into();
                sibling.refresh_token = "rt-sibling".into();
                credentials::save(&base, &sibling).unwrap();
                return (
                    200,
                    serde_json::to_string(&new_pair(&base, "alice")).unwrap(),
                );
            }
            if request.contains("Bearer at-sibling") {
                return (200, "{}".into());
            }
            assert!(request.contains("Bearer at-old"));
            (401, r#"{"error":"expired","kind":"unauthorized"}"#.into())
        });
        let cred = old_pair(&base, "alice");
        credentials::save(&base, &cred).unwrap();
        let client = Client::for_credential(&base, &cred);
        client.logout().unwrap();
        assert_eq!(credentials::load(&base).unwrap().access_token, "at-sibling");
        assert_eq!(client.token.borrow().as_deref(), Some("at-sibling"));
        assert_eq!(hub.join().unwrap().len(), 3);
    }

    #[test]
    fn a_logout_during_refresh_cannot_restore_credentials() {
        let _home = CredentialTestHome::new();
        let (base, hub) = fake_hub(2, |request| {
            if request.starts_with("POST /api/auth/refresh ") {
                let base = request_hub(request);
                assert!(credentials::remove(&base).unwrap().records > 0);
                return (
                    200,
                    serde_json::to_string(&new_pair(&base, "alice")).unwrap(),
                );
            }
            (401, r#"{"error":"expired","kind":"unauthorized"}"#.into())
        });
        let cred = old_pair(&base, "alice");
        credentials::save(&base, &cred).unwrap();
        let client = Client::for_credential(&base, &cred);
        let error = client.logout().unwrap_err();
        assert_eq!(error.downcast_ref::<ApiError>().unwrap().status, 401);
        assert!(credentials::load(&base).is_none());
        assert_eq!(hub.join().unwrap().len(), 2);
    }

    /// Another **process** has just spent this refresh token while the new pair is not
    /// persisted yet: a failed exchange waits for that write and then adopts it, instead of
    /// handing the original 401 back. A thread plays that process here: it writes the new pair
    /// to disk only after the hub has rejected our refresh.
    #[test]
    fn a_client_waits_for_a_sibling_process_to_land_the_new_pair() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let tx = std::sync::Mutex::new(Some(tx));
        let (base, hub) = fake_hub(3, move |req| {
            let first = req.lines().next().unwrap_or("").to_string();
            if first.starts_with("POST /api/auth/refresh") {
                // This token is already spent by someone else — signal that "someone else"
                // to persist the new pair.
                if let Some(tx) = tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                return (
                    401,
                    r#"{"error":"used","kind":"unauthorized","fix":[{"kind":"authenticate"}]}"#
                        .into(),
                );
            }
            if req.contains("Bearer at-new") {
                (200, "{}".into())
            } else {
                (
                    401,
                    r#"{"error":"expired","kind":"unauthorized","fix":[{"kind":"authenticate"}]}"#
                        .into(),
                )
            }
        });

        let _env = crate::infra::config::env_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("AGIT_HOME");
        unsafe {
            std::env::set_var("AGIT_HOME", home.path());
        }
        let cred = old_pair(&base, "alice");
        credentials::save(&base, &cred).unwrap();
        let sibling_base = base.clone();
        let sibling = std::thread::spawn(move || {
            rx.recv().unwrap();
            std::thread::sleep(REFRESH_SETTLE_STEP * 3);
            credentials::save(&sibling_base, &new_pair(&sibling_base, "alice")).unwrap();
        });
        let scope = crate::commands::fix::Scope::enter();
        let result = Client::for_credential(&base, &cred).logout();
        assert!(scope.finish(7).fix.is_empty());
        sibling.join().unwrap();
        unsafe {
            match old_home {
                Some(v) => std::env::set_var("AGIT_HOME", v),
                None => std::env::remove_var("AGIT_HOME"),
            }
        }
        result.unwrap();
        let seen = hub.join().unwrap();
        assert_eq!(seen.len(), 3, "{seen:?}");
        assert!(seen[1].starts_with("POST /api/auth/refresh"), "{}", seen[1]);
        assert!(seen[2].contains("Bearer at-new"), "{}", seen[2]);
    }

    /// The newer pair on disk belongs to another account: it is not adopted. The user signing
    /// in as someone else does not make this request, started under the old identity,
    /// replayable as that other person.
    #[test]
    fn a_pair_from_another_account_is_never_adopted() {
        let (base, hub) = fake_hub(1, |req| {
            let first = req.lines().next().unwrap_or("").to_string();
            if first.starts_with("POST /api/auth/refresh") {
                return (401, r#"{"error":"used","kind":"unauthorized"}"#.into());
            }
            assert!(
                !req.contains("Bearer at-new"),
                "bob’s token must never be sent: {req}"
            );
            (401, r#"{"error":"expired","kind":"unauthorized"}"#.into())
        });

        let _env = crate::infra::config::env_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("AGIT_HOME");
        unsafe {
            std::env::set_var("AGIT_HOME", home.path());
        }
        // Disk already holds bob's new pair; the in-memory client still holds alice's old one.
        credentials::save(&base, &new_pair(&base, "bob")).unwrap();
        let result = Client::for_credential(&base, &old_pair(&base, "alice")).logout();
        unsafe {
            match old_home {
                Some(v) => std::env::set_var("AGIT_HOME", v),
                None => std::env::remove_var("AGIT_HOME"),
            }
        }
        let e = result.unwrap_err();
        assert_eq!(e.downcast_ref::<ApiError>().map(|a| a.status), Some(401));
        assert_eq!(hub.join().unwrap().len(), 1);
    }

    /// A client for a request that may be cut off at exit never spends the refresh token: with
    /// an expired access token there is no client at all, and with a live one a 401 is final.
    /// A client that renewed would lose the rotated pair when the process exits mid-exchange;
    /// one that dropped the expired token would send the request anonymously instead.
    #[test]
    fn a_live_access_client_is_withheld_when_expired_and_never_renews() {
        let _home = CredentialTestHome::new();
        let (base, hub) = fake_hub(1, |_| {
            (401, r#"{"error":"expired","kind":"unauthorized"}"#.into())
        });
        unsafe { std::env::set_var("AGIT_HUB_URL", &base) };
        let mut cred = old_pair(&base, "alice");
        credentials::save(&base, &cred).unwrap();
        assert!(Client::from_env_with_live_access(Duration::from_secs(3)).is_none());

        cred.access_expires_at = "2099-01-01T00:00:00Z".into();
        credentials::save(&base, &cred).unwrap();
        let client = Client::from_env_with_live_access(Duration::from_secs(3)).unwrap();
        let error = client.logout().unwrap_err();
        assert_eq!(
            error.downcast_ref::<ApiError>().map(|e| e.status),
            Some(401)
        );
        let seen = hub.join().unwrap();
        assert_eq!(seen.len(), 1, "no refresh exchange may follow the 401");
        assert!(seen[0].contains("Bearer at-old"), "{}", seen[0]);
        let saved = credentials::load(&base).unwrap();
        assert_eq!(
            (saved.access_token.as_str(), saved.refresh_token.as_str()),
            ("at-old", "rt-old")
        );
    }

    /// A bare token has no refresh token to use: a 401 stays a 401, and no other hub's
    /// credentials are used to refresh it.
    #[test]
    fn a_bare_token_client_never_refreshes() {
        let (base, hub) = fake_hub(1, |_| {
            (401, r#"{"error":"nope","kind":"unauthorized"}"#.into())
        });
        let client = Client::for_hub_with_token(&base, "at-bare");
        let e = client.logout().unwrap_err();
        let api = e.downcast_ref::<ApiError>().expect("an ApiError");
        assert_eq!(api.status, 401);
        assert_eq!(hub.join().unwrap().len(), 1);
    }

    #[test]
    fn url_join_never_doubles_slashes() {
        let c = client("http://h:8177");
        assert_eq!(c.url("api/health"), "http://h:8177/api/health");
        assert_eq!(c.url("/api/health"), "http://h:8177/api/health");
    }

    #[test]
    fn default_base_is_https() {
        // The default is the public hub, so the transport must be TLS — passwords, tokens and
        // whole session transcripts travel this path.
        assert!(
            config::DEFAULT_HUB_URL.starts_with("https://"),
            "the default hub must use TLS: {}",
            config::DEFAULT_HUB_URL
        );
    }

    #[test]
    fn urlencode_handles_paths_and_utf8() {
        // A repo origin is a URL; the `:` and `/` in it must be encoded or they break the
        // query string.
        assert_eq!(
            urlencode("git@github.com:o/r.git"),
            "git%40github.com%3Ao%2Fr.git"
        );
        // A CJK query term is percent-encoded per UTF-8, one byte at a time; the Chinese
        // literal is the fixture exercising multi-byte input, so it stays Chinese.
        assert_eq!(urlencode("缓存"), "%E7%BC%93%E5%AD%98");
        // Unreserved characters are left alone.
        assert_eq!(urlencode("a-b_c.d~e"), "a-b_c.d~e");
    }

    #[test]
    fn copying_sends_the_exact_source_identity_with_the_name() {
        let id = "00000000-0000-0000-0000-000000000001";
        let body = clone_agent_request(Some("photo-copy"), id);
        assert_eq!(body["name"], "photo-copy");
        assert_eq!(body["expected_source_agent_id"], id);
        assert_eq!(body.as_object().unwrap().len(), 2);
    }

    /// Minting an invitation posts the role and the pinned identity to the repository's
    /// invitation collection, plus `session_id` exactly when the link opens a session. A body
    /// that dropped `expected_agent_id` is refused by the hub; one that omitted `session_id` for
    /// a session invitation leaves that session's invitations uncounted, and one that named a
    /// session for a repository invitation counts it against a page the link never opens.
    #[test]
    fn an_invitation_names_the_session_only_when_its_link_opens_one() {
        let id = "00000000-0000-0000-0000-000000000001";
        let session = format!("agit-{}", "c".repeat(40));
        let token = "ab".repeat(32);
        let reply = serde_json::json!({
            "invitation": {"id": "inv-1", "role": "read", "created_by": "alice", "created_at": "2026-09-23T00:00:00Z"},
            "token": token,
        })
        .to_string();
        let (base, hub) = fake_hub(2, move |_| (200, reply.clone()));
        let created = client(&base)
            .create_invitation("alice", "notes", "read", id, None)
            .unwrap();
        assert_eq!(created.token, token);
        assert_eq!(created.invitation.id, "inv-1");
        assert_eq!(created.invitation.role, "read");
        client(&base)
            .create_invitation("alice", "notes", "read", id, Some(&session))
            .unwrap();

        let seen = hub.join().unwrap();
        let bodies: Vec<serde_json::Value> = seen
            .iter()
            .map(|request| {
                assert!(
                    request.starts_with("POST /api/agents/alice/notes/invitations HTTP/1.1\r\n"),
                    "{request}"
                );
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
            })
            .collect();
        assert_eq!(
            bodies,
            [
                serde_json::json!({"role": "read", "expected_agent_id": id}),
                serde_json::json!({"role": "read", "expected_agent_id": id, "session_id": session}),
            ]
        );
    }

    /// A reuse receipt posts to the source session's `reuses` collection with the mode, the
    /// full source commit and this process's operation id, under the caller's token, and a
    /// `204` with no body counts as success. Decoding the answer as JSON would turn every
    /// accepted receipt into an error; dropping the token would record the caller as anonymous,
    /// so the Hub could not tell the repository owner's own runs apart.
    #[test]
    fn a_reuse_receipt_posts_the_source_point_under_the_callers_token() {
        use super::super::reuse::{ReuseMode, SessionReuse};
        let session = format!("agit-{}", "a".repeat(40));
        let commit = "b".repeat(40);
        let (base, hub) = fake_hub(2, |_| (204, String::new()));
        let fork = SessionReuse::new("alice", "notes", &session, &commit, ReuseMode::Fork).unwrap();
        Client::for_hub_with_token(&base, "at-reader")
            .record_session_reuse(&fork)
            .unwrap();
        let resume =
            SessionReuse::new("alice", "notes", &session, &commit, ReuseMode::Continue).unwrap();
        client(&base).record_session_reuse(&resume).unwrap();

        let seen = hub.join().unwrap();
        for (request, mode, token) in [
            (&seen[0], "fork", Some("at-reader")),
            (&seen[1], "continue", None),
        ] {
            assert!(
                request.starts_with(&format!(
                    "POST /api/agents/alice/notes/sessions/{session}/reuses HTTP/1.1\r\n"
                )),
                "{request}"
            );
            let (head, body) = request.split_once("\r\n\r\n").unwrap();
            let authorization = head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("authorization")
                    .then(|| value.trim())
            });
            assert_eq!(
                authorization,
                token.map(|token| format!("Bearer {token}")).as_deref(),
                "{head}"
            );
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(
                body,
                serde_json::json!({
                    "mode": mode,
                    "commit": commit,
                    "operation_id": super::super::git::operation_id(),
                })
            );
        }
    }

    #[test]
    fn opening_a_pr_fences_both_the_source_object_and_exact_local_head() {
        let id = "00000000-0000-0000-0000-000000000001";
        let head = "1111111111111111111111111111111111111111";
        let body = pr_create_request(
            "alice",
            "photo-copy",
            id,
            "topic",
            head,
            "main",
            Some("ready"),
        );
        assert_eq!(body["source_owner"], "alice");
        assert_eq!(body["source_name"], "photo-copy");
        assert_eq!(body["expected_source_agent_id"], id);
        assert_eq!(body["source_branch"], "topic");
        assert_eq!(body["source_head"], head);
        assert_eq!(body["target_branch"], "main");
        assert_eq!(body["message"], "ready");
        assert_eq!(body.as_object().unwrap().len(), 7);
    }

    fn api_err(status: u16, kind: &str, detail: &str) -> ApiError {
        ApiError {
            status,
            kind: kind.into(),
            detail: detail.into(),
            base: "http://h".into(),
            remedies: Vec::new(),
            refused_refs: Vec::new(),
            subject: None,
            suggested: None,
        }
    }

    #[test]
    fn terminal_authentication_category_survives_context_without_prose_inference() {
        use crate::ExitCode;
        use crate::commands::terminal_error_code;
        for fallback in [
            ExitCode::Usage,
            ExitCode::Failure,
            ExitCode::Network,
            ExitCode::Precondition,
        ] {
            let typed = anyhow::Error::new(api_err(401, "opaque", "opaque failure"))
                .context("outer command diagnosis");
            assert_eq!(terminal_error_code(&typed, fallback), ExitCode::Auth);
            let text = anyhow::anyhow!("HTTP 401; unauthorized; run agit login");
            assert_eq!(terminal_error_code(&text, fallback), fallback);
            for status in [403, 404, 409, 500] {
                let other = anyhow::Error::new(api_err(status, "unauthorized", "HTTP 401"));
                assert_eq!(terminal_error_code(&other, fallback), fallback);
            }
        }
    }

    #[test]
    fn optional_remedies_do_not_discard_human_errors_or_accept_server_commands() {
        for (wire, expected) in [
            (serde_json::Value::Null, vec![]),
            (serde_json::json!("authenticate"), vec![]),
            (serde_json::json!({"kind": "authenticate"}), vec![]),
            (serde_json::json!([]), vec![]),
            (
                serde_json::json!([null, {}, "authenticate", {"kind": "future"}]),
                vec![],
            ),
            (
                serde_json::json!([{"kind": "authenticate", "argv": ["server-command"]}]),
                vec![],
            ),
            (
                serde_json::json!([{"kind": "authenticate"}]),
                vec![Remediation::Authenticate {}],
            ),
        ] {
            let body: ErrorBody = serde_json::from_value(serde_json::json!({
                "error": "synthetic account error",
                "kind": "unauthorized",
                "fix": wire,
            }))
            .unwrap();
            assert_eq!(body.error, "synthetic account error");
            assert_eq!(body.kind, "unauthorized");
            assert_eq!(body.remedies(401), expected);
        }
        let old: ErrorBody =
            serde_json::from_str(r#"{"error":"legacy","kind":"unauthorized"}"#).unwrap();
        assert!(old.remedies(401).is_empty());
    }

    #[test]
    fn terminal_remedies_are_explicit_deduplicated_and_bound_to_the_failed_request() {
        let _home = CredentialTestHome::new();
        let mut api = api_err(401, "unauthorized", "synthetic refused");
        api.remedies = vec![Remediation::Authenticate {}, Remediation::Authenticate {}];
        let error = anyhow::Error::new(api).context("operation refused");
        let passive = crate::commands::fix::Scope::enter();
        assert!(format!("{error:#}").contains("synthetic refused"));
        assert!(format!("{error}").contains("operation refused"));
        assert!(passive.finish(7).fix.is_empty());

        unsafe { std::env::set_var("AGIT_HUB_URL", "https://different.invalid") };
        let scope = crate::commands::fix::Scope::enter();
        crate::commands::fix::register_terminal_api_error(&error);
        crate::commands::fix::register_terminal_api_error(&error);
        let actions = serde_json::to_value(scope.finish(5).fix).unwrap();
        assert_eq!(actions.as_array().unwrap().len(), 1);
        assert_eq!(
            actions[0]["argv"],
            serde_json::json!(["agit", "login", "--hub", "http://h"])
        );
        assert_eq!(actions[0]["env"]["AGIT_HUB_URL"], "http://h");
        assert_eq!(actions[0]["requires_interaction"], true);

        let ordinary = crate::commands::fix::Scope::enter();
        crate::commands::fix::register_terminal_api_error(&anyhow::Error::new(api_err(
            401,
            "unauthorized",
            "sign in",
        )));
        crate::commands::fix::register_terminal_api_error(&anyhow::anyhow!("HTTP 401; agit login"));
        assert!(ordinary.finish(5).fix.is_empty());
    }

    #[test]
    fn not_found_message_does_not_reveal_existence() {
        // A private agent must be indistinguishable from "does not exist" to a user without
        // access, otherwise agent names can be enumerated.
        let msg = api_err(404, "not_found", "no such agent").to_string();
        assert!(
            msg.contains("not exist") && msg.contains("private"),
            "the 404 wording must blur the two cases: {msg}"
        );
        // A repository lookup names the repository and the Hub in one sentence, in the product's
        // words, still without telling missing from private.
        let mut lookup = api_err(404, "not_found", "agent alice/app was not found on the Hub");
        lookup.base = "https://hub.example/".into();
        lookup.subject = Some("alice/app".into());
        assert_eq!(
            lookup.to_string(),
            "Repository alice/app isn't on hub.example, or it's private and this account can't see it."
        );
    }

    /// The server's wording must appear verbatim in the error the user sees.
    ///
    /// This pins a real bug: with a hardcoded explanation per status code, "this name is
    /// revoked, pick a new one" is displayed as "that name is taken. Pick another name." — and
    /// that is exactly the sentence the user most needs to understand.
    #[test]
    fn server_wording_is_relayed_verbatim() {
        let detail = "this name is revoked; re-registering will not bring it back, pick a new one";
        let msg = api_err(409, "conflict", detail).to_string();
        assert!(msg.contains(detail), "{msg}");
        assert!(
            !msg.contains("Pick another name"),
            "no semantics may be invented: {msg}"
        );
        // The hub address always comes along: users connect to the wrong hub often.
        assert!(msg.contains("http://h"), "{msg}");
    }

    #[test]
    fn a_body_less_error_still_reports_the_status() {
        // A response rewritten by a proxy, or a hub answering with non-JSON, must not be silent.
        let msg = api_err(502, "", "").to_string();
        assert!(msg.contains("502"), "{msg}");
    }

    /// The collaborator list is a **bare array**, not `{"collaborators": [...]}`.
    ///
    /// Decoding one wrapper layer too many makes `agit repo collab list` report "invalid type:
    /// map, expected a sequence" — serde's internal wording, which never mentions collaborators
    /// and leaves the reader with no idea which end to look at.
    #[test]
    fn collaborators_arrive_as_a_bare_array() {
        let body = r#"[{"username":"alice","role":"write"},{"username":"bob","role":"read"}]"#;
        let rows: Vec<Collaborator> = serde_json::from_str(body).expect("a bare array must decode");
        let got: Vec<(String, String)> = rows.into_iter().map(|c| (c.username, c.role)).collect();
        assert_eq!(
            got,
            [
                ("alice".to_string(), "write".to_string()),
                ("bob".to_string(), "read".to_string())
            ]
        );
        // The wrapped form must not be accepted — it belongs to a different server contract,
        // and decoding both hides a real mismatch.
        assert!(serde_json::from_str::<Vec<Collaborator>>(r#"{"collaborators":[]}"#).is_err());
    }
}
