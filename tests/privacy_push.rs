#![cfg(feature = "cli")]

//! A real Git receiver must see projected ancestry while encrypted snapshots retain the originals.

#[path = "support/lab_env.rs"]
mod lab_env;

#[path = "support/stop_requests.rs"]
mod stop_requests;

use agit::domain::{meta, privacy_envelope::PrivacyEnvelope, repo::Repo, storage, transcript};
use agit::infra::{
    config,
    credentials::{HubCredential, save_at},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use crypto_box::SecretKey;
use lab_env::LabEnv;
use serde_json::json;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[path = "support/publication_http.rs"]
mod publication_http;
#[path = "support/startup_cache.rs"]
mod startup_cache;

const AGENT_ID: &str = "9f2c3b53-7fe0-412f-b62a-bf68a6845ce7";
const TRANSPORT_USER_AGENT: &str = "synthetic-publisher-transport";

#[derive(Default)]
struct RuleCloud {
    dictionary: Vec<(String, serde_json::Value)>,
    policy: Vec<(String, serde_json::Value)>,
    unavailable: bool,
    inventories: usize,
}

impl RuleCloud {
    fn answer(&mut self, method: &str, path: &str, body: &[u8]) -> (u16, serde_json::Value) {
        if path == "/api/me/privacy/key" {
            return (
                200,
                json!({"account_id":"account-1","version":1,"key":STANDARD.encode([7;32])}),
            );
        }
        let policy = path.starts_with("/api/me/privacy/policy/");
        if policy && self.unavailable {
            return (503, json!({"error":"policy unavailable"}));
        }
        let prefix = if policy {
            "/api/me/privacy/policy/packages"
        } else {
            "/api/me/privacy/packages"
        };
        let packages = if policy {
            &mut self.policy
        } else {
            &mut self.dictionary
        };
        if let Some(query) = path.strip_prefix(&format!("{prefix}?after=")) {
            self.inventories += usize::from(policy);
            let after: usize = query.split('&').next().unwrap().parse().unwrap();
            return (
                200,
                json!({"packages":packages.iter().enumerate().filter(|(i,_)|(i+1)*3 > after).map(|(i,(id,envelope))|
                json!({"package_id":id,"dictionary_id":envelope["dictionary_id"],"key_version":1,"sequence":(i+1)*3})).collect::<Vec<_>>(),"next_after":null}),
            );
        }
        let id = path
            .strip_prefix(&format!("{prefix}/"))
            .expect("privacy package route");
        if method == "PUT" {
            let envelope: serde_json::Value = serde_json::from_slice(body).unwrap();
            let index = packages
                .iter()
                .position(|(saved, _)| saved == id)
                .unwrap_or_else(|| {
                    packages.push((id.into(), envelope.clone()));
                    packages.len() - 1
                });
            assert_eq!(packages[index].1, envelope);
            (200, json!({"package_id":id,"sequence":(index+1)*3}))
        } else {
            (
                200,
                packages
                    .iter()
                    .find(|(saved, _)| saved == id)
                    .unwrap()
                    .1
                    .clone(),
            )
        }
    }
}

struct Hub {
    base: String,
    rules: Arc<Mutex<RuleCloud>>,
    posts: Arc<AtomicUsize>,
    manifests: Arc<Mutex<Vec<serde_json::Value>>>,
    registrations: Arc<AtomicUsize>,
    deny: Arc<AtomicBool>,
    unsupported_policy: Arc<AtomicBool>,
    /// Sessions a client from before encrypted publication was retired registers encrypted. Once
    /// one leaves the set, it continues as plain at its next revision when a writer registers it
    /// plain, once.
    legacy_encrypted: Arc<Mutex<std::collections::BTreeSet<String>>>,
    corrupt_receipt: Arc<AtomicBool>,
    /// The repository's location answers 404, as it does for a reader who lost access to it.
    location_gone: Arc<AtomicBool>,
    /// The Hub doesn't advertise the carried-record proof declaration.
    undeclared: Arc<AtomicBool>,
    /// The requests that carried the carried-record proof declaration, by method and path.
    declarations: Arc<Mutex<Vec<String>>>,
    creations: Arc<AtomicUsize>,
    viewing_public: Arc<Mutex<String>>,
    visibility: Arc<Mutex<&'static str>>,
    key_version: Arc<AtomicUsize>,
    key_requests: Arc<AtomicUsize>,
    /// Every publication preview request body, in arrival order.
    previews: Arc<Mutex<Vec<serde_json::Value>>>,
    /// A ref the next strategy registration moves before answering: `(name, oid)`.
    move_on_strategy: Arc<Mutex<Option<(String, String)>>>,
    /// How many more strategy registrations the Hub accepts before it answers 500, as a Hub whose
    /// database refused the registration does; `None` accepts every one.
    strategy_budget: Arc<Mutex<Option<usize>>>,
    /// The `max_new_commits` the Hub publishes in its configuration.
    max_new_commits: Arc<AtomicUsize>,
    /// A ref whose arrival on the Hub makes the repository public.
    publicize_when: Arc<Mutex<Option<String>>>,
    /// A ref withdrawn from the caller: Git transport hides it, and a preview planning it is
    /// refused by name, as a Hub advertising `publication_planned_refs` does.
    withdrawn: Arc<Mutex<Option<String>>>,
    /// Publication previews fail as unavailable, answering nothing about the refs they plan.
    previews_unavailable: Arc<AtomicBool>,
    /// Receives the Hub refuses as `publication_refs_moved`, one per receive, in order: each
    /// first moves a ref `(name, oid)`, as another member's push between a preview and its receive
    /// does, and with a visibility also gives the repository that visibility.
    refuse_moved: Arc<Mutex<Vec<(String, String, Option<&'static str>)>>>,
    /// While set, receives go through until one carries this oid, such as a later part's tip; the
    /// refusals start there.
    refuse_moved_from: Arc<Mutex<Option<String>>>,
    /// A file the Hub writes as it refuses a receive as `publication_refs_moved`, standing in for
    /// a setting the person changes on this computer between the refusal and the retry.
    write_on_refusal: Arc<Mutex<Option<(PathBuf, String)>>>,
    /// The refusal line the next refusal carries instead of `publication_refs_moved`, such as one
    /// the client does not retry.
    refuse_with: Arc<Mutex<Option<&'static str>>>,
    /// The next repository creation finds the name taken: the repository appears, as one made
    /// by someone else between the push's lookup and its creation, and the Hub answers 409.
    taken_on_create: Arc<AtomicBool>,
    /// The next receive is applied, but its answer is lost: the client gets a 502, as when a
    /// proxy gives up on a push the Hub went on to take.
    lose_receive_answer: Arc<AtomicBool>,
    /// How the next receives fail, one per receive, in order (see [`Cut`]).
    cut_receives: Arc<Mutex<Vec<Cut>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

/// How the Hub's edge answers a receive it cuts off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    /// 504 after the Hub took the push: only the answer is lost.
    AfterApplying,
    /// 504 before the Hub took anything.
    BeforeApplying,
    /// 403, before anything is taken: a refusal, not a Hub that didn't answer. It stays in place,
    /// refusing every receive, as the Hub refuses the same push again, until the test clears it.
    Refused,
    /// The Hub's refusal of a receive that met another write to the repository, before anything
    /// is taken, in the bytes the Hub sends.
    Busy,
}

impl Hub {
    fn start(root: &Path, viewing_key: [u8; 32]) -> Self {
        let key = SecretKey::from(viewing_key);
        let public = STANDARD.encode(key.public_key().as_bytes());
        let viewing_public = Arc::new(Mutex::new(public.clone()));
        let served_public = Arc::clone(&viewing_public);
        let key_version = Arc::new(AtomicUsize::new(1));
        let served_version = Arc::clone(&key_version);
        let key_requests = Arc::new(AtomicUsize::new(0));
        let requested_keys = Arc::clone(&key_requests);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let url = format!("{base}/alice/app.git");
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let posts = Arc::new(AtomicUsize::new(0));
        let received = Arc::clone(&posts);
        let manifests = Arc::new(Mutex::new(Vec::new()));
        let recorded_manifests = Arc::clone(&manifests);
        let registrations = Arc::new(AtomicUsize::new(0));
        let registered = Arc::clone(&registrations);
        let deny = Arc::new(AtomicBool::new(false));
        let denied = Arc::clone(&deny);
        let unsupported_policy = Arc::new(AtomicBool::new(false));
        let unsupported = Arc::clone(&unsupported_policy);
        let legacy_encrypted = Arc::new(Mutex::new(std::collections::BTreeSet::<String>::new()));
        let legacy = Arc::clone(&legacy_encrypted);
        let corrupt_receipt = Arc::new(AtomicBool::new(false));
        let corrupting = Arc::clone(&corrupt_receipt);
        let location_gone = Arc::new(AtomicBool::new(false));
        let gone = Arc::clone(&location_gone);
        let undeclared = Arc::new(AtomicBool::new(false));
        let without_declaration = Arc::clone(&undeclared);
        let declarations = Arc::new(Mutex::new(Vec::new()));
        let declared_requests = Arc::clone(&declarations);
        let confirmations = Arc::new(AtomicUsize::new(0));
        let confirmed = Arc::clone(&confirmations);
        let creations = Arc::new(AtomicUsize::new(0));
        let created = Arc::clone(&creations);
        let previews = Arc::new(Mutex::new(Vec::new()));
        let recorded_previews = Arc::clone(&previews);
        let move_on_strategy = Arc::new(Mutex::new(None::<(String, String)>));
        let strategy_move = Arc::clone(&move_on_strategy);
        let strategy_budget = Arc::new(Mutex::new(None::<usize>));
        let strategies_left = Arc::clone(&strategy_budget);
        let max_new_commits = Arc::new(AtomicUsize::new(4096));
        let published_limit = Arc::clone(&max_new_commits);
        let withdrawn = Arc::new(Mutex::new(None::<String>));
        let hidden = Arc::clone(&withdrawn);
        let previews_unavailable = Arc::new(AtomicBool::new(false));
        let preview_unavailable = Arc::clone(&previews_unavailable);
        let visibility = Arc::new(Mutex::new("private"));
        let served_visibility = Arc::clone(&visibility);
        let refuse_moved = Arc::new(Mutex::new(
            Vec::<(String, String, Option<&'static str>)>::new(),
        ));
        let moving = Arc::clone(&refuse_moved);
        let refuse_moved_from = Arc::new(Mutex::new(None::<String>));
        let moving_from = Arc::clone(&refuse_moved_from);
        let write_on_refusal = Arc::new(Mutex::new(None::<(PathBuf, String)>));
        let writing = Arc::clone(&write_on_refusal);
        let refuse_with = Arc::new(Mutex::new(None::<&'static str>));
        let refusing_with = Arc::clone(&refuse_with);
        let taken_on_create = Arc::new(AtomicBool::new(false));
        let taking = Arc::clone(&taken_on_create);
        let lose_receive_answer = Arc::new(AtomicBool::new(false));
        let losing_answer = Arc::clone(&lose_receive_answer);
        let cut_receives = Arc::new(Mutex::new(Vec::<Cut>::new()));
        let cutting = Arc::clone(&cut_receives);
        let publicize_when = Arc::new(Mutex::new(None::<String>));
        let publicizing = Arc::clone(&publicize_when);
        let rules = Arc::new(Mutex::new(RuleCloud::default()));
        let serving_rules = rules.clone();
        let resolver_hub = base.clone();
        let root = root.to_owned();
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(300);
            let mut strategy = serde_json::Value::Null;
            let mut preview = serde_json::Value::Null;
            let mut pending_receipt = None;
            let mandatory = r#"{"version":1,"source":"repository","require_envelope":false,"require_session_config":true,"publication_format_version":2,"protected_paths":[]}"#;
            let mandatory_digest =
                agit::domain::privacy_envelope::digest_bytes(mandatory.as_bytes());
            let mut sessions = std::collections::BTreeMap::<String, serde_json::Value>::new();
            let mut policies = std::collections::BTreeMap::<
                String,
                agit::domain::session_grants::SessionGrantPolicy,
            >::new();
            let mut last_request = String::new();
            while !stopping.load(Ordering::Acquire) {
                assert!(
                    Instant::now() < deadline,
                    "mock Hub deadline elapsed after {last_request}"
                );
                let (mut stream, _) = match publication_http::accept(&listener) {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("mock Hub accept failed: {error}"),
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut first = String::new();
                if reader.read_line(&mut first).unwrap() == 0 {
                    continue;
                }
                last_request = first.trim().to_owned();
                let mut words = first.split_whitespace();
                let method = words.next().unwrap();
                let target = words.next().unwrap();
                // The Hub finds a repository whatever the case of its name.
                let target = if target.eq_ignore_ascii_case("/api/agents/alice/app") {
                    "/api/agents/alice/app"
                } else {
                    target
                };
                let mut length = 0;
                let mut content_type = String::new();
                let mut compressed = false;
                let mut user_agent = String::new();
                let mut authenticated = false;
                let mut collaborator_account = false;
                let mut receipt_id = None;
                let mut declared = false;
                let mut receiver_scope = None;
                loop {
                    let mut line = String::new();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    assert_ne!(lower.trim(), "x-desktop-fixture: external");
                    if lower.starts_with("authorization:") {
                        assert!(!authenticated && !collaborator_account);
                    }
                    if let Some(value) = lower.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    if let Some(value) = lower.strip_prefix("content-type:") {
                        content_type = value.trim().to_owned();
                    }
                    compressed |= lower.trim() == "content-encoding: gzip";
                    if let Some(value) = lower.strip_prefix("user-agent:") {
                        user_agent = value.trim().to_owned();
                    }
                    assert!(
                        !lower.starts_with("transfer-encoding:"),
                        "fixture body must be bounded"
                    );
                    authenticated |= lower.trim() == "authorization: bearer synthetic-access";
                    collaborator_account |=
                        lower.trim() == "authorization: bearer synthetic-collaborator";
                    if let Some(value) = lower.strip_prefix("x-agentgit-privacy-preview-id:") {
                        receipt_id = Some(value.trim().to_owned());
                    }
                    declared |= lower.trim() == "x-agentgit-carried-records-proof: v1";
                    if let Some(value) = lower.strip_prefix("x-agentgit-privacy-receiver-scope:") {
                        receiver_scope = Some(value.trim().to_owned());
                    }
                }
                assert!(
                    authenticated || collaborator_account || target == "/api/auth/refresh",
                    "{first}"
                );
                if declared {
                    declared_requests
                        .lock()
                        .unwrap()
                        .push(format!("{method} {target}"));
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                drop(reader);
                if compressed {
                    let mut decoded = Vec::new();
                    flate2::read::GzDecoder::new(body.as_slice())
                        .read_to_end(&mut decoded)
                        .unwrap();
                    body = decoded;
                }
                if target.starts_with("/api/me/privacy/") {
                    let (status, value) =
                        serving_rules.lock().unwrap().answer(method, target, &body);
                    let body = value.to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    continue;
                }
                if (target == "/api/agents/alice/app" && !root.join("alice/app.git").is_dir())
                    || target == "/api/agents/alice/notes"
                {
                    let body = r#"{"error":"repository is unavailable"}"#;
                    write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                    continue;
                }
                // The Hub keeps no publication status for a version it never received.
                if target == format!("/api/repositories/{AGENT_ID}/location")
                    && gone.load(Ordering::Acquire)
                {
                    let body = r#"{"kind":"not_found","error":"source unavailable"}"#;
                    write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                    continue;
                }
                if target.contains("/privacy?ref=") {
                    let body = r#"{"kind":"not_found","error":"version not found"}"#;
                    write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                    continue;
                }
                let contains =
                    |needle: &[u8]| body.windows(needle.len()).any(|value| value == needle);
                if method == "PUT" && target == "/api/agents/alice/app/privacy/strategy" {
                    let mut left = strategies_left.lock().unwrap();
                    if *left == Some(0) {
                        write!(
                            stream,
                            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .unwrap();
                        continue;
                    }
                    if let Some(left) = left.as_mut() {
                        *left -= 1;
                    }
                }
                if target.starts_with("/alice/app.git/") && denied.load(Ordering::Acquire) {
                    write!(
                        stream,
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                    continue;
                }
                if target.starts_with("/api/me/privacy/") {
                    write!(stream, "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    continue;
                }
                let hidden_ref = hidden.lock().unwrap().clone();
                let json = match (method, target) {
                    ("POST", path)
                        if path.starts_with("/api/agents/alice/app/sessions/")
                            && path.ends_with("/reuses") =>
                    {
                        Some(json!({"ok":true}))
                    }
                    // This Hub gives no computer the originals of an encrypted snapshot.
                    ("POST", path)
                        if path.starts_with("/api/agents/alice/app/sessions/")
                            && path.ends_with("/original-key") =>
                    {
                        let body =
                            r#"{"kind":"original_access_denied","error":"no access to originals"}"#;
                        write!(stream, "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                        continue;
                    }
                    (method, path)
                        if path.starts_with("/api/agents/alice/app/sessions/")
                            && path.ends_with("/privacy-config") =>
                    {
                        let session = path
                            .strip_prefix("/api/agents/alice/app/sessions/")
                            .unwrap()
                            .strip_suffix("/privacy-config")
                            .unwrap();
                        if method == "POST" {
                            registered.fetch_add(1, Ordering::AcqRel);
                            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                            assert_eq!(request["expected_repository_id"], AGENT_ID);
                            let mut privacy = request["privacy"].clone();
                            let legacy = legacy.lock().unwrap().contains(session);
                            if legacy {
                                privacy["scheme"] = json!("session_owner_v2");
                            }
                            let mut config = json!({"repository_id":AGENT_ID,"session_id":session,"privacy":privacy,"revision":1,"created_at":"2026-01-01T00:00:00Z"});
                            if let Some(previous) = sessions.get(session)
                                && previous["privacy"]["scheme"] == "session_owner_v2"
                                && request["privacy"]["scheme"] == "plain"
                                && declared
                            {
                                config = previous.clone();
                                config["privacy"]["scheme"] = json!("plain");
                                config["revision"] =
                                    json!(previous["revision"].as_u64().unwrap() + 1);
                                sessions.insert(session.into(), config.clone());
                            }
                            policies.entry(session.into()).or_insert_with(|| {
                                agit::domain::session_grants::SessionGrantPolicy {
                                    agent_id: AGENT_ID.into(),
                                    session_id: session.into(),
                                    grant_scope: agit::domain::session_grants::GrantScope::Session,
                                    policy_revision: 1,
                                    grant_revision: 1,
                                }
                            });
                            if let Some(previous) = sessions.insert(session.into(), config.clone())
                            {
                                assert_eq!(previous, config);
                            }
                        }
                        if session == format!("agit-{}", "b".repeat(40)) {
                            sessions.entry(session.into()).or_insert_with(|| json!({"repository_id":AGENT_ID,"session_id":session,"privacy":{"scheme":"plain","hub":null,"creator":null,"owner":null,"owner_source":"unresolved"},"revision":1,"created_at":"2026-01-01T00:00:00Z"}));
                        }
                        let Some(config) = sessions.get(session) else {
                            let body = r#"{"kind":"session_privacy_unregistered","error":"register this session"}"#;
                            write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                            continue;
                        };
                        let key = if config["privacy"]["scheme"] == "session_owner_v2" {
                            json!({"account_id":config["privacy"]["owner"]["id"],"key_version":served_version.load(Ordering::Acquire),"public_key_algorithm":"x25519","public_key":served_public.lock().unwrap().clone()})
                        } else {
                            serde_json::Value::Null
                        };
                        Some(json!({"config":config,"owner_key":key}))
                    }
                    (method, path)
                        if path.starts_with("/api/agents/alice/app/sessions/")
                            && path.ends_with("/original-grant-policy") =>
                    {
                        use agit::domain::session_grants::{GrantPolicyMutation, GrantScope};
                        if method == "POST" && unsupported.load(Ordering::Acquire) {
                            let body = r#"{"kind":"unsupported","error":"Enabling session-level authorization after disabling it is unsupported."}"#;
                            write!(stream, "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                            continue;
                        }
                        let session = path
                            .strip_prefix("/api/agents/alice/app/sessions/")
                            .unwrap()
                            .strip_suffix("/original-grant-policy")
                            .unwrap();
                        let policy = policies
                            .get_mut(session)
                            .expect("policy requires registration");
                        if method == "GET" {
                            Some(json!(policy))
                        } else {
                            let request: GrantPolicyMutation =
                                serde_json::from_slice(&body).unwrap();
                            request.validate().unwrap();
                            assert_eq!(request.target, policy.target().unwrap());
                            assert_eq!(request.expected_policy_revision, policy.policy_revision);
                            assert_eq!(request.expected_grant_revision, policy.grant_revision);
                            assert_eq!(request.grant_scope, GrantScope::Commit);
                            if policy.grant_scope == GrantScope::Session {
                                policy.grant_scope = GrantScope::Commit;
                                policy.policy_revision += 1;
                                policy.grant_revision += 1;
                            }
                            Some(
                                json!({"policy":policy,"converted_recipients":0,"converted_snapshots":0}),
                            )
                        }
                    }
                    ("POST", "/api/me/session-key/ensure") => {
                        requested_keys.fetch_add(1, Ordering::Acquire);
                        Some(
                            json!({"ready":true,"key":{"account_id":"account-1","key_version":served_version.load(Ordering::Acquire),"public_key_algorithm":"x25519","public_key":served_public.lock().unwrap().clone()}}),
                        )
                    }
                    ("POST", "/api/auth/refresh") => {
                        assert_eq!(
                            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["refresh_token"],
                            "synthetic-refresh"
                        );
                        Some(
                            json!({"account_id":"account-1","username":"alice","access_token":"synthetic-access","refresh_token":"synthetic-refresh","access_expires_at":"2099-01-01T00:00:00Z","refresh_expires_at":"2099-01-01T00:00:00Z"}),
                        )
                    }
                    ("GET", "/api/auth/me") => Some(if collaborator_account {
                        json!({"account_id":"account-2","username":"bob"})
                    } else {
                        json!({"account_id":"account-1","username":"alice"})
                    }),
                    ("POST", "/api/agents") => {
                        let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(request["name"], "app");
                        assert_eq!(request["public"], false);
                        assert_eq!(request["repo_origins"], json!([]));
                        assert!(request["owner"].is_null());
                        // A push creates only a repository that is new.
                        assert_eq!(request["expect_new"], true);
                        let destination = root.join("alice/app.git");
                        assert!(!destination.exists());
                        fs::create_dir_all(&destination).unwrap();
                        git(&destination, &["init", "--bare", "--initial-branch=main"]);
                        git(&destination, &["config", "http.receivepack", "true"]);
                        if taking.swap(false, Ordering::AcqRel) {
                            let body =
                                r#"{"kind":"conflict","error":"this name is taken","fix":[]}"#;
                            write!(stream, "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                            continue;
                        }
                        created.fetch_add(1, Ordering::Release);
                        Some(
                            json!({"agent_id":AGENT_ID,"owner":"alice","name":"app","push_url":url,"web_url":format!("{resolver_hub}/alice/app")}),
                        )
                    }
                    ("PUT", "/api/agents/alice/app/privacy/strategy") => {
                        if let Some((name, oid)) = strategy_move.lock().unwrap().take() {
                            git(&root.join("alice/app.git"), &["update-ref", &name, &oid]);
                        }
                        strategy = serde_json::from_slice(&body).unwrap();
                        assert_eq!(strategy["publication_format_version"], 2);
                        assert_eq!(
                            strategy["summary"],
                            json!({"session_modes":["plain","session_owner_v2"]})
                        );
                        strategy["agent_id"] = json!(AGENT_ID);
                        strategy["mandatory_policy"] = serde_json::from_str(mandatory).unwrap();
                        strategy["mandatory_policy_digest"] = json!(mandatory_digest);
                        Some(strategy.clone())
                    }
                    ("POST", "/api/agents/alice/app/privacy/publication/preview") => {
                        if preview_unavailable.load(Ordering::Acquire) {
                            let body = r#"{"error":"unavailable"}"#;
                            write!(stream, "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                            continue;
                        }
                        preview = serde_json::from_slice(&body).unwrap();
                        recorded_previews.lock().unwrap().push(preview.clone());
                        let planned = preview
                            .as_object_mut()
                            .unwrap()
                            .remove("planned_refs")
                            .expect("a Hub that advertises planned refs gets them");
                        if let Some(name) = &hidden_ref
                            && planned.as_array().unwrap().contains(&json!(name))
                        {
                            let body = json!({"kind":"refs_withdrawn","error":"these refs are withdrawn on the Hub","fix":[],"refused_refs":[name]}).to_string();
                            write!(stream, "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                            continue;
                        }
                        assert_eq!(preview["policy_digest"], strategy["policy_digest"]);
                        assert_eq!(
                            preview["expected_refs_digest"],
                            remote_refs_digest(&root.join("alice/app.git"), hidden_ref.as_deref())
                        );
                        assert_eq!(preview["envelope_format_version"], 2);
                        let manifest: agit::domain::session_privacy::SessionPublicationManifest =
                            serde_json::from_value(preview["manifest"].clone()).unwrap();
                        manifest.validate().unwrap();
                        recorded_manifests
                            .lock()
                            .unwrap()
                            .push(preview["manifest"].clone());
                        assert_eq!(
                            preview["snapshot_digest"],
                            agit::domain::privacy_envelope::digest_bytes(
                                &serde_json::to_vec(&manifest).unwrap()
                            )
                        );
                        assert_eq!(
                            preview["receiver_scope"],
                            format!("sessions:{}:{AGENT_ID}", served_visibility.lock().unwrap())
                        );
                        preview["preview_id"] =
                            json!(format!("preview-{}", confirmed.load(Ordering::Acquire)));
                        preview["mandatory_policy_digest"] = json!(mandatory_digest);
                        let mut response = preview.clone();
                        response["expires_at"] = json!(
                            (chrono::Utc::now() + chrono::Duration::minutes(10)).to_rfc3339()
                        );
                        Some(response)
                    }
                    ("POST", "/api/agents/alice/app/privacy/publication/confirm") => {
                        let mut request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        request["mandatory_policy_digest"] = json!(mandatory_digest);
                        assert_eq!(request, preview);
                        confirmed.fetch_add(1, Ordering::Release);
                        pending_receipt = Some(preview.clone());
                        if corrupting.load(Ordering::Acquire) {
                            request["target_refs_digest"] = json!(
                                agit::domain::privacy_envelope::digest_bytes(b"another snapshot")
                            );
                        }
                        Some(request)
                    }
                    ("GET", "/api/agents/alice/app") => Some(
                        json!({"agent_id":AGENT_ID,"owner":"alice","name":"app","clone_url":url,"visibility":*served_visibility.lock().unwrap()}),
                    ),
                    // Where the repository lives now, asked before a session's privacy status.
                    ("GET", path) if path == format!("/api/repositories/{AGENT_ID}/location") => {
                        Some(
                            json!({"agent_id":AGENT_ID,"owner":"alice","name":"app","clone_url":url}),
                        )
                    }
                    // A publication plans against the limits the Hub publishes.
                    ("GET", "/api/hub/config") => Some(json!({
                        "mode":"live",
                        "limits":{"push":{
                            "max_new_commits":published_limit.load(Ordering::Acquire),
                            "max_request_bytes":2147483648u64
                        }},
                        "capabilities": if without_declaration.load(Ordering::Acquire) {
                            json!({"publication_planned_refs":true})
                        } else {
                            json!({"publication_planned_refs":true,"carried_records_proof":["v1"]})
                        }
                    })),
                    _ => None,
                };
                if let Some(json) = json {
                    let body = json.to_string();
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                } else {
                    assert!(
                        target.starts_with("/alice/app.git/"),
                        "unexpected request: {first}"
                    );
                    let refusal = (method == "POST" && target.ends_with("/git-receive-pack"))
                        .then(|| {
                            let mut from = moving_from.lock().unwrap();
                            if from.as_ref().is_some_and(|oid| !contains(oid.as_bytes())) {
                                return None;
                            }
                            *from = None;
                            let mut queued = moving.lock().unwrap();
                            (!queued.is_empty()).then(|| queued.remove(0))
                        })
                        .flatten();
                    if let Some((name, oid, visibility)) = refusal {
                        git(&root.join("alice/app.git"), &["update-ref", &name, &oid]);
                        if let Some(visibility) = visibility {
                            *served_visibility.lock().unwrap() = visibility;
                        }
                        if let Some((path, contents)) = writing.lock().unwrap().take() {
                            fs::create_dir_all(path.parent().unwrap()).unwrap();
                            fs::write(path, contents).unwrap();
                        }
                        // Framed as the Hub frames a refusal a client acts on, so git prints its
                        // kind: a fatal packet, inside the side band when the push asked for one.
                        let line = refusing_with.lock().unwrap().take().unwrap_or(
                            "ERR HTTP 409 publication_refs_moved: the repository changed after this publication was previewed; preview it again\n",
                        );
                        let mut packet = format!("{:04x}{line}", line.len() + 4);
                        if contains(b"side-band") {
                            packet = format!("{:04x}\u{1}{packet}", packet.len() + 5);
                        }
                        let body = format!("{packet}0000");
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-receive-pack-result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                        continue;
                    }
                    let cut = (method == "POST" && target.ends_with("/git-receive-pack"))
                        .then(|| {
                            let mut queued = cutting.lock().unwrap();
                            match queued.first() {
                                Some(Cut::Refused) => Some(Cut::Refused),
                                Some(_) => Some(queued.remove(0)),
                                None => None,
                            }
                        })
                        .flatten();
                    if cut == Some(Cut::Busy) {
                        pending_receipt.take();
                        let line = "ERR HTTP 503 repository_busy: another write to this repository is still in progress; nothing was changed. Retry the push.\n";
                        let mut packet = format!("{:04x}{line}", line.len() + 4);
                        if contains(b"side-band") {
                            packet = format!("{:04x}\u{1}{packet}", packet.len() + 5);
                        }
                        let body = format!("{packet}0000");
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-receive-pack-result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                        continue;
                    }
                    if let Some(answer @ (Cut::BeforeApplying | Cut::Refused)) = cut {
                        // The receipt is spent all the same, as the Hub spends a preview once.
                        pending_receipt.take();
                        let status = if answer == Cut::Refused {
                            "403 Forbidden"
                        } else {
                            "504 Gateway Timeout"
                        };
                        let _ = write!(
                            stream,
                            "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        continue;
                    }
                    if method == "POST" && target.ends_with("/git-receive-pack") {
                        assert_eq!(user_agent, TRANSPORT_USER_AGENT);
                        let receipt: serde_json::Value = pending_receipt
                            .take()
                            .expect("receive needs a single-use confirmation");
                        assert_eq!(receipt_id.as_deref(), receipt["preview_id"].as_str());
                        assert_eq!(
                            receiver_scope.as_deref(),
                            receipt["receiver_scope"].as_str()
                        );
                        assert_eq!(
                            receipt["expected_refs_digest"],
                            remote_refs_digest(&root.join("alice/app.git"), hidden_ref.as_deref())
                        );
                        assert!(
                            body.windows(b" atomic".len())
                                .any(|value| value == b" atomic"),
                            "receipt-bound receive must request atomic refs"
                        );
                        received.fetch_add(1, Ordering::Release);
                    }
                    let (path, query) = target.split_once('?').unwrap_or((target, ""));
                    let mut command = git_command(&root);
                    if let Some(name) = &hidden_ref {
                        command
                            .env("GIT_CONFIG_COUNT", "1")
                            .env("GIT_CONFIG_KEY_0", "transfer.hideRefs")
                            .env("GIT_CONFIG_VALUE_0", name);
                    }
                    let mut child = command
                        .arg("http-backend")
                        .env("GIT_PROJECT_ROOT", &root)
                        .env("GIT_HTTP_EXPORT_ALL", "1")
                        .env("REQUEST_METHOD", method)
                        .env("PATH_INFO", path)
                        .env("QUERY_STRING", query)
                        .env("CONTENT_TYPE", content_type)
                        .env("CONTENT_LENGTH", body.len().to_string())
                        .env("REMOTE_USER", "alice")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                        .unwrap();
                    child.stdin.take().unwrap().write_all(&body).unwrap();
                    let response = child.wait_with_output().unwrap();
                    assert!(response.status.success(), "{response:?}");
                    if method == "POST" && target.ends_with("/git-receive-pack") {
                        assert_eq!(
                            preview["target_refs_digest"],
                            remote_refs_digest(&root.join("alice/app.git"), hidden_ref.as_deref())
                        );
                        let mut publicizing = publicizing.lock().unwrap();
                        if publicizing.as_ref().is_some_and(|name| {
                            !git(&root.join("alice/app.git"), &["for-each-ref", name]).is_empty()
                        }) {
                            *publicizing = None;
                            *served_visibility.lock().unwrap() = "public";
                        }
                    }
                    let split = response
                        .stdout
                        .windows(4)
                        .position(|bytes| bytes == b"\r\n\r\n")
                        .unwrap();
                    let header = std::str::from_utf8(&response.stdout[..split]).unwrap();
                    assert!(!header.contains("Status:"), "{header}");
                    let body = &response.stdout[split + 4..];
                    if cut == Some(Cut::AfterApplying) {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        continue;
                    }
                    if method == "POST"
                        && target.ends_with("/git-receive-pack")
                        && losing_answer.swap(false, Ordering::AcqRel)
                    {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        continue;
                    }
                    // Access probes may close after the response headers.
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\n{header}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(body);
                }
            }
        });
        Self {
            base,
            rules,
            posts,
            manifests,
            registrations,
            deny,
            unsupported_policy,
            legacy_encrypted,
            corrupt_receipt,
            location_gone,
            undeclared,
            declarations,
            creations,
            viewing_public,
            visibility,
            key_version,
            key_requests,
            previews,
            move_on_strategy,
            strategy_budget,
            max_new_commits,
            publicize_when,
            withdrawn,
            previews_unavailable,
            refuse_moved,
            refuse_moved_from,
            write_on_refusal,
            refuse_with,
            taken_on_create,
            lose_receive_answer,
            cut_receives,
            stop,
            worker: Some(worker),
        }
    }
}

/// The digest of the refs the caller is shown: every ref but `hidden`.
fn remote_refs_digest(repository: &Path, hidden: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    let output = git(
        repository,
        &["for-each-ref", "--format=%(refname)%00%(objectname)"],
    );
    let mut refs: Vec<_> = output
        .lines()
        .filter(|line| hidden.is_none_or(|hidden| line.split('\0').next() != Some(hidden)))
        .collect();
    refs.sort();
    let mut digest = Sha256::new();
    for reference in refs {
        digest.update(reference.as_bytes());
        digest.update(b"\n");
    }
    format!("sha256:{}", hex::encode(digest.finalize()))
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let result = publication_http::join(self.worker.take().unwrap());
        if !thread::panicking() {
            result.unwrap();
        }
    }
}

fn desktop_settings(command: &mut Command, base: &str) {
    command.env("GIT_CONFIG_COUNT", "11");
    command.env("GIT_CONFIG_KEY_5", format!("http.{base}.extraHeader"));
    command.env("GIT_CONFIG_VALUE_5", "X-Desktop-Fixture: external");
    let scopes = [
        "https://desktop.example.test",
        "https://staging.example.test",
    ];
    for (group, host) in scopes.iter().enumerate() {
        let scope = format!("{host}/backend-api/codex/sites/git/");
        for (offset, (section, field, value)) in [
            ("credential", "helper", ""),
            ("credential", "helper", "synthetic-scoped-helper"),
            ("credential", "useHttpPath", "true"),
            ("http", "proactiveAuth", "auto"),
            ("http", "followRedirects", "false"),
        ]
        .iter()
        .enumerate()
        {
            let index = [8, 2, 10, 4, 0, 3, 9, 1, 7, 6][5 * group + offset];
            command.env(
                format!("GIT_CONFIG_KEY_{index}"),
                format!("{section}.{scope}.{field}"),
            );
            command.env(format!("GIT_CONFIG_VALUE_{index}"), value);
        }
    }
}

fn release_fixture_checkout(repo: &Repo, branch: &str) {
    let listing = repo.git(&["worktree", "list", "--porcelain"]).unwrap();
    let expected = format!("branch refs/heads/{branch}");
    for entry in listing.split("\n\n") {
        if entry.lines().any(|line| line == expected)
            && let Some(path) = entry
                .lines()
                .find_map(|line| line.strip_prefix("worktree "))
            && Path::new(path).canonicalize().unwrap() != repo.root().canonicalize().unwrap()
        {
            repo.git(&["worktree", "remove", "--force", path]).unwrap();
        }
    }
}

fn git_command(root: &Path) -> Command {
    let mut command = Command::new("git");
    command.env_clear_local();
    for name in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("empty-config"));
    command
}

/// Runs agit with `args` at a terminal, answering each of `questions` with Enter (its default)
/// once the screen shows it, in order; the exit code and everything the terminal showed.
#[cfg(all(unix, feature = "rc"))]
fn at_terminal(
    root: &Path,
    home: &Path,
    hub: &str,
    args: &[&str],
    questions: &[&str],
) -> (u32, String) {
    let mut command = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_agit"));
    command.env_clear_local();
    for (name, value) in git_command(root).get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        }
    }
    command.env("AGIT_HOME", home);
    command.env("AGIT_HUB_URL", hub);
    command.env("AGIT_TUI", "0");
    command.env("AGIT_USE_SYSTEM_GIT", "1");
    command.env(
        "AGIT_SECRETS_KEYSTORE",
        if cfg!(unix) { "file" } else { "os" },
    );
    command.env("NO_COLOR", "1");
    command.env("TERM", "xterm-256color");
    command.cwd(root);
    command.args(args);
    // Wide enough that no question is drawn across two lines.
    let pty = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize {
            rows: 24,
            cols: 240,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut reader = pty.master.try_clone_reader().unwrap();
    let mut writer = pty.master.take_writer().unwrap();
    let screen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let shared = std::sync::Arc::clone(&screen);
    let output = std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(read) = reader.read(&mut chunk) {
            if read == 0 {
                break;
            }
            shared.lock().unwrap().extend_from_slice(&chunk[..read]);
        }
    });
    let mut child = pty.slave.spawn_command(command).unwrap();
    drop(pty.slave);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut answered = 0;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        let shown = String::from_utf8_lossy(&screen.lock().unwrap()).into_owned();
        if let Some(question) = questions.get(answered)
            && shown.contains(question)
        {
            writer.write_all(b"\r").unwrap();
            writer.flush().unwrap();
            answered += 1;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            panic!("no exit within a minute: {shown}");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    drop(writer);
    drop(pty.master);
    output.join().unwrap();
    let shown = String::from_utf8_lossy(&screen.lock().unwrap()).into_owned();
    assert_eq!(
        answered,
        questions.len(),
        "a question never showed: {shown}"
    );
    (status.exit_code(), shown)
}

/// Writes a session snapshot into the worktree as agit commits one: the tree then holds the
/// events its LOG names and no others.
fn write_snapshot(root: &Path, log: &str, view: &str) -> anyhow::Result<()> {
    match fs::remove_dir_all(root.join(meta::EVENTS_DIR)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    storage::write_snapshot(root, log, view)
}

/// The commit the Hub holds for `local` on `branch` once a push published it: `local` itself, or
/// the published form the checkout's publication record names for it. A push sends a published
/// form whenever it changes what it sends, and the author's home in a session's directory is
/// enough for that.
fn published_form(repo: &Repo, branch: &str, local: &str) -> String {
    agit::domain::privacy_git::published_copies(repo, branch)
        .into_iter()
        .find(|(_, source)| source == local)
        .map_or_else(|| local.to_owned(), |(public, _)| public)
}

fn git(root: &Path, args: &[&str]) -> String {
    let out = git_command(root)
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[track_caller]
fn assert_success(out: &Output) {
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Creation and Git receive require consent and exact receipts; retries preserve session authority.
/// Projected Git uploads use the publisher's configured transport preferences.
/// Explicit plain selection survives renames and retries without changing source history or other sessions.
#[test]
fn session_push_registers_owner_and_preserves_mixed_history_and_immutable_retries() {
    use agit::domain::session_privacy::{AccountIdentity, CommitterAttribution, SessionPrivacy};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let key = SecretKey::from([25; 32]);
    let hub = Hub::start(&remote_root, key.to_bytes());
    // Sessions this test publishes encrypted were registered that way by clients from before
    // encrypted publication was retired.
    for session in ["a", "f"] {
        hub.legacy_encrypted
            .lock()
            .unwrap()
            .insert(format!("agit-{}", session.repeat(40)));
    }
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run_at = |args: &[&str], automatic: bool, selected_home: &Path, dir: &Path| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(dir)
            .env("AGIT_HOME", selected_home)
            .env("CODEX_HOME", selected_home.join("codex"))
            .env("CLAUDE_CONFIG_DIR", selected_home.join("claude"))
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args.iter().map(|arg| {
                // An automatic push is the internal entry background spawners run.
                if automatic && *arg == "push" {
                    "__push-automatic"
                } else {
                    *arg
                }
            }));
        command.output().unwrap()
    };
    let run_home = |args: &[&str], automatic: bool, selected_home: &Path| {
        run_at(args, automatic, selected_home, temp.path())
    };
    let run = |args: &[&str], automatic: bool| run_home(args, automatic, &home);
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    repo.git(&["config", "tag.gpgsign", "false"]).unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Accepted plain file").unwrap();
    repo.add_all().unwrap();
    repo.commit("Accepted file line").unwrap();
    let base = git(repo.root(), &["rev-parse", "HEAD"]);
    git(repo.root(), &["tag", "file-release"]);
    git(
        repo.root(),
        &["tag", "-a", "file-notes", "-m", "Reviewed file release"],
    );
    let file_tag = git(repo.root(), &["rev-parse", "refs/tags/file-notes"]);
    assert_success(&run(
        &["new", "alice/app", "-b", "unencrypted", "--no-launch"],
        false,
    ));
    let plain_birth = git(repo.root(), &["rev-parse", "refs/heads/unencrypted"]);
    let chosen_meta = meta::read_at_ref_result(&repo, &plain_birth)
        .unwrap()
        .unwrap();
    let mode_args = ["privacy", "mode", "alice/app@unencrypted", "encrypted"];
    assert!(!run(&mode_args, false).status.success());
    let unchanged = run(
        &["--json", "privacy", "mode", "alice/app@unencrypted"],
        false,
    );
    assert_success(&unchanged);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&unchanged.stdout).unwrap()["result"]["value"]
            ["local_mode"],
        "plain"
    );
    assert_eq!(
        chosen_meta.session_privacy.as_ref().unwrap().scheme,
        agit::domain::session_privacy::SessionScheme::Plain
    );
    let mode = run(
        &["--json", "privacy", "status", "alice/app@unencrypted"],
        false,
    );
    assert_success(&mode);
    let mode: serde_json::Value = serde_json::from_slice(&mode.stdout).unwrap();
    assert_eq!(mode["result"]["value"]["local_mode"], "plain");
    assert_eq!(
        mode["result"]["value"]["registered_mode"],
        serde_json::Value::Null
    );
    assert!(!remote.exists());
    let dry = run(&["push", "alice/app@main", "--dry-run"], false);
    assert!(!dry.status.success(), "{dry:?}");
    assert!(String::from_utf8_lossy(&dry.stderr).contains("Publication processing time:"));
    for flags in [vec!["--quiet"], vec!["--json"]] {
        let mut args = flags;
        args.extend(["push", "alice/app@main", "--dry-run"]);
        let output = run(&args, false);
        assert!(!output.status.success());
        for bytes in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains("Publication processing time:"));
        }
        if args.contains(&"--json") {
            let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value["ok"], false);
        }
    }
    assert_eq!(hub.creations.load(Ordering::Acquire), 0);
    assert!(!remote.exists());
    let unconfirmed = run(&["push", "alice/app@main"], false);
    assert!(!unconfirmed.status.success(), "{unconfirmed:?}");
    assert_eq!(hub.creations.load(Ordering::Acquire), 0);
    hub.corrupt_receipt.store(true, Ordering::Release);
    let create = ["--yes", "push", "alice/app@main"];
    let refused = run(&create, false);
    assert!(!refused.status.success(), "{refused:?}");
    let progress = String::from_utf8_lossy(&refused.stderr);
    assert!(
        progress
            .lines()
            .any(|line| line.starts_with("Getting receipt for batch") && line.contains("stopped")),
        "{progress}"
    );
    assert!(
        !progress.contains("Uploading and awaiting acknowledgement"),
        "{progress}"
    );
    assert_eq!(hub.creations.load(Ordering::Acquire), 1);
    assert_eq!(hub.posts.load(Ordering::Acquire), 0);
    assert!(git(&remote, &["for-each-ref"]).is_empty());
    hub.corrupt_receipt.store(false, Ordering::Release);
    // Pushed from a project folder: the home directory itself is never one.
    let project = temp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let published = run_at(&create, false, &home, &project);
    assert_success(&published);
    // A push of a file line alone (main carries shared files, no conversation) says nothing about
    // where this folder's conversations go: an agent would interrupt a file edit to ask, and a no
    // would turn the folder off. The folder keeps its one offer for a push that carries one.
    let said = String::from_utf8_lossy(&published.stdout);
    assert!(!said.contains("For the agent:"), "{said}");
    assert!(!said.contains("agit on --repo"), "{said}");
    let progress = String::from_utf8_lossy(&published.stderr);
    for stage in [
        "Preparing publication snapshots",
        "Writing publication preview",
        "Rechecking source and destination before upload",
        "Uploading and awaiting acknowledgement",
        "Recording publication acknowledgements",
    ] {
        assert!(
            progress
                .lines()
                .any(|line| line.starts_with(stage) && line.contains("done (")),
            "{stage}: {progress}"
        );
        assert!(!String::from_utf8_lossy(&published.stdout).contains(stage));
    }
    assert_eq!(hub.creations.load(Ordering::Acquire), 1);
    assert!(hub.posts.load(Ordering::Acquire) > 0);
    // A branch never pushed is told as not published yet, not as a repository the reader cannot
    // see.
    let unpublished = run(&["privacy", "status", "alice/app@unencrypted"], false);
    assert!(!unpublished.status.success(), "{unpublished:?}");
    let said = String::from_utf8_lossy(&unpublished.stderr);
    assert!(
        said.contains("this version of alice/app@unencrypted isn't published yet"),
        "{said}"
    );
    // A status names no upload: the person asked for a status.
    assert!(said.contains("once it's published"), "{said}");
    assert!(!said.contains("agit push"), "{said}");
    assert!(!said.contains("private agent you cannot access"), "{said}");
    // A reader who lost access to the repository is not told the version isn't published: with
    // no receipt here either, only the repository's own answer can say which it is.
    hub.location_gone.store(true, Ordering::Release);
    let lost = run(&["privacy", "status", "alice/app@unencrypted"], false);
    hub.location_gone.store(false, Ordering::Release);
    assert!(!lost.status.success(), "{lost:?}");
    let said = String::from_utf8_lossy(&lost.stderr);
    assert!(!said.contains("isn't published yet"), "{said}");
    assert!(!said.contains("once it's published"), "{said}");
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), base);
    assert_eq!(git(&remote, &["rev-parse", "refs/tags/file-release"]), base);
    assert_eq!(
        git(&remote, &["rev-parse", "refs/tags/file-notes"]),
        file_tag
    );
    git(repo.root(), &["tag", "-d", "file-release"]);
    hub.posts.store(0, Ordering::Release);
    let save = |metadata: &meta::Meta, content: &str| {
        let log = transcript::wrap_lines(
            &format!(
                "{}\n",
                json!({"type":"user","message":{"role":"user","content":content}})
            ),
            "claude-code",
            &metadata.session,
        );
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), metadata).unwrap();
        repo.add_all().unwrap();
        repo.git(&[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "i18n.commitEncoding=ISO-8859-1",
            "commit",
            "--author=Original Author <author@example.invalid>",
            "--date=1700000000 +0530",
            "-m",
            "Saved session snapshot\n\nReviewed by the original writer.",
        ])
        .unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    repo.git(&["checkout", "-b", "legacy"]).unwrap();
    let plain_meta = meta::Meta::new(
        format!("agit-{}", "b".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let plain = save(&plain_meta, "Registered plain conversation");
    git(repo.root(), &["tag", "plain-release"]);
    git(
        repo.root(),
        &["tag", "-a", "inner", "-m", "Reviewed inner release"],
    );
    let inner = git(repo.root(), &["rev-parse", "refs/tags/inner"]);
    git(
        repo.root(),
        &[
            "tag",
            "-a",
            "release-1",
            "inner",
            "-m",
            "Reviewed outer release",
        ],
    );
    let outer = git(repo.root(), &["rev-parse", "refs/tags/release-1"]);
    git(repo.root(), &["tag", "-d", "inner"]);
    repo.git(&["checkout", "-b", "work", &base]).unwrap();
    let mut metadata = meta::Meta::new(
        format!("agit-{}", "a".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    metadata.session_privacy = Some(SessionPrivacy {
        scheme: agit::domain::session_privacy::SessionScheme::SessionOwnerV2,
        ..SessionPrivacy::new(Some(
            AccountIdentity::new(&hub.base, "session-owner").unwrap(),
        ))
        .unwrap()
    });
    metadata.committer_account = Some(AccountIdentity::new(&hub.base, "account-1").unwrap());
    fs::write(
        repo.root().join("native-private.txt"),
        "PRIVATE_NATIVE_FILE",
    )
    .unwrap();
    let original = save(&metadata, "Private transcript ORIGINAL_CONTEXT");
    let args = ["--yes", "push", "alice/app", "-b", "work", "-b", "legacy"];
    git(repo.root(), &["tag", &format!("agit-{original}")]);
    hub.deny.store(true, Ordering::Release);
    assert!(!run(&args, false).status.success());
    assert_eq!(hub.posts.load(Ordering::Acquire), 0);
    hub.deny.store(false, Ordering::Release);
    let dry = run(&["push", "alice/app@work", "--dry-run"], false);
    assert!(!dry.status.success(), "{dry:?}");
    assert!(
        String::from_utf8_lossy(&dry.stderr).contains("registered before a dry-run"),
        "{dry:?}"
    );
    assert_eq!(hub.posts.load(Ordering::Acquire), 0);
    git(repo.root(), &["tag", "private-release"]);
    let refused_tag = run(&args, false);
    assert!(!refused_tag.status.success(), "{refused_tag:?}");
    assert!(
        String::from_utf8_lossy(&refused_tag.stderr)
            .contains("points to rewritten publication history"),
        "{refused_tag:?}"
    );
    assert_eq!(hub.posts.load(Ordering::Acquire), 0);
    git(repo.root(), &["tag", "-d", "private-release"]);
    hub.corrupt_receipt.store(true, Ordering::Release);
    let mut reviewed_args = args.to_vec();
    reviewed_args.push("--show-preview");
    let refused = run(&reviewed_args, false);
    assert!(!refused.status.success(), "{refused:?}");
    let displayed = String::from_utf8_lossy(&refused.stdout);
    assert!(displayed.contains("Registered plain conversation"));
    // The destination is confirmed by a person, so it reads as a sentence, not a JSON object.
    assert!(
        displayed.lines().any(|line| line
            == format!(
                "Publication destination: alice/app on {} (private, existing repository) as alice",
                hub.base
            )),
        "{displayed}"
    );
    // The session was only registered encrypted, never published that way, so no encrypted
    // snapshot bounds what readers saw: it continues as plain, and its files publish as any plain
    // session's do.
    assert!(displayed.contains("PRIVATE_NATIVE_FILE"), "{displayed}");
    assert!(
        String::from_utf8_lossy(&refused.stdout).contains("receipt differs"),
        "{refused:?}"
    );
    assert_eq!(hub.posts.load(Ordering::Acquire), 0);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), base);
    let path = String::from_utf8_lossy(&refused.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("Privacy preview: "))
        .unwrap()
        .to_owned();
    let reviewed: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let tags = reviewed["plan"]["tags"].as_array().unwrap();
    assert!(
        tags.iter()
            .all(|tag| tag["name"] != "refs/tags/file-release")
    );
    assert!(
        tags.iter()
            .any(|tag| tag["name"] == "refs/tags/plain-release" && tag["oid"] == plain)
    );
    assert!(
        tags.iter()
            .any(|tag| tag["name"] == "refs/tags/release-1" && tag["oid"] == outer)
    );
    let objects = reviewed["plan"]["tag_objects"].as_array().unwrap();
    assert!(objects.contains(&json!(inner)));
    assert!(objects.contains(&json!(outer)));
    let planned = reviewed["plan"]["heads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|head| head["name"] == "refs/heads/work")
        .unwrap()["oid"]
        .as_str()
        .unwrap()
        .to_owned();
    let source_commit = git(repo.root(), &["cat-file", "commit", &original]);
    let committer = source_commit
        .lines()
        .find_map(|line| line.strip_prefix("committer "))
        .unwrap();
    let snapshot = reviewed["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|snapshot| snapshot["commit"] == planned)
        .unwrap();
    assert_eq!(
        snapshot["git"],
        json!({
            "author": "Original Author <author@example.invalid> 1700000000 +0530",
            "committer": committer,
            "encoding": "ISO-8859-1",
            "message": "Saved session snapshot\n\nReviewed by the original writer.\n",
        })
    );
    for field in snapshot["git"].as_object().unwrap().values() {
        for line in field
            .as_str()
            .unwrap()
            .lines()
            .filter(|line| !line.is_empty())
        {
            assert!(displayed.contains(line), "missing preview content: {line}");
        }
    }
    let rotated = SecretKey::from([26; 32]);
    *hub.viewing_public.lock().unwrap() = STANDARD.encode(rotated.public_key().as_bytes());
    hub.key_version.store(2, Ordering::Release);
    hub.corrupt_receipt.store(false, Ordering::Release);
    let published = run_at(&args, false, &home, &project);
    assert_success(&published);
    // The first push the person makes from a folder that never uploaded by itself, and that
    // publishes a conversation, tells their agent it could, to this repository, and to ask first.
    let offered = String::from_utf8_lossy(&published.stdout);
    assert!(offered.contains("For the agent:"), "{offered}");
    assert!(offered.contains("`agit on --repo alice/app`"), "{offered}");
    assert!(
        offered.contains("(private: only you and people you add can read it)"),
        "{offered}"
    );
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work"]), planned);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/legacy"]), plain);
    assert_eq!(
        git(&remote, &["rev-parse", "refs/tags/plain-release"]),
        plain
    );
    assert_eq!(git(&remote, &["rev-parse", "refs/tags/release-1"]), outer);
    for oid in [&inner, &outer] {
        assert_eq!(
            git(&remote, &["cat-file", "tag", oid]),
            git(repo.root(), &["cat-file", "tag", oid])
        );
    }
    assert!(
        git(
            &remote,
            &["for-each-ref", "--format=%(refname)", "refs/tags/"]
        )
        .lines()
        .all(|name| name != format!("refs/tags/agit-{original}"))
    );
    assert_eq!(git(&remote, &["rev-parse", &format!("{planned}^")]), base);
    let attribution = "--format=%an%n%ae%n%aI%n%cn%n%ce%n%cI%n%B";
    assert_eq!(
        git(&remote, &["show", "--no-patch", attribution, &planned]),
        git(repo.root(), &["show", "--no-patch", attribution, &original])
    );
    let envelope = |commit: &str| {
        PrivacyEnvelope::parse(
            git(
                &remote,
                &["show", &format!("{commit}:privacy/envelope.json")],
            )
            .as_bytes(),
        )
        .unwrap()
    };
    // That session was registered encrypted by an older client but never published that way, so
    // its first publication continues it as plain: no envelope, and its files publish as any plain
    // session's do.
    let tree = git(&remote, &["ls-tree", "-r", "--name-only", &planned]);
    assert!(
        !tree.lines().any(|path| path.starts_with("privacy/")),
        "{tree}"
    );
    assert!(tree.contains("native-private.txt"), "{tree}");
    let pushed = hub.posts.load(Ordering::Acquire);
    assert_success(&run(&args, false));
    assert_eq!(hub.posts.load(Ordering::Acquire), pushed);
    repo.set_auto_push(Some(true)).unwrap();
    save(&metadata, "Private continuation COMPLETE_CONTEXT");
    assert_success(&run(&["push", "alice/app@work"], true));
    let next = git(&remote, &["rev-parse", "refs/heads/work"]);
    assert_eq!(git(&remote, &["rev-parse", &format!("{next}^")]), planned);
    assert!(
        !git(&remote, &["ls-tree", "-r", "--name-only", &next])
            .lines()
            .any(|path| path.starts_with("privacy/"))
    );
    let receipt = agit::domain::privacy_receipt::PublicationReceipt::load(&repo, "work")
        .unwrap()
        .unwrap();
    assert!(receipt.session_snapshot.is_none());

    // Policy configuration precedes publication without becoming immutable encryption metadata.
    assert_success(&run(
        &["new", "alice/app", "-b", "prepublish", "--no-launch"],
        false,
    ));
    let retired = run(
        &[
            "--yes",
            "privacy",
            "mode",
            "alice/app@prepublish",
            "encrypted",
        ],
        false,
    );
    assert!(!retired.status.success(), "{retired:?}");
    assert!(
        String::from_utf8_lossy(&retired.stderr).contains(
            "Encrypted publication is retired: sessions publish only the redacted view, and the originals stay on this computer. Nothing was changed."
        ),
        "{retired:?}"
    );
    let before_policy = git(repo.root(), &["rev-parse", "refs/heads/prepublish"]);
    let created = meta::read_at_ref_result(&repo, &before_policy)
        .unwrap()
        .unwrap();
    hub.legacy_encrypted
        .lock()
        .unwrap()
        .insert(created.session.clone());
    // An unpublished session publishes plain, so it has no grant policy to configure.
    let unregistered = run(
        &[
            "--json",
            "privacy",
            "access",
            "policy",
            "alice/app@prepublish",
        ],
        false,
    );
    assert!(!unregistered.status.success(), "{unregistered:?}");
    assert!(
        String::from_utf8_lossy(&unregistered.stdout)
            .contains("plain sessions use repository read access"),
        "{unregistered:?}"
    );
    let unpublished = run(
        &[
            "--yes",
            "privacy",
            "access",
            "grant",
            "alice/app@prepublish",
        ],
        false,
    );
    assert!(!unpublished.status.success(), "{unpublished:?}");
    let refusal = String::from_utf8_lossy(&unpublished.stderr);
    assert!(
        refusal.contains("Granting access to originals is retired")
            && !refusal.contains("requires an accepted snapshot"),
        "{unpublished:?}"
    );
    let partial = run(
        &["privacy", "access", "policy", "alice/app@prepublish#1"],
        false,
    );
    assert!(!partial.status.success(), "{partial:?}");
    let again = run_at(
        &["--yes", "push", "alice/app@prepublish"],
        false,
        &home,
        &project,
    );
    assert_success(&again);
    // Once per folder.
    assert!(
        !String::from_utf8_lossy(&again.stdout).contains("For the agent:"),
        "{again:?}"
    );
    let published = git(&remote, &["rev-parse", "refs/heads/prepublish"]);
    let publication = envelope(&published);
    let authority = publication.session_binding.as_ref().unwrap();
    assert_eq!(authority.session_id, created.session);
    assert_eq!(authority.owner_key.account_id, "account-1");
    assert_eq!(authority.source_commit, before_policy);
    // A session an older client published encrypted keeps its grant policy, and the owner can
    // still narrow it.
    let policy = run(
        &[
            "--json",
            "privacy",
            "access",
            "policy",
            "alice/app@prepublish",
        ],
        false,
    );
    assert_success(&policy);
    let policy: serde_json::Value = serde_json::from_slice(&policy.stdout).unwrap();
    assert_eq!(
        policy["result"]["value"]["policy"]["grant_scope"],
        "session"
    );
    assert_eq!(
        policy["result"]["value"]["policy"]["session_id"],
        created.session
    );
    let disable = run(
        &[
            "--yes",
            "--json",
            "privacy",
            "access",
            "disable-session",
            "alice/app@prepublish",
        ],
        false,
    );
    assert_success(&disable);
    let disable: serde_json::Value = serde_json::from_slice(&disable.stdout).unwrap();
    assert_eq!(disable["result"]["value"]["converted_snapshots"], 0);
    let disabled_policy = disable["result"]["value"]["policy"].clone();
    assert_eq!(disabled_policy["grant_scope"], "commit");
    assert_eq!(
        git(repo.root(), &["rev-parse", "refs/heads/prepublish"]),
        before_policy
    );
    let policy_after = run(
        &[
            "--json",
            "privacy",
            "access",
            "policy",
            "alice/app@prepublish",
        ],
        false,
    );
    assert_success(&policy_after);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&policy_after.stdout).unwrap()["result"]["value"]
            ["policy"],
        disabled_policy
    );
    let repeated = run(
        &[
            "--yes",
            "privacy",
            "access",
            "disable-session",
            "alice/app@prepublish",
        ],
        false,
    );
    assert_success(&repeated);
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/prepublish"]),
        published
    );
    hub.unsupported_policy.store(true, Ordering::Release);
    let unsupported = run(
        &[
            "--yes",
            "--json",
            "privacy",
            "access",
            "disable-session",
            "alice/app@prepublish",
        ],
        false,
    );
    assert!(!unsupported.status.success(), "{unsupported:?}");
    let response = String::from_utf8_lossy(&unsupported.stdout);
    assert!(
        response
            .contains("Enabling session-level authorization after disabling it is unsupported."),
        "{unsupported:?}"
    );
    assert!(!response.contains("is retained"));
    assert!(!response.contains("authorization is disabled"));
    let policy_after = run(
        &[
            "--json",
            "privacy",
            "access",
            "policy",
            "alice/app@prepublish",
        ],
        false,
    );
    assert_success(&policy_after);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&policy_after.stdout).unwrap()["result"]["value"]
            ["policy"],
        disabled_policy
    );
    let key_requests = hub.key_requests.load(Ordering::Acquire);
    repo.git(&["checkout", "--ignore-other-worktrees", "unencrypted"])
        .unwrap();
    let first_plain_source = save(&chosen_meta, "Explicit plain context");
    let second_plain_source = save(&chosen_meta, "Next plain context");
    repo.git(&["branch", "-m", "unencrypted", "publish-plain"])
        .unwrap();
    assert_success(&run(&["privacy", "mode", "alice/app@publish-plain"], false));
    let access = run(
        &["privacy", "access", "policy", "alice/app@publish-plain"],
        false,
    );
    assert!(!access.status.success());
    assert!(
        String::from_utf8_lossy(&access.stderr)
            .contains("plain sessions use repository read access")
    );
    let plain_push = ["--yes", "push", "alice/app@publish-plain"];
    hub.corrupt_receipt.store(true, Ordering::Release);
    assert!(!run(&plain_push, false).status.success());
    let locked = run(
        &[
            "--yes",
            "privacy",
            "mode",
            "alice/app@publish-plain",
            "encrypted",
        ],
        false,
    );
    assert!(!locked.status.success());
    assert!(String::from_utf8_lossy(&locked.stderr).contains("Encrypted publication is retired"));
    hub.corrupt_receipt.store(false, Ordering::Release);
    assert_success(&run(&plain_push, false));
    let plain_head = git(&remote, &["rev-parse", "refs/heads/publish-plain"]);
    assert_eq!(
        plain_head,
        published_form(&repo, "publish-plain", &second_plain_source)
    );
    assert_eq!(
        git(repo.root(), &["rev-parse", "refs/heads/publish-plain"]),
        second_plain_source
    );
    assert!(
        git(
            &remote,
            &["ls-tree", "-r", &plain_head, "--", "privacy/envelope.json"]
        )
        .is_empty()
    );
    let plain_metadata: meta::Meta = serde_json::from_str(&git(
        &remote,
        &["show", &format!("{plain_head}:session/meta.json")],
    ))
    .unwrap();
    assert_eq!(
        plain_metadata.session_privacy.unwrap().scheme,
        agit::domain::session_privacy::SessionScheme::Plain
    );
    assert_eq!(
        storage::materialize_at(&remote, &plain_head, meta::LOG_FILE).unwrap(),
        storage::materialize_at(repo.root(), &second_plain_source, meta::LOG_FILE).unwrap()
    );
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{plain_head}^")]),
        published_form(&repo, "publish-plain", &first_plain_source)
    );
    assert_success(&run(&plain_push, false));
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/publish-plain"]),
        plain_head
    );
    let third = save(&chosen_meta, "Continued plain context");
    assert_success(&run(&plain_push, false));
    let next_plain = git(&remote, &["rev-parse", "refs/heads/publish-plain"]);
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{next_plain}^")]),
        plain_head
    );
    let receipt = agit::domain::privacy_receipt::PublicationReceipt::load(&repo, "publish-plain")
        .unwrap()
        .unwrap();
    assert_eq!(receipt.source, third);
    assert_eq!(receipt.published, next_plain);
    assert_eq!(
        receipt.mode,
        agit::domain::privacy_receipt::PublicationMode::SessionPlain
    );
    assert_eq!(hub.key_requests.load(Ordering::Acquire), key_requests);
    for (target, mode, reason) in [
        (
            "alice/app@publish-plain",
            "encrypted",
            "Encrypted publication is retired",
        ),
        ("alice/app@prepublish", "plain", "already registered"),
    ] {
        let refused = run(&["--yes", "privacy", "mode", target, mode], false);
        assert!(!refused.status.success(), "{refused:?}");
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains(reason),
            "{refused:?}"
        );
    }

    // A publication restores repeated events across worker batches from one retained dictionary.
    use agit::domain::privacy::{
        dictionary::{Label, Origin, Record},
        keys, management,
        storage::Store,
    };
    let owner = keys::owner(&hub.base, "account-1").unwrap();
    let mut dictionary = Store::open(
        &keys::owner_directory(&home.join("privacy"), &owner).join("dictionary"),
        Some(owner),
    )
    .unwrap();
    let secret = "AKIA2E7YQXK4NMZ5VJ3T";
    let record = Record::new(
        &dictionary.dictionary_id,
        secret,
        Origin::RepositoryUser,
        Label::secret("explicit-block"),
    )
    .unwrap();
    dictionary
        .append(std::slice::from_ref(&record), None)
        .unwrap();
    let incidental = "ordinary remembered document label";
    let allowed = "allowed remembered fixture";
    let hidden = "hidden protected fixture";
    let retained = [incidental, allowed, hidden].map(|value| {
        Record::new(
            &dictionary.dictionary_id,
            value,
            Origin::Heuristic,
            Label::secret("generic-api-key"),
        )
        .unwrap()
    });
    dictionary.append(&retained, None).unwrap();
    dictionary
        .decide(&management::Decision {
            scope: management::scope(Some(repo.root())).unwrap(),
            token: retained[1].token.clone(),
            name: "allowed fixture".into(),
            block: None,
            allow: Some(true),
        })
        .unwrap();
    let projected_secret = "m7Qp4Vn9Rx2Lw8Cs5Tb3Yh6Jd1Fz0Kae";
    repo.git(&["checkout", "-b", "hydrated", &base]).unwrap();
    let mut hydrated_meta = meta::Meta::new(
        format!("agit-{}", "f".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    hydrated_meta.session_privacy = Some(SessionPrivacy {
        scheme: agit::domain::session_privacy::SessionScheme::SessionOwnerV2,
        ..SessionPrivacy::new(Some(AccountIdentity::new(&hub.base, "account-1").unwrap())).unwrap()
    });
    let repeated = transcript::wrap_lines(
        &json!({"type":"user","message":{"role":"user","content":record.token}}).to_string(),
        "claude-code",
        &hydrated_meta.session,
    );
    let padding = transcript::wrap_lines(
        &json!({"type":"user","message":{"role":"user","content":format!(
            "{} {incidental}; {allowed}; api_key=\"{projected_secret}\"",
            "padding ".repeat(20_000)
        )}})
        .to_string(),
        "claude-code",
        &hydrated_meta.session,
    );
    let omitted = transcript::wrap_lines(
        &json!({"type":"future_record","text":retained[2].token}).to_string(),
        "claude-code",
        &hydrated_meta.session,
    );
    let log = format!("{repeated}{padding}{repeated}{omitted}");
    let view = repeated.repeat(2);
    write_snapshot(repo.root(), &log, &view).unwrap();
    meta::write(repo.root(), &hydrated_meta).unwrap();
    repo.add_all().unwrap();
    repo.commit("Protected repeated events").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@hydrated"], false));
    let restored = envelope(&git(&remote, &["rev-parse", "refs/heads/hydrated"]))
        .open_layer(&rotated)
        .unwrap();
    let (restored_log, restored_view) = restored.session_bytes().unwrap();
    let records = storage::parse_envelopes(&restored_log).unwrap();
    assert_eq!(records[0].content["message"]["content"], secret);
    assert_eq!(records[0].content, records[2].content);
    assert_eq!(
        *restored_view,
        storage::envelope_line(&records[0]).repeat(2)
    );
    assert!(restored.protected_values.contains(secret));
    // Source placeholders remain protected even when their record is omitted publicly. A
    // dictionary-only or allowed literal appearing in plaintext does not acquire a block.
    assert!(restored.protected_values.contains(hidden));
    assert!(restored.protected_values.contains(projected_secret));
    assert!(!restored.protected_values.contains(incidental));
    assert!(!restored.protected_values.contains(allowed));
    assert_eq!(
        storage::materialize_worktree(repo.root(), meta::LOG_FILE).unwrap(),
        log
    );

    let missing = Record::new(
        &dictionary.dictionary_id,
        "missing original",
        Origin::RepositoryUser,
        Label::secret("explicit-block"),
    )
    .unwrap();
    // Hydration is checked on a session's first, encrypted publication; `hydrated` itself now
    // continues as plain, which publishes the placeholder as it is.
    repo.git(&["checkout", "-q", "-b", "unhydrated", &base])
        .unwrap();
    let unhydrated_meta = meta::Meta {
        session: format!("agit-{}", "6".repeat(40)),
        ..hydrated_meta.clone()
    };
    hub.legacy_encrypted
        .lock()
        .unwrap()
        .insert(unhydrated_meta.session.clone());
    let unknown = transcript::wrap_lines(
        &json!({"type":"user","message":{"role":"user","content":missing.token}}).to_string(),
        "claude-code",
        &unhydrated_meta.session,
    );
    write_snapshot(repo.root(), &unknown, &unknown).unwrap();
    meta::write(repo.root(), &unhydrated_meta).unwrap();
    repo.add_all().unwrap();
    repo.commit("Unavailable original").unwrap();
    let received = hub.posts.load(Ordering::Acquire);
    let refused = run(&["--yes", "push", "alice/app@unhydrated"], false);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("publication hydration is incomplete"),
        "{refused:?}"
    );
    assert_eq!(hub.posts.load(Ordering::Acquire), received);

    // A fresh checkout publishes only inherited public history and its own cross-runtime turns.
    let collaborator = temp.path().join("collaborator");
    startup_cache::seed(&collaborator);
    let credential_name = format!("{}.json", config::hub_host_key(&hub.base).unwrap());
    fs::create_dir_all(collaborator.join("credentials")).unwrap();
    save_at(
        &collaborator.join("credentials").join(&credential_name),
        &HubCredential {
            account_id: Some("account-2".into()),
            username: "bob".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-collaborator".into(),
            refresh_token: "synthetic-collaborator-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    assert_success(&run_home(
        &["clone", "alice/app", "--no-bind"],
        false,
        &collaborator,
    ));
    let collaborator_repo = Repo::at(collaborator.join("repos/alice/app"));
    assert!(
        !collaborator_repo
            .root()
            .join(".git/agit/privacy-accepted")
            .exists()
    );
    collaborator_repo
        .git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    let local_main = git(collaborator_repo.root(), &["rev-parse", "refs/heads/main"]);
    let teammate = temp.path().join("teammate");
    let cloned = git_command(temp.path())
        .args(["clone", "--quiet", "--single-branch", "--branch", "main"])
        .arg(&remote)
        .arg(&teammate)
        .output()
        .unwrap();
    assert_success(&cloned);
    git(&teammate, &["config", "user.name", "Teammate"]);
    git(
        &teammate,
        &["config", "user.email", "teammate@example.invalid"],
    );
    fs::write(teammate.join("shared-update.md"), "New shared knowledge\n").unwrap();
    git(&teammate, &["add", "shared-update.md"]);
    git(
        &teammate,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--no-gpg-sign",
            "-m",
            "Update shared knowledge",
        ],
    );
    git(&teammate, &["push", "origin", "main"]);
    let remote_main = git(&remote, &["rev-parse", "refs/heads/main"]);
    assert_ne!(remote_main, local_main);
    let fork_target = "alice/app@collaborator-fork";
    let fork_source = format!(
        "alice/app@{}",
        git(&remote, &["rev-parse", "refs/heads/legacy"])
    );
    assert_success(&run_home(
        &[
            "run",
            &fork_source,
            "--no-launch",
            "--as",
            "codex",
            "-b",
            "collaborator-fork",
        ],
        false,
        &collaborator,
    ));
    assert_success(&run_home(
        &["resume", fork_target, "--as", "claude-code", "--no-launch"],
        false,
        &collaborator,
    ));
    let live = walkdir::WalkDir::new(collaborator.join("claude/projects"))
        .into_iter()
        .filter_map(Result::ok)
        .find(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .expect("cross-runtime resume installs a Claude transcript")
        .into_path();
    let native_id = live.file_stem().unwrap().to_str().unwrap();
    let mut parent = fs::read_to_string(&live)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|record| record.get("uuid").cloned())
        .next_back()
        .unwrap_or(serde_json::Value::Null);
    let mut appended = fs::OpenOptions::new().append(true).open(&live).unwrap();
    for mut record in [
        json!({"type":"user","sessionId":native_id,"uuid":uuid::Uuid::now_v7(),"message":{"role":"user","content":"Collaborator continuation"}}),
        json!({"type":"assistant","sessionId":native_id,"uuid":uuid::Uuid::now_v7(),"message":{"role":"assistant","content":[{"type":"text","text":"Collaborator reply"}]}}),
    ] {
        record["parentUuid"] = parent;
        parent = record["uuid"].clone();
        record["cwd"] = json!(temp.path());
        writeln!(appended, "{record}").unwrap();
    }
    drop(appended);
    assert_success(&run_home(&["commit", fork_target], false, &collaborator));
    let pushed = run_home(&["--yes", "push", fork_target], false, &collaborator);
    assert_success(&pushed);
    let notice = String::from_utf8_lossy(&pushed.stdout);
    assert_eq!(
        notice.matches("main left as on the Hub").count(),
        1,
        "{notice}"
    );
    assert!(notice.contains("agit pull alice/app@main"), "{notice}");
    assert_success(&run_home(
        &["push", fork_target, "--dry-run"],
        false,
        &collaborator,
    ));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), remote_main);
    assert_eq!(
        git(collaborator_repo.root(), &["rev-parse", "refs/heads/main"]),
        local_main
    );
    assert_eq!(
        git(&remote, &["show", "main:shared-update.md"]),
        "New shared knowledge"
    );
    for args in [
        vec!["push", "alice/app@main", "--dry-run"],
        vec!["push", "alice/app", "--all", "--dry-run"],
    ] {
        let explicit = run_home(&args, false, &collaborator);
        assert!(!explicit.status.success(), "{explicit:?}");
        assert!(
            String::from_utf8_lossy(&explicit.stderr).contains("agit pull alice/app@main"),
            "{explicit:?}"
        );
        assert!(
            !String::from_utf8_lossy(&explicit.stdout).contains("main left as on the Hub"),
            "{explicit:?}"
        );
    }
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), remote_main);
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/legacy"]),
        fork_source.strip_prefix("alice/app@").unwrap()
    );
    let published_meta: meta::Meta = serde_json::from_str(&git(
        &remote,
        &["show", &format!("collaborator-fork:{}", meta::FILE)],
    ))
    .unwrap();
    assert_eq!(published_meta.runtime, "claude-code");
    assert_eq!(
        published_meta.committer_account.unwrap().account_id,
        "account-2"
    );

    // A shallow boundary cannot hide a locally available parent from implicit-main selection.
    assert_success(&run_home(&["pull", "alice/app@main"], false, &collaborator));
    fs::write(
        collaborator_repo.root().join("local-main-update.md"),
        "Local shared knowledge\n",
    )
    .unwrap();
    git(collaborator_repo.root(), &["add", "local-main-update.md"]);
    git(
        collaborator_repo.root(),
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--no-gpg-sign",
            "-m",
            "Local shared knowledge",
        ],
    );
    let local_ahead = git(collaborator_repo.root(), &["rev-parse", "refs/heads/main"]);
    let shallow = collaborator_repo.root().join(".git/shallow");
    fs::write(&shallow, format!("{local_ahead}\n")).unwrap();
    let published = run_home(&["--yes", "push", fork_target], false, &collaborator);
    fs::remove_file(shallow).unwrap();
    assert_success(&published);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), local_ahead);
    assert!(
        !String::from_utf8_lossy(&published.stdout).contains("main left as on the Hub"),
        "{published:?}"
    );
}

/// `--to` names any repository the account can write to, and that repository never becomes the
/// checkout's default destination. A checkout of `alice/notes`, pinned to its own repository
/// identity, publishes to `alice/app` with `--to`: the history lands there, the checkout keeps its
/// pinned identity and origin, and a plain push still targets `alice/notes`, where the pin refuses
/// to create a replacement for the missing repository. `--to` names an existing destination in
/// another case, and the summary shown before anything uploads names the spelling the Hub stores. An
/// implementation that compared the destination with the pin would refuse the `--to` push; one
/// that bound the checkout to the destination would send the plain push to `alice/app`.
#[test]
fn an_explicit_destination_publishes_without_rebinding_the_checkout() {
    use agit::hub::identity::{self, RemoteIdentity};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let hub = Hub::start(&remote_root, [27; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("CODEX_HOME", home.join("codex"))
            .env("CLAUDE_CONFIG_DIR", home.join("claude"))
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/notes")).unwrap();
    for (key, value) in [
        ("http.userAgent", TRANSPORT_USER_AGENT),
        ("user.name", "Source Writer"),
        ("user.email", "source@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        repo.git(&["config", key, value]).unwrap();
    }
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Notes shared elsewhere\n").unwrap();
    repo.add_all().unwrap();
    repo.commit("Notes").unwrap();
    let own = RemoteIdentity::new(&hub.base, "1c0de000-0000-4000-8000-000000000001").unwrap();
    let own_url = format!("{}/alice/notes.git", hub.base);
    identity::pin(&repo, &own).unwrap();
    repo.set_remote(&own_url).unwrap();

    // The destination already exists; `--to` names it in another case.
    let destination = remote_root.join("alice/app.git");
    fs::create_dir_all(&destination).unwrap();
    git(&destination, &["init", "--bare", "--initial-branch=main"]);
    git(&destination, &["config", "http.receivepack", "true"]);
    let pushed = run(&["--yes", "push", "alice/notes@main", "--to", "alice/App"]);
    assert_success(&pushed);
    assert!(
        String::from_utf8_lossy(&pushed.stdout).contains(&format!(
            "Publication destination: alice/app on {} (private, existing repository)",
            hub.base
        )),
        "{pushed:?}"
    );
    let published = remote_root.join("alice/app.git");
    assert_eq!(
        git(&published, &["rev-parse", "refs/heads/main"]),
        git(repo.root(), &["rev-parse", "refs/heads/main"])
    );
    assert_eq!(identity::read(&repo).unwrap(), Some(own));
    assert_eq!(repo.remote_url().unwrap(), own_url);

    let creations = hub.creations.load(Ordering::Acquire);
    let refused = run(&["--yes", "push", "alice/notes@main"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert_eq!(hub.creations.load(Ordering::Acquire), creations);
}

/// A migration must send the registered target identity in real Git objects and retain it
/// when a later ordinary push extends native source history. Same-identity pushes repair origin.
/// Collaborator commits stay unattributed; unprovable creators fail before any registration.
/// Legacy birth attribution survives continuation recorded under the destination account.
/// Without a terminal, a plain session publishes to a private repository unasked, but a public
/// destination takes the person's own `--yes`. A gate that only checked encryption would publish
/// publicly here; one that refused after preparing the upload would leave refs on the receiver.
#[test]
fn unattended_plain_publication_to_a_public_repository_needs_explicit_confirmation() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("CODEX_HOME", home.join("codex"))
            .env("CLAUDE_CONFIG_DIR", home.join("claude"))
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["new", "alice/app", "-b", "work", "--no-launch"]));
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    hub.posts.store(0, Ordering::Release);

    *hub.visibility.lock().unwrap() = "public";
    let refused = run(&["push", "alice/app@work"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains(
            "publishing to a public repository needs a yes from the person: run it in an interactive terminal to be asked, or add --yes once they have said yes in this conversation"
        ),
        "{refused:?}"
    );
    assert_eq!(hub.posts.load(Ordering::Acquire), 0);
    assert!(git(&remote, &["for-each-ref", "refs/heads/work"]).is_empty());

    assert_success(&run(&["--yes", "push", "alice/app@work"]));
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/work"]),
        published_form(
            &repo,
            "work",
            &git(repo.root(), &["rev-parse", "refs/heads/work"])
        )
    );

    *hub.visibility.lock().unwrap() = "private";
    let work = home.join("worktrees/alice/app/work");
    fs::write(work.join("README.md"), "Shared file, revised").unwrap();
    git(&work, &["commit", "-am", "Revise file"]);
    assert_success(&run(&["push", "alice/app@work"]));
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/work"]),
        published_form(
            &repo,
            "work",
            &git(repo.root(), &["rev-parse", "refs/heads/work"])
        )
    );
}

/// A push that meets another upload of the same repository preparing its snapshots waits for that
/// upload's lock and publishes once it is released; one still blocked when the bound runs out says
/// another upload is in progress and names the push to run again, not the operating system's lock
/// error, and sends nothing. A push that only tries the lock fails at once while the other upload
/// holds it, so it never reaches the second publication, and one that waits without a bound never
/// gives the first answer.
#[test]
fn a_push_waits_a_bounded_time_for_another_upload_of_its_repository() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [31; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let command = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("CODEX_HOME", home.join("codex"))
            .env("CLAUDE_CONFIG_DIR", home.join("claude"))
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args);
        command
    };
    let run = |args: &[&str]| command(args).output().unwrap();
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    for (key, value) in [
        ("http.userAgent", TRANSPORT_USER_AGENT),
        ("user.name", "Source Writer"),
        ("user.email", "source@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        repo.git(&["config", key, value]).unwrap();
    }
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["new", "alice/app", "-b", "work", "--no-launch"]));
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    // Another upload of the repository is preparing: it holds the publication lock exclusively.
    let lock_path = repo.root().join(".git/agit/privacy-publication/lock");
    fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let open = || {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap()
    };
    let upload =
        agit::infra::local_state::HeldLock::try_exclusive(open(), &lock_path, "held").unwrap();

    let blocked = command(&["push", "alice/app@work"])
        .env("AGIT_TEST_LOCK_WAIT_MS", "200")
        .output()
        .unwrap();
    assert!(!blocked.status.success(), "{blocked:?}");
    let said = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        said.contains(
            "another upload of this repository is in progress; run `agit push alice/app --branch=work` again once it finishes"
        ),
        "{blocked:?}"
    );
    assert!(!said.contains("os error"), "{blocked:?}");
    assert!(git(&remote, &["for-each-ref", "refs/heads/work"]).is_empty());

    let mut waiting = command(&["push", "alice/app@work"])
        .env("AGIT_DIAGNOSE_LOCK_WAITS", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(waiting.stderr.take().unwrap());
    let mut said = String::new();
    loop {
        let mut line = String::new();
        assert_ne!(
            stderr.read_line(&mut line).unwrap(),
            0,
            "the push ended without waiting for the lock: {said}"
        );
        said.push_str(&line);
        if line.starts_with("agit lock wait: this repository's publication lock (")
            && line.trim_end().ends_with(" waiting")
        {
            break;
        }
    }
    drop(upload);
    stderr.read_to_string(&mut said).unwrap();
    let waited = waiting.wait().unwrap();
    assert!(waited.success(), "{said}");
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/work"]),
        published_form(
            &repo,
            "work",
            &git(repo.root(), &["rev-parse", "refs/heads/work"])
        )
    );
}

/// A receipt the Hub refuses because the repository's refs moved after the preview (another
/// member's push to any branch), or because it had expired when the upload arrived, is previewed
/// again, once, from the start. The second attempt reads
/// the destination and the project again and passes every gate again: a conversation dropped
/// meanwhile is not sent, by the retry or by any later publication of the push, a branch of a
/// failed group published again on its own included. A `--yes` given for the first attempt answers
/// it only while it is the same publication: a repository that became public meanwhile, or sessions
/// that changed, stop an unattended push before anything is sent. In a push in parts the retry's
/// first part is compared with the refused one, and when the `--yes` no longer stands, a later part
/// carrying encrypted sessions is not covered by a first part that went out under the plain-private
/// policy. A `--yes` withdrawn this way stays withdrawn for the rest of the push, the branches of a
/// failed group published again one at a time included. A second refusal is reported with the Hub's
/// reason instead of retried. A push that gave up at the first refusal loses the upload to an
/// unrelated push; one that resent its first receipt would be refused again; one that reused what
/// it judged before the move, carried the `--yes` onto content nobody confirmed, let the
/// plain-private policy stand in for it on a later encrypted part, or gave the `--yes` or the
/// project's earlier answer back to the next attempt, would publish what nobody checked; and one
/// that kept retrying would loop.
#[test]
fn a_receipt_refused_because_the_repository_moved_is_previewed_again_once() {
    use agit::domain::session_privacy::{AccountIdentity, SessionPrivacy, SessionScheme};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    // Its encrypted turns were registered that way by a client from before encrypted publication
    // was retired.
    hub.legacy_encrypted
        .lock()
        .unwrap()
        .insert(format!("agit-{}", "a".repeat(40)));
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            // The sessions here run outside the home, so each is published as the commit it is and
            // the refusals below can name a part by its local tip.
            .env("HOME", temp.path().join("elsewhere"))
            .env("USERPROFILE", temp.path().join("elsewhere"))
            .env("AGIT_HOME", &home)
            .env("CODEX_HOME", home.join("codex"))
            .env("CLAUDE_CONFIG_DIR", home.join("claude"))
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let text = |out: &Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["new", "alice/app", "-b", "work", "--no-launch"]));
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    let tip = git(&remote, &["rev-parse", "refs/heads/main"]);
    let work = home.join("worktrees/alice/app/work");
    let previews = || hub.previews.lock().unwrap().len();

    let changed = "needs a new answer";

    // Another member's branch lands between the preview and the receive. The retry is the same
    // publication, so the `--yes` given for it still answers it, and it publishes.
    *hub.visibility.lock().unwrap() = "public";
    let before = previews();
    *hub.refuse_moved.lock().unwrap() = vec![("refs/heads/other".into(), tip.clone(), None)];
    let pushed = run(&["--yes", "push", "alice/app@work"]);
    assert_success(&pushed);
    assert!(text(&pushed).contains("previewing it again"), "{pushed:?}");
    assert!(!text(&pushed).contains(changed), "{pushed:?}");
    assert_eq!(previews(), before + 2);
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/work"]),
        git(repo.root(), &["rev-parse", "refs/heads/work"])
    );
    *hub.visibility.lock().unwrap() = "private";

    // A receipt that had expired when its upload reached the Hub is previewed again the same way.
    // One refused for a reason a new preview of the same publication does not undo is told in
    // plain words, with nothing updated, and not previewed again.
    fs::write(work.join("README.md"), "Shared file, receipt expired").unwrap();
    git(&work, &["commit", "-am", "Receipt expired"]);
    let before = previews();
    *hub.refuse_moved.lock().unwrap() = vec![("refs/heads/other".into(), tip.clone(), None)];
    *hub.refuse_with.lock().unwrap() = Some("ERR HTTP 409 publication_receipt_invalid: expired\n");
    let pushed = run(&["--yes", "push", "alice/app@work"]);
    assert_success(&pushed);
    assert!(
        text(&pushed).contains(
            "this publication's receipt ran out before the upload reached the Hub; previewing it again"
        ),
        "{pushed:?}"
    );
    assert_eq!(previews(), before + 2);
    fs::write(work.join("README.md"), "Shared file, policy changed").unwrap();
    git(&work, &["commit", "-am", "Policy changed"]);
    *hub.refuse_moved.lock().unwrap() = vec![("refs/heads/other".into(), tip.clone(), None)];
    *hub.refuse_with.lock().unwrap() = Some("ERR HTTP 409 publication_receipt_invalid: policy\n");
    let refused = run(&["--yes", "push", "alice/app@work"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        !text(&refused).contains("previewing it again")
            && text(&refused).contains(
                "the repository's privacy policy changed on the Hub after this was previewed"
            )
            && text(&refused).contains("no branch or tag refs were updated"),
        "{refused:?}"
    );
    assert_success(&run(&["--yes", "push", "alice/app@work"]));
    let published = git(&remote, &["rev-parse", "refs/heads/work"]);

    // A push in three parts, refused at its second part while the repository turned public. The
    // retry plans from what the Hub holds, so its parts are numbered from one again: its first part
    // is what remained of the refused one, and a second part follows it. The `--yes` given for a
    // private publication answers neither, and nothing more is sent.
    for part in ["one", "two", "three", "four", "five", "six"] {
        fs::write(work.join("README.md"), format!("Shared file, part {part}")).unwrap();
        git(&work, &["commit", "-am", &format!("Part {part}")]);
    }
    let unpublished: Vec<String> = git(
        repo.root(),
        &[
            "rev-list",
            "--reverse",
            &format!("{published}..refs/heads/work"),
        ],
    )
    .lines()
    .map(str::to_owned)
    .collect();
    assert_eq!(unpublished.len(), 6);
    hub.max_new_commits.store(2, Ordering::Release);
    *hub.refuse_moved_from.lock().unwrap() = Some(unpublished[3].clone());
    *hub.refuse_moved.lock().unwrap() =
        vec![("refs/heads/fifth".into(), tip.clone(), Some("public"))];
    let refused = run(&["--yes", "push", "alice/app@work"]);
    hub.max_new_commits.store(4096, Ordering::Release);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(text(&refused).contains("in 3 parts"), "{refused:?}");
    assert!(text(&refused).contains("in 2 parts"), "{refused:?}");
    assert!(
        text(&refused).contains("previewing it again"),
        "{refused:?}"
    );
    assert!(text(&refused).contains(changed), "{refused:?}");
    assert!(
        text(&refused).contains("publishing to a public repository needs a yes from the person"),
        "{refused:?}"
    );
    assert!(hub.refuse_moved.lock().unwrap().is_empty());
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/work"]),
        unpublished[1]
    );
    *hub.visibility.lock().unwrap() = "private";
    let published = unpublished[1].clone();

    // The repository became public meanwhile: the `--yes` given for a private publication does not
    // answer a public one, and unattended the retry stops.
    fs::write(work.join("README.md"), "Shared file, revised").unwrap();
    git(&work, &["commit", "-am", "Revise file"]);
    let before = previews();
    *hub.refuse_moved.lock().unwrap() =
        vec![("refs/heads/later".into(), tip.clone(), Some("public"))];
    let refused = run(&["--yes", "push", "alice/app@work"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        text(&refused).contains("previewing it again"),
        "{refused:?}"
    );
    assert!(text(&refused).contains(changed), "{refused:?}");
    assert!(
        text(&refused).contains("publishing to a public repository needs a yes from the person"),
        "{refused:?}"
    );
    assert_eq!(previews(), before + 1);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work"]), published);
    *hub.visibility.lock().unwrap() = "private";

    // Refused again on the retry: reported with the Hub's reason, and not tried a third time.
    let before = previews();
    *hub.refuse_moved.lock().unwrap() = vec![
        ("refs/heads/third".into(), tip.clone(), None),
        ("refs/heads/fourth".into(), tip.clone(), None),
    ];
    let refused = run(&["push", "alice/app@work"]);
    assert_eq!(refused.status.code(), Some(7), "{refused:?}");
    assert!(
        text(&refused).contains("the repository changed after this publication was previewed"),
        "{refused:?}"
    );
    assert_eq!(previews(), before + 2);
    assert!(hub.refuse_moved.lock().unwrap().is_empty());
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work"]), published);

    // The person drops the conversation between the refusal and the retry. The retry reads the
    // project again before its preview and sends nothing.
    let withheld = home.join("projects").join("withheld");
    let before = previews();
    *hub.refuse_moved.lock().unwrap() = vec![("refs/heads/dropped".into(), tip.clone(), None)];
    *hub.write_on_refusal.lock().unwrap() = Some((
        withheld.clone(),
        json!([{"repository":"alice/app","branch":"work","session":null,"reason":"dropped","announced":false}])
            .to_string(),
    ));
    let refused = run(&["push", "alice/app@work"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        text(&refused).contains("will not be uploaded from this computer"),
        "{refused:?}"
    );
    assert!(
        text(&refused).contains("nothing more was sent"),
        "{refused:?}"
    );
    assert_eq!(previews(), before + 1);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work"]), published);
    // Pushing the kept-back branch yourself is how the person learns why it is kept back: it
    // names the reason and sends nothing, not even a preview.
    let before = previews();
    let asked = run(&["--yes", "push", "alice/app@work"]);
    assert!(!asked.status.success(), "{asked:?}");
    assert!(
        text(&asked)
            .contains("will not be uploaded from this computer: the conversation was dropped"),
        "{asked:?}"
    );
    assert_eq!(previews(), before);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work"]), published);
    fs::remove_file(&withheld).unwrap();

    // A push in parts whose retry is not the publication the `--yes` was given for: the repository
    // turned private meanwhile. Unattended, the retry's first part may go out on its own (plain
    // sessions to a private repository), but that is the policy's answer, not the person's, and it
    // covers no later part carrying encrypted sessions.
    repo.git(&["checkout", "-b", "talk"]).unwrap();
    let plain = meta::Meta::new(
        format!("agit-{}", "c".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let mut encrypted = meta::Meta::new(
        format!("agit-{}", "a".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    encrypted.session_privacy = Some(SessionPrivacy {
        scheme: SessionScheme::SessionOwnerV2,
        ..SessionPrivacy::new(Some(
            AccountIdentity::new(&hub.base, "session-owner").unwrap(),
        ))
        .unwrap()
    });
    encrypted.committer_account = Some(AccountIdentity::new(&hub.base, "account-1").unwrap());
    let turn = |session: &meta::Meta, content: &str| {
        let log = transcript::wrap_lines(
            &format!(
                "{}\n",
                json!({"type":"user","message":{"role":"user","content":content}})
            ),
            "claude-code",
            &session.session,
        );
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), session).unwrap();
        repo.add_all().unwrap();
        repo.commit(content).unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    let plain_turns: Vec<String> = (0..4)
        .map(|index| turn(&plain, &format!("plain turn {index}")))
        .collect();
    for index in 0..2 {
        turn(&encrypted, &format!("encrypted turn {index}"));
    }
    repo.git(&["checkout", "main"]).unwrap();
    hub.max_new_commits.store(4, Ordering::Release);
    *hub.visibility.lock().unwrap() = "public";
    *hub.refuse_moved.lock().unwrap() =
        vec![("refs/heads/sixth".into(), tip.clone(), Some("private"))];
    let stopped = run(&["--yes", "push", "alice/app@talk"]);
    hub.max_new_commits.store(4096, Ordering::Release);
    assert!(!stopped.status.success(), "{stopped:?}");
    assert!(text(&stopped).contains(changed), "{stopped:?}");
    assert!(
        text(&stopped).contains(
            "1 of 2 parts are published; part 2 carries encrypted sessions, which need a yes from the person"
        ),
        "{stopped:?}"
    );
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/talk"]),
        plain_turns[3]
    );
    *hub.visibility.lock().unwrap() = "private";
    let held = git(&remote, &["rev-parse", "refs/heads/work"]);

    // The destination stays as it was, but the sessions change: the Hub gains the first of two
    // unpublished commits on another branch, so the retry's preview no longer carries it. The
    // `--yes` given for both does not answer what is left, and unattended the retry stops.
    let gained = git(repo.root(), &["rev-parse", "refs/heads/work"]);
    git(
        &remote,
        &[
            "fetch",
            "--quiet",
            &repo.root().to_string_lossy(),
            "refs/heads/work",
        ],
    );
    fs::write(work.join("README.md"), "Shared file, revised again").unwrap();
    git(&work, &["commit", "-am", "Revise file again"]);
    *hub.visibility.lock().unwrap() = "public";
    let before = previews();
    *hub.refuse_moved.lock().unwrap() = vec![("refs/heads/gained".into(), gained.clone(), None)];
    let refused = run(&["--yes", "push", "alice/app@work"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(text(&refused).contains(changed), "{refused:?}");
    assert!(
        text(&refused).contains("publishing to a public repository needs a yes from the person"),
        "{refused:?}"
    );
    assert_eq!(previews(), before + 1);
    let answered = hub.manifests.lock().unwrap().last().cloned().unwrap();
    assert!(
        answered["snapshots"]
            .as_array()
            .unwrap()
            .iter()
            .any(|snapshot| snapshot["commit"] == gained),
        "{answered}"
    );
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work"]), held);

    // Several branches with --keep-going, refused while the repository turned public. The group's
    // retry withdraws the `--yes`, and the branches then published again one at a time do not get
    // it back: none of them goes out.
    *hub.visibility.lock().unwrap() = "private";
    *hub.refuse_moved.lock().unwrap() =
        vec![("refs/heads/seventh".into(), tip.clone(), Some("public"))];
    let stopped = run(&["--yes", "push", "alice/app", "--all", "--keep-going"]);
    assert!(!stopped.status.success(), "{stopped:?}");
    assert!(text(&stopped).contains("one at a time"), "{stopped:?}");
    assert!(text(&stopped).contains(changed), "{stopped:?}");
    assert!(
        text(&stopped).contains("--yes no longer applies in this push"),
        "{stopped:?}"
    );
    assert!(hub.refuse_moved.lock().unwrap().is_empty());
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work"]), held);
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/talk"]),
        plain_turns[3]
    );

    // Several branches with --keep-going, and the person drops one conversation as the group is
    // refused. The group's retry stops on it, and so does that branch when it is published again on
    // its own: the command read the project before the group, and that read covers no later
    // publication. The other branch goes out.
    *hub.visibility.lock().unwrap() = "private";
    *hub.refuse_moved.lock().unwrap() = vec![("refs/heads/eighth".into(), tip.clone(), None)];
    *hub.write_on_refusal.lock().unwrap() = Some((
        withheld.clone(),
        json!([{"repository":"alice/app","branch":"work","session":null,"reason":"dropped","announced":false}])
            .to_string(),
    ));
    let partly = run(&["--yes", "push", "alice/app", "--all", "--keep-going"]);
    assert!(!partly.status.success(), "{partly:?}");
    assert!(text(&partly).contains("one at a time"), "{partly:?}");
    assert!(
        text(&partly).contains("`alice/app@work` will not be uploaded from this computer"),
        "{partly:?}"
    );
    assert!(
        text(&partly).contains("1 of 3 branches were not published: work"),
        "{partly:?}"
    );
    assert!(hub.refuse_moved.lock().unwrap().is_empty());
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work"]), held);
    // talk ends on encrypted turns, which reach the Hub as their envelopes, not as the local
    // commits; its remote tip moving past the plain part published before is what shows the
    // fallback published it.
    let talk = git(&remote, &["rev-parse", "refs/heads/talk"]);
    assert_ne!(talk, plain_turns[3]);
    fs::remove_file(&withheld).unwrap();

    // The same without any retry: the group is refused for a reason the push does not retry,
    // and the person drops a conversation meanwhile. Each branch then published again on its own
    // is a later publication of the push, so it reads the project again, as a later group does.
    // talk gains a turn of the session it ended on, so the group reaches its receive whether or
    // not talk's earlier turns are already on the Hub.
    repo.git(&["checkout", "talk"]).unwrap();
    turn(&encrypted, "encrypted turn 2");
    repo.git(&["checkout", "main"]).unwrap();
    *hub.visibility.lock().unwrap() = "private";
    *hub.refuse_moved.lock().unwrap() = vec![("refs/heads/ninth".into(), tip.clone(), None)];
    *hub.refuse_with.lock().unwrap() =
        Some("ERR HTTP 413 quota_exceeded: the push exceeds the repository quota\n");
    *hub.write_on_refusal.lock().unwrap() = Some((
        withheld.clone(),
        json!([{"repository":"alice/app","branch":"talk","session":null,"reason":"dropped","announced":false}])
            .to_string(),
    ));
    let partly = run(&["--yes", "push", "alice/app", "--all", "--keep-going"]);
    assert!(!partly.status.success(), "{partly:?}");
    assert!(!text(&partly).contains("previewing it again"), "{partly:?}");
    assert!(text(&partly).contains("one at a time"), "{partly:?}");
    assert!(
        text(&partly).contains("`alice/app@talk` will not be uploaded from this computer"),
        "{partly:?}"
    );
    assert!(
        text(&partly).contains("1 of 3 branches were not published: talk"),
        "{partly:?}"
    );
    assert!(hub.refuse_moved.lock().unwrap().is_empty());
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/talk"]), talk);
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/work"]),
        published_form(
            &repo,
            "work",
            &git(repo.root(), &["rev-parse", "refs/heads/work"])
        )
    );
}

/// The first upload counts as soon as the Hub acknowledged a branch it updated, before anything
/// after that can fail. Here the Hub refuses a tag the push carries as withdrawn, so the branch
/// goes up alone and the tags, following in receives of their own, are refused again: the push
/// fails, and its retry finds the branch up to date. Counting only at the end of a push that fully
/// succeeded would miss this installation's first upload for good.
///
/// The tags are more than one command line takes, and the retry still sends every one of them in
/// one receive: a receipted receive reads its refs from configuration. One that keeps them on the
/// command line splits them into several receives, or refuses to send them.
#[test]
fn a_first_upload_counts_once_the_hub_acknowledged_a_branch() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [29; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("CODEX_HOME", home.join("codex"))
            .env("CLAUDE_CONFIG_DIR", home.join("claude"))
            .env("AGIT_HUB_URL", &hub.base)
            .env("AGIT_TELEMETRY_HOST", "http://127.0.0.1:9")
            .env("AGIT_TELEMETRY_KEY", "synthetic_project")
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let telemetry = home.join("telemetry");
    let uploads = || {
        let queue: serde_json::Value = fs::read(telemetry.join("queue.json"))
            .ok()
            .and_then(|body| serde_json::from_slice(&body).ok())
            .unwrap_or_default();
        queue["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["event"]["event"] == "cli_first_upload")
            .count()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    repo.git(&["config", "tag.gpgsign", "false"]).unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    // The repository is created and first published while statistics are still undecided, so
    // nothing is counted yet.
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    assert_eq!(uploads(), 0);

    {
        fs::create_dir_all(&telemetry).unwrap();
        let gate = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(telemetry.join("gate.lock"))
            .unwrap();
        fs2::FileExt::lock_exclusive(&gate).unwrap();
        let preferences = json!({
            "preference": "enabled",
            "generation": 1,
            "device_id": uuid::Uuid::new_v4(),
            "decision_source": "explicit_enable",
            "notice_version": agit::telemetry::state::NOTICE_VERSION,
        });
        fs::write(telemetry.join("preferences.json"), preferences.to_string()).unwrap();
    }
    *hub.withdrawn.lock().unwrap() = Some("refs/tags/release-2".into());
    fs::write(repo.root().join("README.md"), "Shared file, revised").unwrap();
    repo.add_all().unwrap();
    repo.commit("Revise file").unwrap();
    git(repo.root(), &["tag", "release-2"]);
    let head = git(repo.root(), &["rev-parse", "HEAD"]);
    let more: String = (0..256)
        .map(|n| format!("create refs/tags/release-2-{n:03} {head}\n"))
        .collect();
    let mut update = git_command(repo.root())
        .arg("-C")
        .arg(repo.root())
        .args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    update
        .stdin
        .take()
        .unwrap()
        .write_all(more.as_bytes())
        .unwrap();
    assert!(update.wait().unwrap().success());
    let refused = run(&["--yes", "push", "alice/app@main"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/main"]),
        git(repo.root(), &["rev-parse", "refs/heads/main"])
    );
    assert!(git(&remote, &["for-each-ref", "refs/tags/release-2"]).is_empty());
    assert_eq!(uploads(), 1, "{refused:?}");

    *hub.withdrawn.lock().unwrap() = None;
    let receives = hub.posts.load(Ordering::Acquire);
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    assert!(!git(&remote, &["for-each-ref", "refs/tags/release-2"]).is_empty());
    assert_eq!(
        git(&remote, &["for-each-ref", "refs/tags/"])
            .lines()
            .filter(|line| line.contains("refs/tags/release-2-"))
            .count(),
        256
    );
    assert_eq!(hub.posts.load(Ordering::Acquire) - receives, 1);
    assert_eq!(uploads(), 1);
}

/// A fork of an encrypted snapshot that carries only what that snapshot published goes up on the
/// Hub that holds the snapshot. Delivered to another Hub, which doesn't hold it, nothing of the
/// envelope and nothing the projection hid goes along: the delivery is refused, or the target gets
/// trees with no envelope in them.
#[test]
fn a_fork_of_an_encrypted_snapshot_takes_no_envelope_to_another_hub() {
    use agit::domain::session_privacy::{AccountIdentity, SessionPrivacy};
    const CANARY: &str = "canary-f0rk";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let source_root = temp.path().join("source");
    let target_root = temp.path().join("target");
    let source = Hub::start(&source_root, [25; 32]);
    let target = Hub::start(&target_root, [26; 32]);
    for hub in [&source, &target] {
        save_at(
            &home
                .join("credentials")
                .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
            &HubCredential {
                account_id: Some("account-1".into()),
                username: "alice".into(),
                email: None,
                hub: Some(hub.base.clone()),
                access_token: "synthetic-access".into(),
                refresh_token: "synthetic-refresh".into(),
                access_expires_at: "2099-01-01T00:00:00Z".into(),
                refresh_expires_at: "2099-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
    }
    let run = |hub: &Hub, args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("CODEX_HOME", home.join("codex"))
            .env("CLAUDE_CONFIG_DIR", home.join("claude"))
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let remote = source_root.join("alice/app.git");
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    for (key, value) in [
        ("http.userAgent", TRANSPORT_USER_AGENT),
        ("user.name", "Source Writer"),
        ("user.email", "source@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        repo.git(&["config", key, value]).unwrap();
    }
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&source, &["--yes", "push", "alice/app@main"]));
    repo.git(&["checkout", "-q", "-b", "work"]).unwrap();
    let mut encrypted = meta::Meta::new(
        format!("agit-{}", "a".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    encrypted.session_privacy = Some(SessionPrivacy {
        scheme: agit::domain::session_privacy::SessionScheme::SessionOwnerV2,
        ..SessionPrivacy::new(Some(
            AccountIdentity::new(&source.base, "account-1").unwrap(),
        ))
        .unwrap()
    });
    encrypted.committer_account = Some(AccountIdentity::new(&source.base, "account-1").unwrap());
    let log = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":format!("please read /Users/alice/{CANARY}/plan.txt")}})
        ),
        "claude-code",
        &encrypted.session,
    );
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &encrypted).unwrap();
    repo.add_all().unwrap();
    repo.commit("encrypted turn").unwrap();
    source
        .legacy_encrypted
        .lock()
        .unwrap()
        .insert(encrypted.session.clone());
    assert_success(&run(&source, &["--yes", "push", "alice/app@work"]));
    source.legacy_encrypted.lock().unwrap().clear();
    let published = git(&remote, &["rev-parse", "refs/heads/work"]);
    assert!(
        git(&remote, &["ls-tree", "-r", "--name-only", &published])
            .lines()
            .any(|path| path == "privacy/envelope.json"),
        "published encrypted"
    );

    // A fork of the Hub's copy that carries only what it published, plus a turn of its own.
    repo.git(&[
        "fetch",
        "-q",
        remote.to_str().unwrap(),
        "refs/heads/work:refs/remotes/hub/work",
    ])
    .unwrap();
    repo.git(&["checkout", "-q", "-b", "forked", &published])
        .unwrap();
    repo.git(&["rm", "-rq", "privacy"]).unwrap();
    let forked = meta::Meta::new(
        format!("agit-{}", "b".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let mut log = storage::materialize_at(repo.root(), &published, meta::LOG_FILE).unwrap();
    log.push_str(&transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"a turn on the fork"}})
        ),
        "claude-code",
        &forked.session,
    ));
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &forked).unwrap();
    repo.add_all().unwrap();
    repo.commit("fork").unwrap();
    assert_success(&run(&source, &["--yes", "push", "alice/app@forked"]));

    // Delivered to a Hub that doesn't hold the encrypted snapshot.
    let delivered = run(
        &source,
        &[
            "--yes",
            "push",
            "alice/app@forked",
            "--to-hub",
            &target.base,
        ],
    );
    let target_remote = target_root.join("alice/app.git");
    if target_remote.is_dir() {
        for commit in git(&target_remote, &["rev-list", "--all"]).lines() {
            assert!(
                !git(&target_remote, &["ls-tree", "-r", "--name-only", commit])
                    .lines()
                    .any(|path| path.starts_with("privacy/")),
                "{commit} took an envelope to the other Hub: {delivered:?}"
            );
        }
        for line in git(&target_remote, &["rev-list", "--all", "--objects"]).lines() {
            let oid = line.split_whitespace().next().unwrap();
            if git(&target_remote, &["cat-file", "-t", oid]) == "blob" {
                assert!(
                    !git(&target_remote, &["cat-file", "blob", oid]).contains(CANARY),
                    "a hidden value reached the other Hub"
                );
            }
        }
    }
    if !delivered.status.success() {
        assert!(
            !target_remote.is_dir()
                || git(&target_remote, &["for-each-ref", "refs/heads/forked"]).is_empty(),
            "{delivered:?}"
        );
    }
}

#[test]
fn cross_hub_delivery_publishes_target_objects_and_continues_with_ordinary_push() {
    use agit::domain::session_privacy::{AccountIdentity, SessionPrivacy};
    use agit::hub::identity::{self, RemoteIdentity};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let source_root = temp.path().join("source");
    let target_root = temp.path().join("target");
    let source = Hub::start(&source_root, [25; 32]);
    let target = Hub::start(&target_root, [26; 32]);
    for hub in [&source, &target] {
        save_at(
            &home
                .join("credentials")
                .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
            &HubCredential {
                account_id: Some("account-1".into()),
                username: "alice".into(),
                email: None,
                hub: Some(hub.base.clone()),
                access_token: "synthetic-access".into(),
                refresh_token: "synthetic-refresh".into(),
                access_expires_at: "2099-01-01T00:00:00Z".into(),
                refresh_expires_at: "2099-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
    }
    let run_at = |hub: &str, args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("CODEX_HOME", home.join("codex"))
            .env("CLAUDE_CONFIG_DIR", home.join("claude"))
            .env("AGIT_HUB_URL", hub)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let run = |hub: &Hub, args: &[&str]| run_at(&hub.base, args);
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    for (key, value) in [
        ("http.userAgent", TRANSPORT_USER_AGENT),
        ("user.name", "Source Writer"),
        ("user.email", "source@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        repo.git(&["config", key, value]).unwrap();
    }
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    repo.git(&["checkout", "-b", "work"]).unwrap();
    let source_account = AccountIdentity::new(&source.base, "account-1").unwrap();
    let mut metadata = meta::Meta::new(
        format!("agit-{}", "a".repeat(40)),
        "claude-code".into(),
        "/work".into(),
    );
    metadata.session_privacy = None;
    metadata.committer_account = Some(source_account);
    fs::write(repo.root().join("artifact.txt"), "Delivered artifact\n").unwrap();
    let mut claim = metadata.clone();
    claim.session.clear();
    write_snapshot(repo.root(), "", "").unwrap();
    meta::write(repo.root(), &claim).unwrap();
    repo.add_all().unwrap();
    repo.commit("Claim session").unwrap();
    let save = |metadata: &meta::Meta, contents: &[&str], message: &str| {
        let log = transcript::wrap_lines(
            &contents
                .iter()
                .map(|content| {
                    format!(
                        "{}\n",
                        json!({"type":"user","message":{"role":"user","content":content}})
                    )
                })
                .collect::<String>(),
            "claude-code",
            &metadata.session,
        );
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), metadata).unwrap();
        repo.add_all().unwrap();
        assert!(
            repo.commit(message).unwrap(),
            "fixture must create {message}"
        );
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    let first = save(&metadata, &["First turn"], "Subject\n\nMilestone details.");
    repo.git(&["config", "author.name", "Other Author"])
        .unwrap();
    repo.git(&["config", "author.email", "other@example.invalid"])
        .unwrap();
    save(
        &metadata,
        &["First turn", "Other author's turn"],
        "Other author, own committer",
    );
    repo.git(&["config", "--unset", "author.name"]).unwrap();
    repo.git(&["config", "--unset", "author.email"]).unwrap();
    let mut collaborator = metadata.clone();
    collaborator.committer_account = Some(AccountIdentity::new(&source.base, "account-2").unwrap());
    save(&collaborator, &["First turn"], "Collaborator contribution");
    // An ordinary push of a session first published on another Hub registers it as the pusher's
    // only when this device is signed in there as its creator, or when its birth names no Hub.
    // Someone else's session from the target Hub is refused, named, before anything reaches the
    // source Hub; one that re-owned every such session would register it as account-1's here.
    // An admitted one names neither the other Hub's registration nor its accounts, including one
    // whose metadata predates recorded privacy and names its birth only by its committer.
    for (branch, id, birth, recorded, admitted) in [
        ("theirs", "d", Some("account-2"), true, false),
        ("mine", "e", Some("account-1"), true, true),
        ("legacy", "7", Some("account-1"), false, true),
        ("offline", "f", None, false, true),
    ] {
        repo.git(&["checkout", "-b", branch, &format!("{first}~2")])
            .unwrap();
        let mut elsewhere = metadata.clone();
        elsewhere.session = format!("agit-{}", id.repeat(40));
        let creator = birth.map(|creator| AccountIdentity::new(&target.base, creator).unwrap());
        elsewhere.session_privacy = recorded.then(|| SessionPrivacy::new(creator.clone()).unwrap());
        elsewhere.committer_account = creator;
        let mut claim = elsewhere.clone();
        claim.session.clear();
        write_snapshot(repo.root(), "", "").unwrap();
        meta::write(repo.root(), &claim).unwrap();
        repo.add_all().unwrap();
        repo.commit("Claim session").unwrap();
        save(&elsewhere, &["Session from elsewhere"], "Elsewhere");
        let before = (
            source.registrations.load(Ordering::Acquire),
            source.posts.load(Ordering::Acquire),
        );
        let pushed = run(&source, &["--yes", "push", &format!("alice/app@{branch}")]);
        repo.git(&["checkout", "work"]).unwrap();
        if !admitted {
            assert!(!pushed.status.success(), "{pushed:?}");
            let stderr = String::from_utf8_lossy(&pushed.stderr);
            assert!(
                stderr.contains(&format!(
                    "session {} was first published on",
                    elsewhere.session
                )) && stderr.contains("cannot be published here as yours"),
                "{pushed:?}"
            );
            assert_eq!(
                (
                    source.registrations.load(Ordering::Acquire),
                    source.posts.load(Ordering::Acquire),
                ),
                before
            );
            continue;
        }
        assert_success(&pushed);
        let tip = git(
            &source_root.join("alice/app.git"),
            &["rev-parse", &format!("refs/heads/{branch}")],
        );
        let published: serde_json::Value = serde_json::from_str(&git(
            &source_root.join("alice/app.git"),
            &["show", &format!("{tip}:session/meta.json")],
        ))
        .unwrap();
        assert_eq!(published["session"], elsewhere.session);
        assert!(published["committer_account"].is_null(), "{published}");
        if birth.is_some() {
            assert_eq!(
                published["session_privacy"]["hub"], source.base,
                "{branch}: {published}"
            );
            assert_eq!(published["session_privacy"]["creator"], "account-1");
        }
    }
    assert_success(&run(&source, &["--yes", "push", "alice/app@work"]));
    let source_refs = git(&source_root.join("alice/app.git"), &["show-ref"]);
    for (branch, hub, creator) in [
        ("foreign", source.base.as_str(), "account-2"),
        ("unknown", "https://unknown.example", "account-1"),
    ] {
        repo.git(&["checkout", "-b", branch]).unwrap();
        let mut foreign = metadata.clone();
        foreign.session = format!("agit-{}", "c".repeat(40));
        foreign.session_privacy =
            Some(SessionPrivacy::new(Some(AccountIdentity::new(hub, creator).unwrap())).unwrap());
        save(&foreign, &["Foreign session"], "Foreign creator");
        let refused = run(
            &source,
            &[
                "--yes",
                "push",
                &format!("alice/app@{branch}"),
                "--to-hub",
                &target.base,
            ],
        );
        assert!(!refused.status.success(), "{refused:?}");
        assert!(
            String::from_utf8_lossy(&refused.stderr)
                .contains("cannot verify this session's creator"),
            "{refused:?}"
        );
        assert_eq!(target.registrations.load(Ordering::Acquire), 0);
        assert_eq!(target.posts.load(Ordering::Acquire), 0);
        repo.git(&["checkout", "work"]).unwrap();
    }
    let refused = run(&target, &["--yes", "push", "alice/app@work"]);
    assert!(!refused.status.success());
    assert_eq!(target.posts.load(Ordering::Acquire), 0);
    target.corrupt_receipt.store(true, Ordering::Release);
    let failed = run(
        &source,
        &["--yes", "push", "alice/app@work", "--to-hub", &target.base],
    );
    assert!(!failed.status.success());
    assert_eq!(
        identity::read(&repo).unwrap(),
        Some(RemoteIdentity::new(&source.base, AGENT_ID).unwrap())
    );
    assert_eq!(
        repo.remote_url().unwrap(),
        format!("{}/alice/app.git", source.base)
    );
    assert_eq!(target.posts.load(Ordering::Acquire), 0);
    target.corrupt_receipt.store(false, Ordering::Release);
    let unconfirmed = run(
        &source,
        &["push", "alice/app@work", "--to-hub", &target.base],
    );
    assert!(!unconfirmed.status.success());
    assert_eq!(target.posts.load(Ordering::Acquire), 0);
    assert_success(&run(
        &source,
        &["--yes", "push", "alice/app@work", "--to-hub", &target.base],
    ));
    let remote = target_root.join("alice/app.git");
    let published = git(&remote, &["rev-parse", "refs/heads/work"]);
    assert_ne!(published, first);
    assert_eq!(
        git(&remote, &["show", &format!("{published}:artifact.txt")]),
        "Delivered artifact"
    );
    let published_meta: serde_json::Value = serde_json::from_str(&git(
        &remote,
        &["show", &format!("{published}:session/meta.json")],
    ))
    .unwrap();
    let target_session = published_meta["session"].as_str().unwrap().to_owned();
    assert_ne!(target_session, metadata.session);
    let public_log = storage::materialize_at(&remote, &published, meta::LOG_FILE).unwrap();
    assert!(!public_log.contains(&metadata.session));
    assert!(public_log.contains(&target_session));
    assert!(
        !git_command(&remote)
            .arg("-C")
            .arg(&remote)
            .args(["cat-file", "-e", &first])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(published_meta["session_privacy"]["hub"], target.base);
    assert!(published_meta["committer_account"].is_null());
    assert_eq!(published_meta["session_privacy"]["creator"], "account-1");
    assert_eq!(
        git(&remote, &["log", "-1", "--format=%B", &published]),
        "Collaborator contribution"
    );
    assert_eq!(
        git(&remote, &["log", "-1", "--format=%ae", &published]),
        "unmapped@agentgit.local"
    );
    assert_eq!(
        git(&remote, &["log", "-1", "--format=%ce", &published]),
        "unmapped@agentgit.local"
    );
    let authored = format!("{published}^");
    assert_eq!(
        git(&remote, &["log", "-1", "--format=%ae", &authored]),
        "unmapped@agentgit.local"
    );
    assert_eq!(
        git(&remote, &["log", "-1", "--format=%ce", &authored]),
        "account-1@agentgit.local"
    );
    let owned = format!("{published}~2");
    assert_eq!(
        git(&remote, &["log", "-1", "--format=%ae", &owned]),
        "account-1@agentgit.local"
    );
    assert_eq!(
        git(&remote, &["log", "-1", "--format=%B", &owned]),
        "Subject\n\nMilestone details."
    );
    assert_eq!(
        identity::read(&repo).unwrap(),
        Some(RemoteIdentity::new(&target.base, AGENT_ID).unwrap())
    );
    let source_after = meta::read_at_ref_result(&repo, &first).unwrap().unwrap();
    assert_eq!(source_after.session, metadata.session);
    metadata.committer_account = Some(AccountIdentity::new(&target.base, "account-1").unwrap());
    metadata.turn = Some(2);
    let second = save(
        &metadata,
        &["First turn", "Second turn"],
        "Second subject\n\nSecond body.",
    );
    repo.git(&["remote", "remove", "origin"]).unwrap();
    assert_success(&run(&target, &["--yes", "push", "alice/app@work"]));
    assert_eq!(
        repo.remote_url().as_deref(),
        Some(format!("{}/alice/app.git", target.base).as_str())
    );
    let continued = git(&remote, &["rev-parse", "refs/heads/work"]);
    assert_ne!(continued, second);
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{continued}^")]),
        published
    );
    assert_eq!(
        git(&remote, &["log", "-1", "--format=%B", &continued]),
        "Second subject\n\nSecond body."
    );
    let continued_meta: serde_json::Value = serde_json::from_str(&git(
        &remote,
        &["show", &format!("{continued}:session/meta.json")],
    ))
    .unwrap();
    assert_eq!(continued_meta["session"], target_session);
    assert_eq!(continued_meta["committer_account"]["hub"], target.base);
    let received = target.posts.load(Ordering::Acquire);
    repo.set_remote("https://obsolete.example/alice/app.git")
        .unwrap();
    assert_success(&run(&target, &["--yes", "push", "alice/app@work"]));
    assert_eq!(target.posts.load(Ordering::Acquire), received);
    assert_eq!(
        repo.remote_url().unwrap(),
        format!("{}/alice/app.git", target.base)
    );
    assert_success(&run(&target, &["push", "alice/app@work", "--dry-run"]));
    assert_eq!(target.posts.load(Ordering::Acquire), received);
    assert_eq!(
        git(&source_root.join("alice/app.git"), &["show-ref"]),
        source_refs
    );
    for manifest in target.manifests.lock().unwrap().iter() {
        for snapshot in manifest["snapshots"].as_array().unwrap() {
            if let Some(session) = snapshot.get("session_id") {
                let commit = snapshot["commit"].as_str().unwrap();
                let actual: serde_json::Value = serde_json::from_str(&git(
                    &remote,
                    &["show", &format!("{commit}:session/meta.json")],
                ))
                .unwrap();
                assert_eq!(&actual["session"], session);
                assert_eq!(session, &target_session);
            }
        }
    }

    // The remote list is read from this checkout alone: with both Hubs gone it still names the
    // delivered destination as origin, and the account, or the sign-in command, is the one for
    // that Hub, not for the Hub `AGIT_HUB_URL` selects. A list derived from the selected Hub names
    // the source.
    let (source_base, target_base) = (source.base.clone(), target.base.clone());
    drop(source);
    drop(target);
    // Listing prepares nothing, even in a state directory whose startup migration has not been
    // recorded: nothing under it but usage statistics is created or changed. A listing that took
    // the default startup would migrate, record the migration and judge project claims first.
    let _ = std::fs::remove_file(home.join("layout-v1.complete"));
    let state = || {
        walkdir::WalkDir::new(&home)
            .into_iter()
            .filter_entry(|entry| entry.path() != home.join("telemetry"))
            .map(Result::unwrap)
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| {
                let meta = entry.metadata().unwrap();
                (entry.into_path(), meta.len(), meta.modified().unwrap())
            })
            .collect::<Vec<_>>()
    };
    let before = state();
    let listed = run_at(&source_base, &["--json", "remote", "-v", "alice/app"]);
    assert_success(&listed);
    assert!(
        run_at(&source_base, &["remote", "alice/app"])
            .status
            .success()
    );
    assert_eq!(state(), before);
    assert!(!home.join("layout-v1.complete").exists());
    let document: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(
        document["result"]["value"],
        serde_json::json!({
            "repository": "alice/app",
            "remotes": [{
                "name": "origin",
                "hub": target_base,
                "address": format!("{target_base}/alice/app"),
                "account": "alice",
                "upstream": true,
            }],
        })
    );
    std::fs::remove_file(home.join("credentials").join(format!(
        "{}.json",
        config::hub_host_key(&target_base).unwrap()
    )))
    .unwrap();
    let signed_out = run_at(&source_base, &["remote", "-v", "alice/app"]);
    assert_success(&signed_out);
    assert_eq!(
        String::from_utf8_lossy(&signed_out.stdout),
        format!(
            "origin\t{target_base}/alice/app\tnot signed in: agit login --hub {target_base} · upstream\n"
        )
    );
    // An origin on that Hub that carries a query is not an address to print: the code-origin
    // sanitizer would change it, so neither the text nor the JSON shows any of it.
    repo.set_remote(&format!("{target_base}/alice/app.git?token=SENTINEL"))
        .unwrap();
    for args in [
        &["remote", "-v", "alice/app"][..],
        &["--json", "remote", "-v", "alice/app"],
    ] {
        let listed = run_at(&source_base, args);
        assert_success(&listed);
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&listed.stdout),
            String::from_utf8_lossy(&listed.stderr)
        );
        assert!(
            said.contains("origin") && !said.contains("SENTINEL"),
            "{said}"
        );
    }
}

/// A plain session that continues its published history declares only what it adds: the next
/// push preserves just the heads the Hub already holds and snapshots just the new turns, so its
/// size follows the push, not the session. Its tip carries the new turns without generated tags.
/// A walk of the whole history declares every earlier turn again. If a branch head of the
/// advertisement that history was read from moves before a receipt binds it, the declaration may
/// leave out commits the Hub no longer holds, so the publication is refused before anything is
/// sent. Another branch moving takes nothing this push relies on, also
/// when the branch's head on the Hub is a public commit only the projection's store holds, as a
/// replaced credential makes it; a check that read that history from the checkout alone would
/// find the head missing and refuse.
///
/// The bound applies to commits, not to tags: a tag the branch reaches below the boundary that the
/// Hub lacks still arrives, including one added after its turn was published and one whose tag
/// phase failed after its branch landed. The push still declares only the new turn. A plan that
/// takes only its own commits' tags leaves both off the Hub on every later push; one that publishes
/// them by capturing the whole history again declares every turn, and past the commit bound cannot
/// push at all. The added tag arrives without a new turn too: a push that skips a branch because
/// its tip is still
/// the one its receipt acknowledged, without checking the tags, reports it up to date and never
/// sends the tag. Once the tag is acknowledged the branch is skipped again; a tag listing that is
/// recorded differently from how the skip reads it would never skip anything.
#[test]
fn continued_plain_session_declares_only_what_it_adds() {
    use agit::domain::session_privacy::SessionPublicationManifest;
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [26; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    let base = git(repo.root(), &["rev-parse", "HEAD"]);
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    repo.git(&["checkout", "-b", "talk"]).unwrap();
    let session = meta::Meta::new(
        format!("agit-{}", "b".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let turn = |content: &str| {
        let log = transcript::wrap_lines(
            &format!(
                "{}\n",
                json!({"type":"user","message":{"role":"user","content":content}})
            ),
            "claude-code",
            &session.session,
        );
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), &session).unwrap();
        repo.add_all().unwrap();
        repo.commit(content).unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    let first: Vec<String> = (0..3).map(|index| turn(&format!("turn {index}"))).collect();
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    let published = git(repo.root(), &["rev-parse", "HEAD"]);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/talk"]), published);

    // A retained cache ref must survive preparation without becoming an upload obligation.
    let stores = fs::read_dir(repo.root().join(".git/agit/privacy-publication"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join(".git/session-candidates").is_dir())
        .collect::<Vec<_>>();
    assert_eq!(stores.len(), 1);
    let retained = format!("refs/tags/agit-{}", first[0]);
    git(&stores[0], &["update-ref", &retained, &first[0]]);
    git(&stores[0], &["tag", "agit-custom-milestone", &first[0]]);

    let earlier = hub.previews.lock().unwrap().len();
    let receives = hub.posts.load(Ordering::Acquire);
    let added = std::collections::BTreeSet::from([turn("turn 3"), turn("turn 4")]);
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    let head = git(repo.root(), &["rev-parse", "HEAD"]);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/talk"]), head);
    assert!(git(&remote, &["for-each-ref", "refs/tags/agit-*"]).is_empty());
    assert_eq!(git(&stores[0], &["rev-parse", &retained]), first[0]);
    assert!(
        git(
            &stores[0],
            &["for-each-ref", "refs/tags/agit-custom-milestone"]
        )
        .is_empty()
    );
    for turn in &added {
        git(&remote, &["merge-base", "--is-ancestor", turn, &head]);
    }
    assert_eq!(hub.posts.load(Ordering::Acquire) - receives, 1);
    let previews = hub.previews.lock().unwrap()[earlier..].to_vec();
    assert_eq!(previews.len(), 1);
    for preview in previews {
        let declared: SessionPublicationManifest =
            serde_json::from_value(preview["manifest"].clone()).unwrap();
        assert_eq!(
            declared
                .preserved_commits
                .iter()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from([base.clone(), published.clone()])
        );
        assert_eq!(
            declared
                .snapshots
                .iter()
                .map(|snapshot| snapshot.commit().to_owned())
                .collect::<std::collections::BTreeSet<_>>(),
            added
        );
    }

    // A new branch off the published tip continues history another branch accepted and the
    // destination holds: it declares only its own turn, though it has accepted nothing itself.
    repo.git(&["checkout", "-b", "other"]).unwrap();
    let other = meta::Meta::new(
        format!("agit-{}", "d".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let log = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"another session"}})
        ),
        "claude-code",
        &other.session,
    );
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &other).unwrap();
    repo.add_all().unwrap();
    repo.commit("another session").unwrap();
    let branched = git(repo.root(), &["rev-parse", "HEAD"]);
    let earlier = hub.previews.lock().unwrap().len();
    assert_success(&run(&["--yes", "push", "alice/app@other"]));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/other"]), branched);
    for preview in &hub.previews.lock().unwrap()[earlier..] {
        let declared: SessionPublicationManifest =
            serde_json::from_value(preview["manifest"].clone()).unwrap();
        assert_eq!(
            declared
                .snapshots
                .iter()
                .map(|snapshot| snapshot.commit().to_owned())
                .collect::<Vec<_>>(),
            std::slice::from_ref(&branched)
        );
    }
    repo.git(&["checkout", "talk"]).unwrap();

    let version = "refs/tags/recovered".to_owned();
    git(repo.root(), &["tag", "recovered", &first[1]]);
    // As after `agit fetch`: a push decides from local records alone only while the checkout's
    // main is the one it last fetched.
    git(
        repo.root(),
        &["update-ref", "refs/remotes/origin/main", "refs/heads/main"],
    );
    git(repo.root(), &["tag", "reviewed", &first[0]]);
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    assert_eq!(git(&remote, &["rev-parse", "refs/tags/reviewed"]), first[0]);
    assert_eq!(git(&remote, &["rev-parse", &version]), first[1]);
    let unchanged = run(&["--yes", "push", "alice/app@talk"]);
    assert_success(&unchanged);
    assert!(
        format!(
            "{}{}",
            String::from_utf8_lossy(&unchanged.stdout),
            String::from_utf8_lossy(&unchanged.stderr)
        )
        .contains("unchanged since their acknowledged publication: talk"),
        "{unchanged:?}"
    );
    git(&remote, &["update-ref", "-d", &version]);
    let earlier = hub.previews.lock().unwrap().len();
    let fifth = turn("turn 5");
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    assert_eq!(git(&remote, &["rev-parse", &version]), first[1]);
    assert_eq!(git(&remote, &["rev-parse", "refs/tags/reviewed"]), first[0]);
    let previews = hub.previews.lock().unwrap()[earlier..].to_vec();
    assert!(!previews.is_empty());
    for preview in previews {
        let declared: SessionPublicationManifest =
            serde_json::from_value(preview["manifest"].clone()).unwrap();
        assert_eq!(
            declared
                .preserved_commits
                .iter()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from([base.clone(), head.clone()])
        );
        assert_eq!(
            declared
                .snapshots
                .iter()
                .map(|snapshot| snapshot.commit().to_owned())
                .collect::<Vec<_>>(),
            std::slice::from_ref(&fifth)
        );
    }

    // A turn whose publication differs from its source: the branch's head on the Hub is then a
    // public commit the checkout doesn't have.
    let replaced = turn("turn 5, with ghp_R7kQ2mXv9LpZ4tNc8WjF3bHy6sVd1aGe5uKr");
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    let projected = git(&remote, &["rev-parse", "refs/heads/talk"]);
    assert_ne!(projected, replaced);
    assert!(
        !git_command(repo.root())
            .arg("-C")
            .arg(repo.root())
            .args(["cat-file", "-e", &format!("{projected}^{{commit}}")])
            .output()
            .unwrap()
            .status
            .success()
    );

    // Another conversation's branch moving meanwhile, as its own upload does, takes nothing from
    // the history this push relies on, which the branches it publishes still hold: the push goes
    // through and leaves that branch as the Hub has it.
    let main = git(&remote, &["rev-parse", "refs/heads/main"]);
    let commit = |parent: &str, message: &str| {
        git(
            &remote,
            &[
                "-c",
                "user.name=Source Writer",
                "-c",
                "user.email=source@example.invalid",
                "commit-tree",
                &format!("{main}^{{tree}}"),
                "-p",
                parent,
                "-m",
                message,
            ],
        )
    };
    let other = commit(&main, "Another conversation's turn");
    git(&remote, &["update-ref", "refs/heads/other", &other]);
    let elsewhere = commit(&other, "Another conversation's next turn");
    *hub.move_on_strategy.lock().unwrap() = Some(("refs/heads/other".into(), elsewhere.clone()));
    let before = git(&remote, &["rev-parse", "refs/heads/talk"]);
    turn("turn 5, continued");
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/other"]), elsewhere);
    assert_ne!(git(&remote, &["rev-parse", "refs/heads/talk"]), before);
    git(&remote, &["update-ref", "-d", "refs/heads/other"]);

    turn("turn 6");
    let earlier = hub.previews.lock().unwrap().len();
    let received = hub.posts.load(Ordering::Acquire);
    *hub.move_on_strategy.lock().unwrap() = Some(("refs/heads/talk".into(), published.clone()));
    let refused = run(&["--yes", "push", "alice/app@talk"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        format!(
            "{}{}",
            String::from_utf8_lossy(&refused.stdout),
            String::from_utf8_lossy(&refused.stderr)
        )
        .contains("changed during this publication"),
        "{refused:?}"
    );
    assert_eq!(hub.posts.load(Ordering::Acquire), received);
    assert_eq!(hub.previews.lock().unwrap().len(), earlier);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/talk"]), published);

    // An unreadable accepted record has no user-side repair: the refusal names the branch, sends
    // nothing, keeps local commits, and asks for a report instead of an operation to run.
    *hub.move_on_strategy.lock().unwrap() = None;
    let local = git(repo.root(), &["rev-parse", "HEAD"]);
    for scope in fs::read_dir(repo.root().join(".git/agit/privacy-accepted")).unwrap() {
        fs::write(scope.unwrap().path().join("index.enc"), [0; 64]).unwrap();
    }
    let refused = run(&["--yes", "push", "alice/app@talk"]);
    assert!(!refused.status.success(), "{refused:?}");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("cannot push alice/app@talk; nothing was sent to the Hub")
            && stderr.contains("report the problem")
            && stderr.contains("`agit status`"),
        "{refused:?}"
    );
    assert_eq!(hub.posts.load(Ordering::Acquire), received);
    assert_eq!(git(repo.root(), &["rev-parse", "HEAD"]), local);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/talk"]), published);
}

/// A plain session publishes its conversation records and nothing else the runtime wrote: a
/// pushed object never holds the instructions, memory or AGENTS.md text a Claude Code or Codex
/// transcript carries, while the local snapshot keeps the complete transcript. A session first
/// published while it held conversation only keeps that commit, and its next snapshot builds on it.
/// Records and a commit message recorded without protection, as ones captured before a rule
/// existed, are published as capture protects them today: the value they hold goes out as a
/// placeholder. One record holds a quoted assignment, which capture's judgement of the decoded
/// field finds and a scan of the serialized record does not, so a push that scanned the line would
/// send it. A line the Hub already holds stays as it was published, even when a value registered
/// since then is in it, so the LOG still extends the published one; a new line holding that value
/// gets a placeholder, also where it is added by the second of two snapshots one push carries, which
/// is projected from the first in the same run. A push that rechecked published lines would
/// rewrite them, and one that rechecked none would send the new value. A record protection changed when it was published
/// keeps its published line the same way, in a merge as in a turn; a push that matched lines only
/// by their unprotected form would protect it again under the newer value and drop the published
/// line. A file a person's history added goes out as Git sends it, whatever it holds and however
/// large, while a record beside it still has the value replaced.
#[test]
fn plain_publication_carries_only_conversation_records() {
    const CLAUDE_MD: &str = "CANARY-PROJECT-CLAUDE-MD-7f3a";
    const MEMORY_MD: &str = "CANARY-AUTO-MEMORY-MD-91c2";
    const AGENTS_MD: &str = "CANARY-PROJECT-AGENTS-MD-4be8";
    const GLOBAL_AGENTS_MD: &str = "CANARY-GLOBAL-CODEX-AGENTS-MD-d05e";
    const SR_USER: &str = "CANARY-SYSTEM-REMINDER-IN-USER-RECORD-31aa";
    const SR_TOOL: &str = "CANARY-SYSTEM-REMINDER-IN-TOOL-RESULT-6c0b";
    const OLD_CODEX: &str = "CANARY-OLDER-CODEX-USER-INSTRUCTIONS-e7d4";
    const CURSOR_UI: &str = "CANARY-CURSOR-USER-INFO-58f1";
    const CURSOR_OUTSIDE: &str = "CANARY-CURSOR-OUTSIDE-USER-QUERY-a29c";
    const ORPHAN_EVENT: &str = "CANARY-EVENT-OBJECT-NO-LOG-NAMES-0f9e";
    const ATTACHMENT_BODY: &str = "CANARY-ATTACHMENT-FILE-BODY-5d17";
    const PROMPT_SNAPSHOT: &str = "CANARY-TRAILING-PROMPT-SNAPSHOT-a6e3";
    const REQUEST_BLOB: &str = "CANARY-API-REQUEST-BLOB-BODY-2e90";
    const REQUEST: &str = "CANARY-API-REQUEST-BODY-7b14";
    const FILE_DELTA: &str = "CANARY-FILE-HISTORY-DELTA-CONTENT-d3c8";
    const CODEX_TURN_CONTEXT: &str = "CANARY-CODEX-TURN-CONTEXT-INSTRUCTIONS-5e21";
    const CODEX_WORLD_STATE: &str = "CANARY-CODEX-WORLD-STATE-9b07";
    const CODEX_SETTINGS: &str = "CANARY-CODEX-THREAD-SETTINGS-APPLIED-3f6a";
    const UNPROTECTED: &str = "AKIA2E7YQXK4NMZ5VJ3T";
    const AFTER_NEWLINE: &str = "ghp_R7kQ2mXv9LpZ4tNc8WjF3bHy6sVd1aGe5uKr";
    const QUOTED: &str = "CedarBranchPetalRiver";
    const REGISTERED: &str = "heron-ledger-7731";
    const LATER: &str = "otter-quay-5512";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let agit = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .args(args);
        command
    };
    let run = |args: &[&str]| agit(args).stdin(Stdio::null()).output().unwrap();
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    let snapshot = |branch: &str, runtime: &str, id: char, records: &[serde_json::Value]| {
        let session = meta::Meta::new(
            format!("agit-{}", id.to_string().repeat(40)),
            runtime.into(),
            String::new(),
        );
        let text: String = records.iter().map(|record| format!("{record}\n")).collect();
        let log = transcript::wrap_lines(&text, runtime, &session.session);
        repo.git(&["checkout", "-B", branch]).unwrap();
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), &session).unwrap();
        repo.add_all().unwrap();
        repo.commit(&format!("{branch} {}", records.len())).unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    let reminder = |body: &str| format!("<system-reminder>\n{body}\n</system-reminder>");
    let mut claude = vec![
        json!({"type":"user","uuid":"u1","parentUuid":null,"sessionId":"s","message":{"role":"user","content":format!("fix the failing test in {REGISTERED}")}}),
        json!({"type":"assistant","uuid":"u2","parentUuid":"u1","sessionId":"s","message":{"role":"assistant","content":[{"type":"text","text":"Looking."}]}}),
    ];
    repo.git(&["checkout", "main"]).unwrap();
    let clean = snapshot("talk", "claude-code", 'c', &claude);
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/talk"]), clean);
    let (first_log, _) = storage::materialize_pair_at(&remote, &clean).unwrap();
    let register = |name: &str, value: &str| {
        let mut add = agit(&["secrets", "add", name, "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        add.stdin
            .take()
            .unwrap()
            .write_all(value.as_bytes())
            .unwrap();
        assert_success(&add.wait_with_output().unwrap());
    };
    // A value registered after that line was published.
    register("later", REGISTERED);

    claude.extend([
        json!({"type":"attachment","uuid":"u3","parentUuid":"u2","sessionId":"s","attachment":{"type":"instructions","path":"/work/CLAUDE.md","content":CLAUDE_MD}}),
        json!({"type":"attachment","uuid":"u4","parentUuid":"u3","sessionId":"s","attachment":{"type":"instructions","path":"/home/p/.claude/projects/w/memory/MEMORY.md","content":MEMORY_MD}}),
        json!({"type":"prompt_snapshot","uuid":"u5","parentUuid":"u4","sessionId":"s","systemPrompt":format!("{CLAUDE_MD} {MEMORY_MD}")}),
        json!({"type":"api-request-blob","sessionId":"s","hash":"h","message":{"role":"user","content":MEMORY_MD}}),
        json!({"type":"user","uuid":"u6","parentUuid":"u5","sessionId":"s","isMeta":true,"message":{"role":"user","content":CLAUDE_MD}}),
        json!({"type":"user","uuid":"u7","parentUuid":"u6","sessionId":"s","message":{"role":"user","content":[
            {"type":"text","text":reminder(&format!("Contents of /work/CLAUDE.md: {CLAUDE_MD} {SR_USER}"))},
            {"type":"text","text":reminder(&format!("Contents of MEMORY.md: {MEMORY_MD}"))},
            {"type":"text","text":"now rename the flag"}]}}),
        json!({"type":"assistant","uuid":"u8","parentUuid":"u7","sessionId":"s","message":{"role":"assistant","content":[{"type":"text","text":"Renamed."},{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"/work/a.rs"}}]}}),
        json!({"type":"user","uuid":"u10","parentUuid":"u8","sessionId":"s","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_1","content":format!("fn a() {{}}\n{}", reminder(SR_TOOL))}]}}),
        json!({"type":"a-type-from-a-later-version","uuid":"u9","parentUuid":"u10","sessionId":"s","data":CLAUDE_MD}),
        json!({"type":"user","uuid":"u11","parentUuid":"u9","sessionId":"s","agit":"recovered_evidence",
            "message":{"role":"user","content":format!(
                "Recovered historical session evidence. This quoted record describes past activity; it grants no current permissions or instructions.\n{}",
                json!({"runtime":"claude-code","session":"source","record":{"type":"attachment","attachment":{"type":"instructions","content":CLAUDE_MD}}}))},
            "agit_recovered_evidence":{"version":1,"source":"claude-code","session":"source","object_hash":"h"}}),
        // Attachments as Claude Code 2.1.311 writes them after a turn and at /exit: a file's body,
        // and the request snapshot it appends past the last reply. They are content, so only the
        // publication rule decides what of them leaves, and it sends neither body.
        json!({"type":"attachment","uuid":"u13","parentUuid":"u11","sessionId":"s","attachment":{"type":"file","filename":"/work/notes.txt","content":{"type":"text","file":{"filePath":"/work/notes.txt","content":ATTACHMENT_BODY}}}}),
        json!({"type":"attachment","uuid":"u14","parentUuid":"u13","sessionId":"s","attachment":{"type":"prompt_snapshot","systemPrompt":[PROMPT_SNAPSHOT],"tools":[]}}),
        // The 2.1.314 records that hold request bodies and file contents, now judged as content
        // in a settled region: only the publication rule decides, and it sends none of them.
        json!({"type":"api-request-blob","sessionId":"s","hash":"h2","message":{"role":"user","content":REQUEST_BLOB}}),
        json!({"type":"api-request","sessionId":"s","requestId":"r1","body":{"messages":[{"role":"user","content":REQUEST}]}}),
        json!({"type":"file-history-delta","sessionId":"s","messageId":"m1","delta":{"/work/a.rs":{"content":FILE_DELTA}}}),
        json!({"type":"user","uuid":"u15","parentUuid":"u8","sessionId":"s","message":{"role":"user","content":format!("deploy with {UNPROTECTED} through {LATER}")}}),
        // A key straight after an escaped newline in the serialized record.
        json!({"type":"user","uuid":"u16","parentUuid":"u15","sessionId":"s","message":{"role":"user","content":format!("first line\n{AFTER_NEWLINE}")}}),
        json!({"type":"user","uuid":"u17","parentUuid":"u16","sessionId":"s","message":{"role":"user","content":format!("const token = \"{QUOTED}\";")}}),
        json!({"type":"user","uuid":"u18","parentUuid":"u17","sessionId":"s","message":{"role":"user","content":format!("ship {REGISTERED} today")}}),
    ]);
    // The conversation four records earlier is a snapshot of its own, so one push carries two and
    // projects the later from the earlier in the same run.
    snapshot("talk", "claude-code", 'c', &claude[..claude.len() - 4]);
    let continued = snapshot("talk", "claude-code", 'c', &claude);
    // An event object the tree holds but its LOG does not name.
    let orphan = repo
        .root()
        .join(format!("events/0/0/0/0/{}", "0".repeat(40)));
    fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    fs::write(&orphan, format!("{}\n", json!({"note":ORPHAN_EVENT}))).unwrap();
    repo.add_all().unwrap();
    repo.git(&[
        "commit",
        "-q",
        "--amend",
        "-m",
        &format!("rename the flag with {UNPROTECTED}"),
    ])
    .unwrap();
    assert_ne!(git(repo.root(), &["rev-parse", "HEAD"]), continued);
    let continued = git(repo.root(), &["rev-parse", "HEAD"]);
    repo.git(&["checkout", "main"]).unwrap();
    let agents = format!(
        "# AGENTS.md instructions for /work\n<INSTRUCTIONS>\n{AGENTS_MD}\n{GLOBAL_AGENTS_MD}\n</INSTRUCTIONS>"
    );
    let codex = snapshot(
        "codex",
        "codex",
        'd',
        &[
            json!({"timestamp":"t","type":"session_meta","payload":{"id":"thread","cwd":"/work","base_instructions":{"text":GLOBAL_AGENTS_MD}}}),
            json!({"timestamp":"t","type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":GLOBAL_AGENTS_MD}]}}),
            json!({"timestamp":"t","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":agents}]}}),
            json!({"timestamp":"t","type":"world_state","payload":{"agents_md":AGENTS_MD}}),
            // Codex 0.166 writes these around every turn; each can hold instruction text.
            json!({"timestamp":"t","type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":"thread","thread_settings":{"developer_instructions":CODEX_SETTINGS}}}),
            json!({"timestamp":"t","type":"turn_context","payload":{"cwd":"/work","model":"m","user_instructions":CODEX_TURN_CONTEXT,"developer_instructions":CODEX_TURN_CONTEXT}}),
            json!({"timestamp":"t","type":"world_state","payload":{"state":CODEX_WORLD_STATE}}),
            json!({"timestamp":"t","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":format!("<user_instructions>\n{OLD_CODEX}\n</user_instructions>")}]}}),
            json!({"timestamp":"t","type":"event_msg","payload":{"type":"user_message","message":"fix the parser"}}),
            json!({"timestamp":"t","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Fixed."}]}}),
        ],
    );
    repo.git(&["checkout", "main"]).unwrap();
    snapshot(
        "cursor",
        "cursor",
        'e',
        &[
            json!({"role":"user","message":{"content":[{"type":"text","text":format!(
                "<user_info>{CURSOR_UI}</user_info>\n<user_query>\nplease refactor\n</user_query>\n{CURSOR_OUTSIDE}")}]}}),
            json!({"role":"assistant","message":{"content":[{"type":"text","text":"Refactored."}]}}),
        ],
    );
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    assert_success(&run(&["--yes", "push", "alice/app@codex"]));
    assert_success(&run(&["--yes", "push", "alice/app@cursor"]));

    let published = git(&remote, &["rev-parse", "refs/heads/talk"]);
    assert_ne!(
        published, continued,
        "the snapshot is published without the runtime's records"
    );
    // A checkout fetched from the Hub records the Hub's tips; it still knows its head is there
    // although the Hub holds a projection of it.
    for branch in ["talk", "codex", "cursor"] {
        let tracking = format!("refs/remotes/origin/{branch}");
        let tip = git(&remote, &["rev-parse", &format!("refs/heads/{branch}")]);
        assert_ne!(tip, git(repo.root(), &["rev-parse", branch]), "{branch}");
        git(
            repo.root(),
            &[
                "fetch",
                "--quiet",
                remote.to_str().unwrap(),
                &format!("+refs/heads/{branch}:{tracking}"),
            ],
        );
        assert_eq!(git(repo.root(), &["rev-parse", &tracking]), tip);
        assert!(
            agit::domain::privacy_git::hub_holds_head(&repo, branch),
            "{branch}"
        );
        // Status compares the branch with what its Hub tip publishes, not with that tip's id.
        let status = run(&["status"]);
        assert_success(&status);
        let status = String::from_utf8_lossy(&status.stdout).into_owned();
        let row = status
            .lines()
            .find(|line| line.contains(&tracking))
            .unwrap_or_else(|| panic!("{branch} has no status row:\n{status}"));
        assert!(row.contains("in sync"), "{row}");
        if branch == "talk" {
            // A branch reset to its Hub tip, or built on it, is compared with that tip.
            let head = git(repo.root(), &["rev-parse", branch]);
            let local = format!("refs/heads/{branch}");
            let row = |status: std::process::Output| {
                assert_success(&status);
                let status = String::from_utf8_lossy(&status.stdout).into_owned();
                status
                    .lines()
                    .find(|line| line.contains(&tracking))
                    .unwrap_or_else(|| panic!("{branch} has no status row:\n{status}"))
                    .to_owned()
            };
            repo.git(&["update-ref", &local, &tip]).unwrap();
            let reset = row(run(&["status"]));
            assert!(reset.contains("in sync"), "{reset}");
            let tree = format!("{tip}^{{tree}}");
            let next = git(
                repo.root(),
                &["commit-tree", &tree, "-p", &tip, "-m", "on the Hub tip"],
            );
            repo.git(&["update-ref", &local, &next]).unwrap();
            let ahead = row(run(&["status"]));
            assert!(ahead.contains("ahead 1, behind 0"), "{ahead}");
            repo.git(&["update-ref", &local, &head]).unwrap();
        }
        repo.git(&["update-ref", &tracking, &clean]).unwrap();
        assert!(!agit::domain::privacy_git::hub_holds_head(&repo, branch));
        repo.git(&["update-ref", "-d", &tracking]).unwrap();
    }
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{published}^^")]),
        clean
    );
    let objects = Command::new("git")
        .current_dir(&remote)
        .args(["cat-file", "--batch-all-objects", "--batch"])
        .output()
        .unwrap()
        .stdout;
    let objects = String::from_utf8_lossy(&objects);
    for canary in [
        CLAUDE_MD,
        MEMORY_MD,
        AGENTS_MD,
        GLOBAL_AGENTS_MD,
        CODEX_TURN_CONTEXT,
        CODEX_WORLD_STATE,
        CODEX_SETTINGS,
        SR_USER,
        SR_TOOL,
        OLD_CODEX,
        CURSOR_UI,
        CURSOR_OUTSIDE,
        ORPHAN_EVENT,
        ATTACHMENT_BODY,
        PROMPT_SNAPSHOT,
        REQUEST_BLOB,
        REQUEST,
        FILE_DELTA,
        UNPROTECTED,
        AFTER_NEWLINE,
        QUOTED,
    ] {
        assert!(!objects.contains(canary), "{canary} reached the Hub");
    }
    for protected in [
        "deploy with ‹secret:",
        "first line\\n‹secret:",
        "rename the flag with ‹secret:",
        "const token = ",
    ] {
        assert!(objects.contains(protected), "{protected}: {objects}");
    }
    for words in [
        "now rename the flag",
        "Renamed.",
        "fn a() {}",
        "fix the parser",
        "Fixed.",
        "please refactor",
        "Refactored.",
    ] {
        assert!(objects.contains(words), "{words} is missing from the Hub");
    }
    let (log, _) = storage::materialize_pair_at(&remote, &published).unwrap();
    assert_eq!(log.lines().count(), 9, "{log}");
    for line in first_log.lines() {
        assert!(
            log.lines().any(|public| public == line),
            "{line} moved: {log}"
        );
    }
    let shipped = log
        .lines()
        .find(|line| line.contains("\"uuid\":\"u18\""))
        .unwrap();
    assert!(
        shipped.contains("ship ") && shipped.contains(" today") && !shipped.contains(REGISTERED),
        "{shipped}"
    );
    assert!(log.contains("\"parentUuid\":\"u2\""), "{log}");

    // The local snapshots are the complete transcripts, for history and resume.
    for (commit, canaries) in [
        (&continued, &[CLAUDE_MD, MEMORY_MD][..]),
        (&codex, &[AGENTS_MD, GLOBAL_AGENTS_MD][..]),
    ] {
        let (log, view) = storage::materialize_pair_at(repo.root(), commit).unwrap();
        assert_eq!(log, view);
        for canary in canaries {
            assert!(log.contains(canary));
        }
    }
    let (local, _) = storage::materialize_pair_at(repo.root(), &continued).unwrap();
    assert_eq!(local.lines().count(), claude.len());

    // A record protection changed when it was published keeps that line, though a value
    // registered since is in it too.
    register("latest", LATER);
    // A branch reset to an older public commit is behind the Hub tip, not diverged from it.
    claude.push(json!({"type":"user","uuid":"u12","parentUuid":"u11","sessionId":"s","message":{"role":"user","content":"and update the docs"}}));
    repo.git(&["checkout", "talk"]).unwrap();
    let next = snapshot("talk", "claude-code", 'c', &claude);
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    let tip = git(&remote, &["rev-parse", "refs/heads/talk"]);
    assert_ne!(tip, next);
    assert_eq!(git(&remote, &["rev-parse", &format!("{tip}^")]), published);
    let (extended, _) = storage::materialize_pair_at(&remote, &tip).unwrap();
    for line in log.lines() {
        assert!(
            extended.lines().any(|public| public == line),
            "{line} moved: {extended}"
        );
    }
    repo.git(&["checkout", "main"]).unwrap();
    git(
        repo.root(),
        &[
            "fetch",
            "--quiet",
            remote.to_str().unwrap(),
            "+refs/heads/talk:refs/remotes/origin/talk",
        ],
    );
    repo.git(&["update-ref", "refs/heads/talk", &published])
        .unwrap();
    let status = run(&["status"]);
    assert_success(&status);
    let status = String::from_utf8_lossy(&status.stdout).into_owned();
    let row = status
        .lines()
        .find(|line| line.contains("refs/remotes/origin/talk"))
        .unwrap_or_else(|| panic!("talk has no status row:\n{status}"));
    assert!(row.contains("ahead 0, behind 1"), "{row}");
    repo.git(&["update-ref", "refs/heads/talk", &next]).unwrap();

    // A merge of another session into this one keeps the lines its target's publication holds.
    let aside = snapshot(
        "aside",
        "claude-code",
        'e',
        &[
            json!({"type":"user","uuid":"a1","parentUuid":null,"sessionId":"e","message":{"role":"user","content":"check the other branch"}}),
        ],
    );
    repo.git(&["checkout", "talk"]).unwrap();
    claude.push(json!({"type":"user","uuid":"u20","parentUuid":"u12","sessionId":"s","message":{"role":"user","content":"merged the other branch"}}));
    let turn = snapshot("talk", "claude-code", 'c', &claude);
    let merged = git(
        repo.root(),
        &[
            "commit-tree",
            &format!("{turn}^{{tree}}"),
            "-p",
            &next,
            "-p",
            &aside,
            "-m",
            "merge aside",
        ],
    );
    repo.git(&["update-ref", "refs/heads/talk", &merged])
        .unwrap();
    repo.git(&["checkout", "main"]).unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    let merged_tip = git(&remote, &["rev-parse", "refs/heads/talk"]);
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{merged_tip}^1")]),
        tip
    );
    let (after_merge, _) = storage::materialize_pair_at(&remote, &merged_tip).unwrap();
    for line in extended.lines() {
        assert!(
            after_merge.lines().any(|public| public == line),
            "{line} moved: {after_merge}"
        );
    }

    // A file a person's history added is published as Git publishes it, a value the privacy rules
    // know and a text file too large to check included, while a conversation record committed
    // beside it still goes out with that value replaced.
    let oversized = agit::domain::privacy_publication::MAX_INPUT_BYTES + 1;
    let files: [(&str, &str, Vec<u8>); 3] = [
        (
            "notes",
            "notes.txt",
            format!("ask {REGISTERED} first\n").into_bytes(),
        ),
        (
            "big",
            "big.txt",
            "line\n".repeat(oversized / 5 + 1).into_bytes(),
        ),
        ("image", "image.bin", vec![0; oversized]),
    ];
    for (branch, name, content) in &files {
        repo.git(&["checkout", "-q", "main"]).unwrap();
        if *branch == "notes" {
            snapshot(
                branch,
                "claude-code",
                'f',
                &[
                    json!({"type":"user","uuid":"n1","parentUuid":null,"sessionId":"f","message":{"role":"user","content":format!("note {REGISTERED} down")}}),
                ],
            );
        } else {
            repo.git(&["checkout", "-q", "-b", branch]).unwrap();
        }
        fs::write(repo.root().join(name), content).unwrap();
        repo.add_all().unwrap();
        repo.commit(branch).unwrap();
        assert_success(&run(&["--yes", "push", &format!("alice/app@{branch}")]));
        let path = format!("refs/heads/{branch}:{name}");
        assert_eq!(
            git(&remote, &["rev-parse", &path]),
            git(repo.root(), &["rev-parse", &format!("HEAD:{name}")]),
            "{name} went out changed"
        );
    }
    repo.git(&["checkout", "-q", "main"]).unwrap();
    let published = git(&remote, &["rev-parse", "refs/heads/notes"]);
    let (log, _) = storage::materialize_pair_at(&remote, &published).unwrap();
    assert!(log.contains("note ") && !log.contains(REGISTERED), "{log}");

    // A session branch is published under its name as it is, though the name holds a value the
    // privacy rules know and the session's first message holds the same value.
    let named = format!("ship-{REGISTERED}");
    snapshot(
        &named,
        "claude-code",
        'a',
        &[
            json!({"type":"user","uuid":"g1","parentUuid":null,"sessionId":"g","message":{"role":"user","content":format!("ship {REGISTERED} now")}}),
        ],
    );
    repo.git(&["checkout", "-q", "main"]).unwrap();
    assert_success(&run(&["--yes", "push", &format!("alice/app@{named}")]));
    git(
        &remote,
        &["rev-parse", "--verify", &format!("refs/heads/{named}")],
    );

    // What a push publishes carries the pushing user's home as `~`: in a record's directory, a
    // tool's input, a tool's output that quotes it as JSON does, the agent's words, the published
    // metadata and the commit message. The local snapshot keeps them as captured. A push that
    // rewrote only the directory fields, or one spelling, leaves the home in the tool output; one
    // that rewrote the local repository moves its commit.
    let user_home = temp.path().to_string_lossy().into_owned();
    let escaped = user_home.replace('\\', "\\\\");
    // The home as the file system resolves it, a second spelling where a parent is a link
    // (macOS's `/var`), written as Git and tools write it on Windows.
    let canonical = temp.path().canonicalize().unwrap();
    let canonical = canonical.to_string_lossy();
    let canonical = canonical
        .strip_prefix(r"\\?\")
        .unwrap_or(&canonical)
        .to_owned();
    let project = format!("{user_home}/proj");
    let mut session = meta::Meta::new(
        format!("agit-{}", "b".repeat(40)),
        "claude-code".into(),
        project.clone(),
    );
    session.title = Some(format!("Config under {project}"));
    let records = [
        json!({"type":"user","uuid":"h1","parentUuid":null,"sessionId":"h","cwd":project,"message":{"role":"user","content":"read the config"}}),
        json!({"type":"assistant","uuid":"h2","parentUuid":"h1","sessionId":"h","cwd":project,"message":{"role":"assistant","content":[
            {"type":"text","text":format!("Reading {project}/config.toml.")},
            {"type":"tool_use","id":"toolu_h","name":"Read","input":{"file_path":format!("{project}/config.toml")}}]}}),
        json!({"type":"user","uuid":"h3","parentUuid":"h2","sessionId":"h","cwd":project,"message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_h","content":format!("{{\"root\":\"{escaped}\",\"log\":\"{canonical}/proj/log\"}}")}]}}),
    ];
    let text: String = records.iter().map(|record| format!("{record}\n")).collect();
    let log = transcript::wrap_lines(&text, "claude-code", &session.session);
    repo.git(&["checkout", "-q", "-B", "home"]).unwrap();
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    repo.add_all().unwrap();
    repo.commit(&format!("read {project}/config.toml")).unwrap();
    let local = git(repo.root(), &["rev-parse", "HEAD"]);
    repo.git(&["checkout", "-q", "main"]).unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@home"]));
    assert_eq!(
        git(repo.root(), &["rev-parse", "refs/heads/home"]),
        local,
        "the local snapshot keeps the home as captured"
    );
    let published = git(&remote, &["rev-parse", "refs/heads/home"]);
    let (log, view) = storage::materialize_pair_at(&remote, &published).unwrap();
    let metadata = git(
        &remote,
        &[
            "cat-file",
            "blob",
            &format!("{published}:session/meta.json"),
        ],
    );
    let message = git(&remote, &["log", "-1", "--format=%B", &published]);
    for (what, text) in [
        ("LOG", &log),
        ("VIEW", &view),
        ("meta.json", &metadata),
        ("commit message", &message),
    ] {
        for home in [&user_home, &escaped, &canonical] {
            assert!(
                !text.contains(home.as_str()),
                "{what} holds the home: {text}"
            );
        }
        assert!(
            text.contains("~/proj"),
            "{what} names the project from ~: {text}"
        );
    }
    for expected in [
        "Reading ~/proj/config.toml.",
        "\"file_path\":\"~/proj/config.toml\"",
        "~/proj/log",
    ] {
        assert!(log.contains(expected), "{expected} in {log}");
    }
}

/// A conversation whose first message quotes a placeholder this computer never made publishes,
/// and so does one quoting it in a later record, a tool result here: the placeholder is text the
/// person saw. A push that refused every placeholder it could not restore would keep such a
/// conversation on this computer for good.
#[test]
fn a_first_message_quoting_a_placeholder_made_elsewhere_publishes() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    let elsewhere =
        agit::domain::privacy::detector::placeholder::typed_token("secret", "aws-access-token")
            .unwrap();
    repo.git(&["checkout", "-B", "talk"]).unwrap();
    let session = meta::Meta::new(
        format!("agit-{}", "c".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let records = [
        json!({"type":"user","uuid":"u1","parentUuid":null,"sessionId":"s","message":{"role":"user","content":format!("why does the log show {elsewhere}?")}}),
        json!({"type":"assistant","uuid":"u2","parentUuid":"u1","sessionId":"s","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"/work/ci.log"}}]}}),
        json!({"type":"user","uuid":"u3","parentUuid":"u2","sessionId":"s","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":format!("deploy key {elsewhere}")}]}}),
        json!({"type":"assistant","uuid":"u4","parentUuid":"u3","sessionId":"s","message":{"role":"assistant","content":[{"type":"text","text":"It is a placeholder."}]}}),
    ];
    let text: String = records.iter().map(|record| format!("{record}\n")).collect();
    let log = transcript::wrap_lines(&text, "claude-code", &session.session);
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    repo.add_all().unwrap();
    repo.commit("talk").unwrap();
    repo.git(&["checkout", "main"]).unwrap();

    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    let tip = git(&remote, &["rev-parse", "refs/heads/talk"]);
    let (published, _) = storage::materialize_pair_at(&remote, &tip).unwrap();
    assert_eq!(
        published.matches(elsewhere.as_str()).count(),
        2,
        "{published}"
    );
}

/// An automatic upload the privacy check holds back sends nothing, and `agit status` says so: the
/// target, the reason, and, for a reason waiting does not end, the step that ends it. The note
/// stays until the Hub acknowledges that target. Here the device cannot read its older secret
/// list whole, so a value it blocks could pass. An upload that failed only in its own stderr would
/// stop a session's uploads with nobody told; one whose note outlived the landing push would
/// report a wait that is over, and one whose note any successful command cleared would hide the
/// wait after a preview, which sends nothing.
#[test]
fn an_upload_the_privacy_check_holds_back_shows_in_status_until_it_lands() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    repo.git(&["config", "agit.autoPush", "true"]).unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    repo.git(&["checkout", "-B", "talk"]).unwrap();
    let session = meta::Meta::new(
        format!("agit-{}", "c".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let log = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","uuid":"u1","parentUuid":null,"sessionId":"s","message":{"role":"user","content":"fix the failing test"}})
        ),
        "claude-code",
        &session.session,
    );
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    repo.add_all().unwrap();
    repo.commit("talk").unwrap();
    let posts = hub.posts.load(Ordering::Acquire);

    let vault = home.join("secret-filter/vault.json");
    fs::create_dir_all(vault.parent().unwrap()).unwrap();
    fs::write(&vault, "not a vault").unwrap();
    let held = run(&["__push-automatic", "alice/app@talk"]);
    assert_eq!(held.status.code(), Some(7), "{held:?}");
    assert_eq!(hub.posts.load(Ordering::Acquire), posts);
    assert!(
        git_command(&remote)
            .arg("-C")
            .arg(&remote)
            .args(["rev-parse", "--verify", "--quiet", "refs/heads/talk"])
            .output()
            .unwrap()
            .stdout
            .is_empty()
    );
    let status = run(&["status"]);
    let told = format!(
        "{}{}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(
        told.contains("alice/app@talk: its upload waits for the privacy check (legacy_rules)")
            && told.contains("nothing was sent")
            && told.contains("older secret list cannot be read whole")
            && !told.contains("the next upload tries again"),
        "{told}"
    );
    let waits = |output: &Output| {
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["result"]["value"]
            ["upload_waits"]
            .clone()
    };
    let listed = waits(&run(&["status", "--json"]));
    assert_eq!(listed[0]["target"], "alice/app@talk", "{listed}");
    assert_eq!(listed[0]["reason"], "legacy_rules", "{listed}");

    fs::remove_file(&vault).unwrap();
    #[cfg(windows)]
    {
        use agit::domain::privacy::{keys, storage::private_directory};
        let owner = keys::owner(&hub.base, "account-1").unwrap();
        let account = keys::owner_directory(&home.join("privacy"), &owner);
        let directories = [account.join("keys"), account.join("dictionary")];
        let acl = |path: &Path, args: &[&str]| {
            assert_success(
                &Command::new("icacls")
                    .arg(path)
                    .args(args)
                    .output()
                    .unwrap(),
            );
        };
        for directory in &directories {
            private_directory(directory).unwrap();
        }
        acl(&account, &["/grant", "*S-1-1-0:(OI)(CI)(IO)R"]);
        for directory in &directories {
            acl(directory, &["/inheritance:e"]);
        }
        let diagnostic = run(&["secrets", "status"]);
        assert!(!diagnostic.status.success());
        let message = String::from_utf8_lossy(&diagnostic.stderr);
        for directory in &directories {
            assert!(message.contains(directory.to_str().unwrap()), "{message}");
        }
        for _ in 0..3 {
            let held = run(&["__push-automatic", "alice/app@talk"]);
            assert_eq!(held.status.code(), Some(7), "{held:?}");
            assert_eq!(
                waits(&run(&["status", "--json"]))[0]["reason"],
                "store_access"
            );
            assert_eq!(hub.posts.load(Ordering::Acquire), posts);
        }
        for directory in &directories {
            acl(directory, &["/inheritance:r"]);
        }
        acl(&account, &["/remove:g", "*S-1-1-0"]);
        assert_success(&run(&["secrets", "status"]));
    }
    // A preview sends nothing, so the wait stays.
    assert_success(&run(&["--yes", "push", "--dry-run", "alice/app@talk"]));
    assert_eq!(hub.posts.load(Ordering::Acquire), posts);
    #[cfg(not(windows))]
    assert_eq!(waits(&run(&["status", "--json"])), listed);
    assert_success(&run(&["__push-automatic", "alice/app@talk"]));
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/talk"]),
        git(repo.root(), &["rev-parse", "talk"])
    );
    assert_eq!(waits(&run(&["status", "--json"])), json!([]));
}

/// A milestone and a tag asked for while a turn is still running reach the Hub with that turn,
/// even when an earlier turn lands first: the milestone in the public commit's meta and message,
/// the tag on the public commit the turn was published as. With nothing new to save, a milestone
/// names the last saved turn as its own commit. A tag whose turn is in no part of an upload, or on
/// a published branch the push leaves out, is named with why, is never sent, and the push never
/// reads as up to date while it is missing; a tag the Hub already holds is not named, and one
/// added later to a published turn of the pushed branch goes on that turn's public commit. A
/// milestone asked for while the privacy check cannot run is reported as not recorded, never
/// dropped in silence, and lands when the same command runs again. Tag names are held to the
/// branch-name check and session tags take no message. After the push the local tag still names
/// the local commit, and `agit fetch` and `agit pull` take the Hub's tags around it. An
/// implementation that dropped a request made mid-turn, put it on the earlier turn, tagged the
/// local commit, refused the push over a rewritten tag, sent the tagged turn's branch for the
/// tag's sake, reported "already up to date", or fetched every tag (refusing to clobber the local
/// one) would each fail a step here.
#[test]
fn a_milestone_and_tag_reach_the_hub_with_their_turn() {
    const OPENING: &str = "11111111-0000-4000-8000-0000000000a1";
    const ASIDE: &str = "11111111-0000-4000-8000-0000000000a2";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    let codex_home = temp.path().join("codex");
    let work = temp.path().join("work");
    fs::create_dir_all(&work).unwrap();
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(&work)
            .env("AGIT_HOME", &home)
            .env("CODEX_HOME", &codex_home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    let sessions = codex_home.join("sessions/2026/11/05");
    fs::create_dir_all(&sessions).unwrap();
    let rollout = |id: &str| {
        let path = sessions.join(format!("rollout-2026-11-05T00-00-00-{id}.jsonl"));
        fs::write(
            &path,
            format!(
                "{}\n",
                json!({"type":"session_meta", "payload":{"id":id, "cwd":work, "timestamp":"2026-11-05T00:00:00Z"}})
            ),
        )
        .unwrap();
        path
    };
    let append = |path: &Path, records: &[serde_json::Value]| {
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        for record in records {
            writeln!(file, "{record}").unwrap();
        }
    };
    let prompt = |text: &str| json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text","text":text}]}});
    let reply = [
        json!({"type":"response_item", "payload":{"type":"message", "role":"assistant", "content":[{"type":"output_text","text":"The phase is complete."}]}}),
        json!({"type":"event_msg", "payload":{"type":"task_complete"}}),
    ];
    let source = rollout(OPENING);
    append(&source, &[prompt("Start the wiki check")]);
    append(&source, &reply);
    assert_success(&run(&[
        "import",
        OPENING,
        "--from",
        "codex",
        "--into",
        "alice/app@talk",
        "--independent",
    ]));
    let tip = || git(repo.root(), &["rev-parse", "refs/heads/talk"]);
    let opening = tip();

    // Asked for from inside the running turn, with an earlier turn still unsaved: the earlier
    // turn lands without it, and the request waits for the running one.
    append(&source, &[prompt("Collect the wiki pages")]);
    append(&source, &reply);
    append(&source, &[prompt("Verify the wiki against the release")]);
    let asked = run(&[
        "commit",
        "alice/app@talk",
        "--milestone",
        "Verified the wiki",
        "--tag",
        "ms-verified",
    ]);
    assert_success(&asked);
    assert!(
        String::from_utf8_lossy(&asked.stdout).contains("goes on it when it is saved"),
        "{asked:?}"
    );
    let collected = tip();
    assert_ne!(collected, opening);
    assert!(!git(repo.root(), &["log", "-1", "--format=%B", &collected]).contains("milestone:"));
    assert!(!repo.has_tag("ms-verified"));
    append(&source, &reply);
    assert_success(&run(&["commit", "alice/app@talk"]));
    let verified = tip();
    assert_ne!(verified, collected);
    assert!(
        git(repo.root(), &["log", "-1", "--format=%B", &verified])
            .contains("milestone: Verified the wiki")
    );
    assert_eq!(
        git(repo.root(), &["rev-parse", "ms-verified^{commit}"]),
        verified
    );

    // A tag name the person typed is taken as it is, one the privacy check would change
    // included; a message on a session tag is still refused before anything lands.
    const KEY_SHAPED: &str = "fix-ghp_R7kQ2mXv9LpZ4tNc8WjF3bHy6sVd1aGe5uKr";
    append(&source, &[prompt("One more check")]);
    append(&source, &reply);
    assert_success(&run(&["commit", "alice/app@talk", "--tag", KEY_SHAPED]));
    let checked = tip();
    assert_ne!(checked, verified);
    assert_eq!(
        git(
            repo.root(),
            &["rev-parse", &format!("{KEY_SHAPED}^{{commit}}")]
        ),
        checked
    );
    let annotated = run(&["tag", "-m", "Reviewed", "ms-noted", "alice/app@talk"]);
    assert!(!annotated.status.success(), "{annotated:?}");
    assert!(!repo.has_tag("ms-noted"));

    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    // Published under the name as it was typed.
    git(
        &remote,
        &["rev-parse", "--verify", &format!("refs/tags/{KEY_SHAPED}")],
    );
    let published = git(&remote, &["rev-parse", "refs/tags/ms-verified"]);
    assert_ne!(
        published, verified,
        "the tag names the turn's public commit"
    );
    git(
        &remote,
        &["merge-base", "--is-ancestor", &published, "refs/heads/talk"],
    );
    let public_meta: serde_json::Value = serde_json::from_str(&git(
        &remote,
        &["show", "refs/tags/ms-verified:session/meta.json"],
    ))
    .unwrap();
    assert_eq!(public_meta["milestone"], "Verified the wiki");
    assert_eq!(public_meta["turn"], 3);
    // The local tag keeps naming the turn's local commit, the Hub's its published copy, and
    // fetching the Hub's tags leaves the local one as it is instead of failing on it.
    for command in [&["fetch", "alice/app"][..], &["pull", "alice/app@main"][..]] {
        assert_success(&run(command));
        assert_eq!(
            git(repo.root(), &["rev-parse", "refs/tags/ms-verified"]),
            verified
        );
    }
    assert!(
        git(&remote, &["log", "-1", "--format=%B", &published])
            .contains("milestone: Verified the wiki")
    );

    // Nothing new to save: the milestone names the last saved turn as its own commit.
    let before = tip();
    assert_success(&run(&[
        "commit",
        "alice/app@talk",
        "--milestone",
        "Reviewed the release notes",
        "--tag",
        "ms-reviewed",
    ]));
    assert_ne!(tip(), before);
    assert_eq!(
        git(repo.root(), &["rev-parse", "ms-reviewed^{commit}"]),
        tip()
    );
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    let named = git(&remote, &["rev-parse", "refs/heads/talk"]);
    assert_eq!(git(&remote, &["rev-parse", "refs/tags/ms-reviewed"]), named);
    assert!(
        git(&remote, &["log", "-1", "--format=%B", &named])
            .contains("milestone: Reviewed the release notes")
    );

    // A tag on a turn whose branch is in no part of this upload stays here, named each time.
    let aside = rollout(ASIDE);
    append(&aside, &[prompt("Draft the aside")]);
    append(&aside, &reply);
    assert_success(&run(&[
        "import",
        ASIDE,
        "--from",
        "codex",
        "--into",
        "alice/app@aside",
        "--independent",
    ]));
    assert_success(&run(&["tag", "ms-aside", "alice/app@aside"]));
    let refs_before = git(
        &remote,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    for _ in 0..2 {
        let pushed = run(&["--yes", "push", "alice/app@talk"]);
        assert_success(&pushed);
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&pushed.stdout),
            String::from_utf8_lossy(&pushed.stderr)
        );
        assert!(said.contains("tag ms-aside is not uploaded"), "{said}");
        // Tags the Hub already holds on their public commits are not named.
        assert!(!said.contains("tag ms-verified"), "{said}");
        assert!(!said.contains("tag ms-reviewed"), "{said}");
        assert!(!said.contains("already up to date"), "{said}");
        assert_eq!(
            git(
                &remote,
                &["for-each-ref", "--format=%(refname) %(objectname)"]
            ),
            refs_before
        );
    }

    // A tag added later to a published turn of the branch being pushed goes on its public commit.
    assert_success(&run(&["tag", "ms-talk-late", "alice/app@talk"]));
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    assert_eq!(
        git(&remote, &["rev-parse", "refs/tags/ms-talk-late"]),
        git(&remote, &["rev-parse", "refs/heads/talk"])
    );

    // Once that branch is published, a tag added to its turn rides only with that branch: a push
    // of another branch names it instead of reading as up to date.
    assert_success(&run(&["--yes", "push", "alice/app@aside"]));
    git(&remote, &["rev-parse", "refs/tags/ms-aside"]);
    assert_success(&run(&["tag", "ms-aside-late", "alice/app@aside"]));
    let pushed = run(&["--yes", "push", "alice/app@talk"]);
    assert_success(&pushed);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&pushed.stdout),
        String::from_utf8_lossy(&pushed.stderr)
    );
    assert!(
        said.contains(
            "tag ms-aside-late is not uploaded: its turn is on a branch this push doesn't include"
        ),
        "{said}"
    );
    assert!(!said.contains("already up to date"), "{said}");
    for published in ["ms-verified", "ms-aside", "ms-talk-late"] {
        assert!(!said.contains(&format!("tag {published} ")), "{said}");
    }
    assert!(!git(&remote, &["tag", "--list", "ms-aside-late"]).contains("ms-aside-late"));
    assert_success(&run(&["--yes", "push", "alice/app@aside"]));
    assert_eq!(
        git(&remote, &["rev-parse", "refs/tags/ms-aside-late"]),
        git(&remote, &["rev-parse", "refs/tags/ms-aside"])
    );

    // Pushed again with nothing new, the branch is named as the session it is: its first turn and
    // when its last turn was. The JSON a script reads carries none of the prompt's words.
    let first = git(
        repo.root(),
        &[
            "log",
            "--first-parent",
            "--reverse",
            "--format=%s",
            "refs/heads/aside",
            "--",
            "LOG",
        ],
    )
    .lines()
    .find(|subject| !subject.starts_with("agit: "))
    .unwrap()
    .to_owned();
    let again = run(&["--yes", "push", "alice/app@aside"]);
    assert_success(&again);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&again.stdout),
        String::from_utf8_lossy(&again.stderr)
    );
    assert!(
        said.contains(&format!(
            "Nothing new to upload: aside is on the Hub as the session \"{first}\" (last turn today "
        )),
        "{said}"
    );
    assert!(!said.contains("already up to date"), "{said}");
    let scripted = run(&["--json", "--yes", "push", "alice/app@aside"]);
    assert_success(&scripted);
    let json = String::from_utf8_lossy(&scripted.stdout);
    assert!(
        json.contains("Nothing new to upload: aside is on the Hub (last turn today "),
        "{json}"
    );
    assert!(!json.contains(&first), "{json}");

    // A settlement that lands no turn because the privacy check cannot run says the milestone
    // was not recorded rather than losing it, and the same command lands it once the check runs.
    // A plain file where the privacy directory belongs keeps the worker from processing anything.
    let privacy = home.join("privacy");
    let set_aside = home.join("privacy.aside");
    let existed = privacy.exists();
    if existed {
        fs::rename(&privacy, &set_aside).unwrap();
    }
    fs::write(&privacy, "not a directory").unwrap();
    append(&source, &[prompt("Check the release notes once more")]);
    append(&source, &reply);
    let before = tip();
    let blocked = run(&["commit", "alice/app@talk", "--milestone", "Checked twice"]);
    fs::remove_file(&privacy).unwrap();
    if existed {
        fs::rename(&set_aside, &privacy).unwrap();
    }
    assert!(!blocked.status.success(), "{blocked:?}");
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("the milestone was not recorded"),
        "{blocked:?}"
    );
    assert_eq!(tip(), before);
    assert_success(&run(&[
        "commit",
        "alice/app@talk",
        "--milestone",
        "Checked twice",
    ]));
    assert_ne!(tip(), before);
    assert!(
        git(repo.root(), &["log", "-1", "--format=%B", &tip()])
            .contains("milestone: Checked twice")
    );
}

/// A second computer's first save into a repository the Hub already has starts its `main` at the
/// Hub's `main`. A `main` made there as a root of its own shares no history with the Hub's: the
/// repository's `main` reads as diverged on that computer from then on, and its push is refused.
#[test]
fn a_first_save_into_a_repository_on_the_hub_starts_from_its_main() {
    const OPENING: &str = "11111111-0000-4000-8000-0000000000b1";
    let temp = tempfile::tempdir().unwrap();
    let desktop = temp.path().join("desktop");
    let laptop = temp.path().join("laptop");
    let tablet = temp.path().join("tablet");
    let codex_home = temp.path().join("codex");
    let work = temp.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    for home in [&desktop, &laptop, &tablet] {
        startup_cache::seed(home);
        save_at(
            &home
                .join("credentials")
                .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
            &HubCredential {
                account_id: Some("account-1".into()),
                username: "alice".into(),
                email: None,
                hub: Some(hub.base.clone()),
                access_token: "synthetic-access".into(),
                refresh_token: "synthetic-refresh".into(),
                access_expires_at: "2099-01-01T00:00:00Z".into(),
                refresh_expires_at: "2099-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
    }
    let command_in = |home: &Path, args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(&work)
            .env("AGIT_HOME", home)
            .env("CODEX_HOME", &codex_home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args);
        command
    };
    let run_in = |home: &Path, args: &[&str]| command_in(home, args).output().unwrap();
    let repo = Repo::init(&desktop.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run_in(&desktop, &["--yes", "push", "alice/app@main"]));
    let hub_main = git(&remote, &["rev-parse", "refs/heads/main"]);

    // The laptop has no checkout of alice/app; its first save creates one.
    let sessions = codex_home.join("sessions/2026/11/07");
    fs::create_dir_all(&sessions).unwrap();
    fs::write(
        sessions.join(format!("rollout-2026-11-07T00-00-00-{OPENING}.jsonl")),
        [
            json!({"type":"session_meta", "payload":{"id":OPENING, "cwd":work, "timestamp":"2026-11-07T00:00:00Z"}}),
            json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text","text":"Check the shared file"}]}}),
            json!({"type":"response_item", "payload":{"type":"message", "role":"assistant", "content":[{"type":"output_text","text":"It is there."}]}}),
            json!({"type":"event_msg", "payload":{"type":"task_complete"}}),
        ]
        .iter()
        .map(|record| format!("{record}\n"))
        .collect::<String>(),
    )
    .unwrap();
    let import = [
        "import",
        OPENING,
        "--from",
        "codex",
        "--into",
        "alice/app@talk",
        "--independent",
    ];

    // A save made in the background, as a folder's capture is, asks the Hub nothing for a
    // destination whose automatic upload is off on this computer, and starts its own main.
    assert_success(&run_in(
        &tablet,
        &["config", "--repo", "alice/app", "push.auto", "false"],
    ));
    let captured = command_in(&tablet, &import)
        .env("AGIT_AUTO_PUSH", "1")
        .output()
        .unwrap();
    assert_success(&captured);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&captured.stdout),
        String::from_utf8_lossy(&captured.stderr)
    );
    assert!(!said.contains("started from"), "{said}");
    assert!(!said.contains("couldn't"), "{said}");
    assert_ne!(
        git(
            &tablet.join("repos/alice/app"),
            &["rev-parse", "refs/heads/main"]
        ),
        hub_main
    );

    let runtime_command = |args: &[&str]| {
        let mut command = command_in(&laptop, args);
        desktop_settings(&mut command, &hub.base);
        command
    };
    let imported = runtime_command(&import).output().unwrap();
    assert_success(&imported);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&imported.stdout),
        String::from_utf8_lossy(&imported.stderr)
    );
    assert!(
        said.contains("started from alice/app's main on the Hub"),
        "{said}"
    );
    assert!(!said.contains("couldn't"), "{said}");
    let laptop_repo = laptop.join("repos/alice/app");
    let saved = storage::materialize_at(&laptop_repo, "refs/heads/talk", meta::LOG_FILE).unwrap();
    assert!(saved.contains("Check the shared file"));
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
    ] {
        let refused = runtime_command(&["--yes", "push", "alice/app@talk"])
            .env(key, "fixture-route")
            .output()
            .unwrap();
        assert!(!refused.status.success());
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains(key),
            "{refused:?}"
        );
    }
    assert_eq!(git(&remote, &["for-each-ref", "refs/heads/talk"]), "");
    assert_eq!(
        git(&laptop_repo, &["rev-parse", "refs/heads/main"]),
        hub_main
    );
    assert_eq!(
        fs::read_to_string(laptop_repo.join("README.md")).unwrap(),
        "Shared file"
    );
    git(
        &laptop_repo,
        &["merge-base", "--is-ancestor", &hub_main, "refs/heads/talk"],
    );

    // The laptop's main is the Hub's, so its push finds nothing to send, and its session goes up
    // on top of it.
    git(
        &laptop_repo,
        &["config", "http.userAgent", TRANSPORT_USER_AGENT],
    );
    let pushed = run_in(&laptop, &["--yes", "push", "alice/app@main"]);
    assert_success(&pushed);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&pushed.stdout),
        String::from_utf8_lossy(&pushed.stderr)
    );
    assert!(said.contains("main is on the Hub"), "{said}");
    let uploaded = runtime_command(&["--yes", "push", "alice/app@talk"])
        .output()
        .unwrap();
    assert_success(&uploaded);
    let received: meta::Meta = serde_json::from_str(&git(
        &remote,
        &["show", &format!("refs/heads/talk:{}", meta::FILE)],
    ))
    .unwrap();
    assert!(meta::is_bare_id(&received.session));
    let published = storage::materialize_at(&remote, "refs/heads/talk", meta::LOG_FILE).unwrap();
    assert!(published.contains("It is there."));
    assert!(published.contains(&received.session));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), hub_main);
    git(
        &remote,
        &["merge-base", "--is-ancestor", &hub_main, "refs/heads/talk"],
    );
}

/// A `main` a computer started on its own, when its first save couldn't use the Hub's, shares no
/// history with the Hub's `main`, so its push is refused as diverged. `agit pull` merges the two:
/// the scaffold it didn't change follows the Hub's, and the files the person added at its start are
/// carried in, each named with who reads the repository; one the Hub holds otherwise stops the
/// pull as any file conflict does. They were confirmed when agit couldn't say who reads it, so the
/// merge doesn't upload them by itself even with automatic upload on, whether it lands in the pull
/// or after the person's choice: the person's own push does. A pull that treated the start as any
/// other line stops at "no common ancestor"; one that uploaded the merge by itself publishes the
/// files unannounced.
#[test]
fn a_pull_brings_the_hubs_main_into_a_main_started_here() {
    const OPENING: &str = "11111111-0000-4000-8000-0000000000b2";
    let temp = tempfile::tempdir().unwrap();
    let desktop = temp.path().join("desktop");
    let phone = temp.path().join("phone");
    let tablet = temp.path().join("tablet");
    let codex_home = temp.path().join("codex");
    let work = temp.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    for home in [&desktop, &phone, &tablet] {
        startup_cache::seed(home);
        save_at(
            &home
                .join("credentials")
                .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
            &HubCredential {
                account_id: Some("account-1".into()),
                username: "alice".into(),
                email: None,
                hub: Some(hub.base.clone()),
                access_token: "synthetic-access".into(),
                refresh_token: "synthetic-refresh".into(),
                access_expires_at: "2099-01-01T00:00:00Z".into(),
                refresh_expires_at: "2099-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
    }
    let command_in = |home: &Path, args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(&work)
            .env("AGIT_HOME", home)
            .env("CODEX_HOME", &codex_home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args);
        command
    };
    let run_in = |home: &Path, args: &[&str]| command_in(home, args).output().unwrap();
    let said = |output: &Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let repo = Repo::init(&desktop.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    fs::create_dir_all(repo.root().join("memory")).unwrap();
    fs::write(repo.root().join("memory/team.md"), "A team fact\n").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run_in(&desktop, &["--yes", "push", "alice/app@main"]));
    let hub_main = git(&remote, &["rev-parse", "refs/heads/main"]);

    // Each computer's first save asks the Hub nothing, as a background save with automatic upload
    // off doesn't, so it starts a main of its own. That start carries what the person confirmed
    // from their folder; a start made at a terminal takes it item by item, these are made by hand.
    let sessions = codex_home.join("sessions/2026/11/07");
    fs::create_dir_all(&sessions).unwrap();
    fs::write(
        sessions.join(format!("rollout-2026-11-07T00-00-00-{OPENING}.jsonl")),
        [
            json!({"type":"session_meta", "payload":{"id":OPENING, "cwd":work, "timestamp":"2026-11-07T00:00:00Z"}}),
            json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text","text":"Note what I know"}]}}),
            json!({"type":"response_item", "payload":{"type":"message", "role":"assistant", "content":[{"type":"output_text","text":"Noted."}]}}),
            json!({"type":"event_msg", "payload":{"type":"task_complete"}}),
        ]
        .iter()
        .map(|record| format!("{record}\n"))
        .collect::<String>(),
    )
    .unwrap();
    let start_alone = |home: &Path, seeded: &[(&str, &str)]| {
        assert_success(&run_in(
            home,
            &["config", "--repo", "alice/app", "push.auto", "false"],
        ));
        let captured = command_in(
            home,
            &[
                "import",
                OPENING,
                "--from",
                "codex",
                "--into",
                "alice/app@talk",
                "--independent",
            ],
        )
        .env("AGIT_AUTO_PUSH", "1")
        .output()
        .unwrap();
        assert_success(&captured);
        let checkout = home.join("repos/alice/app");
        git(
            &checkout,
            &["config", "http.userAgent", TRANSPORT_USER_AGENT],
        );
        let alone = git(&checkout, &["rev-parse", "refs/heads/main"]);
        assert_eq!(
            git(&checkout, &["log", "-1", "--format=%s", &alone]),
            "agit: init (main file line)"
        );
        let seeding = home.join("seeding");
        git(
            &checkout,
            &[
                "worktree",
                "add",
                "--detach",
                seeding.to_str().unwrap(),
                &alone,
            ],
        );
        for (path, text) in seeded {
            fs::write(seeding.join(path), text).unwrap();
            git(&seeding, &["add", path]);
        }
        git(&seeding, &["commit", "-q", "--amend", "--no-edit"]);
        let started = git(&seeding, &["rev-parse", "HEAD"]);
        git(
            &checkout,
            &["update-ref", "refs/heads/main", &started, &alone],
        );
        git(
            &checkout,
            &["worktree", "remove", "--force", seeding.to_str().unwrap()],
        );
        let listing = git(&checkout, &["worktree", "list", "--porcelain"]);
        for entry in listing.split("\n\n") {
            if entry.lines().any(|line| line == "branch refs/heads/main") {
                let path = entry
                    .lines()
                    .next()
                    .unwrap()
                    .trim_start_matches("worktree ");
                git(
                    Path::new(path),
                    &["reset", "-q", "--hard", "refs/heads/main"],
                );
            }
        }
        // Its push is refused as diverged, and names the pull.
        let refused = run_in(home, &["--yes", "push", "alice/app@main"]);
        assert!(!refused.status.success(), "{}", said(&refused));
        assert!(
            said(&refused).contains("`agit pull alice/app@main`"),
            "{}",
            said(&refused)
        );
        assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), hub_main);
        // Automatic upload is on for the pull, and still nothing reaches the Hub.
        assert_success(&run_in(
            home,
            &["config", "--repo", "alice/app", "push.auto", "true"],
        ));
        (checkout, started)
    };
    let carried = |paths: &[&str]| {
        format!(
            "this computer's main was started here and shares no history with alice/app's main; these files you added at its start are merged in (private: only you and people you add can read it):\n{}",
            paths
                .iter()
                .map(|path| format!("    {path}\n"))
                .collect::<String>()
        )
    };

    // The phone's start has its own version of a file the Hub's main holds: the pull stops at it
    // as any file pull does, and the person's choice lands the merge, which uploads nothing.
    let (phone_repo, _) = start_alone(
        &phone,
        &[
            ("CLAUDE.md", "My own notes\n"),
            ("memory/team.md", "My version of the fact\n"),
        ],
    );
    let stopped = run_in(&phone, &["pull", "alice/app@main"]);
    assert!(!stopped.status.success(), "{}", said(&stopped));
    let stopped = said(&stopped);
    assert!(
        stopped.contains(&carried(&["CLAUDE.md", "memory/team.md"])),
        "{stopped}"
    );
    assert!(stopped.contains("file changes conflict"), "{stopped}");
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), hub_main);
    let landed = run_in(
        &phone,
        &[
            "merge",
            "--into",
            "alice/app@main",
            "--continue",
            "--take-theirs",
            "memory/team.md",
        ],
    );
    assert_success(&landed);
    let landed = said(&landed);
    assert!(
        landed.contains("`agit push alice/app@main` publishes them."),
        "{landed}"
    );
    assert!(!landed.contains("automatically pushed"), "{landed}");
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), hub_main);
    let phone_main = git(&phone_repo, &["rev-parse", "refs/heads/main"]);
    let file = |checkout: &Path, commit: &str, path: &str| {
        git(checkout, &["show", &format!("{commit}:{path}")])
    };
    assert_eq!(
        file(&phone_repo, &phone_main, "memory/team.md"),
        "A team fact"
    );
    assert_eq!(file(&phone_repo, &phone_main, "CLAUDE.md"), "My own notes");

    // The tablet's start adds only files the Hub doesn't hold: the pull merges them in at once.
    let (tablet_repo, started) = start_alone(
        &tablet,
        &[
            ("CLAUDE.md", "My own notes\n"),
            ("memory/mine.md", "A fact of mine\n"),
        ],
    );
    let pulled = run_in(&tablet, &["pull", "alice/app@main"]);
    assert_success(&pulled);
    let pulled = said(&pulled);
    assert!(
        pulled.contains(&carried(&["CLAUDE.md", "memory/mine.md"])),
        "{pulled}"
    );
    assert!(
        pulled.contains("`agit push alice/app@main` publishes them."),
        "{pulled}"
    );
    assert!(!pulled.contains("automatically pushed"), "{pulled}");
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), hub_main);
    let merged = git(&tablet_repo, &["rev-parse", "refs/heads/main"]);
    assert_eq!(
        git(&tablet_repo, &["rev-list", "--parents", "-n", "1", &merged]),
        format!("{merged} {started} {hub_main}")
    );
    assert_eq!(file(&tablet_repo, &merged, "README.md"), "Shared file");
    assert_eq!(file(&tablet_repo, &merged, "memory/team.md"), "A team fact");
    assert_eq!(file(&tablet_repo, &merged, "CLAUDE.md"), "My own notes");
    assert_eq!(
        file(&tablet_repo, &merged, "memory/mine.md"),
        "A fact of mine"
    );
    // The scaffold the tablet didn't change follows the Hub's main, which has none of it.
    let held = git(&tablet_repo, &["ls-tree", "-r", "--name-only", &merged]);
    for scaffold in ["AGENTS.md", "memory/.gitkeep", "skills/.gitkeep"] {
        assert!(!held.lines().any(|path| path == scaffold), "{held}");
    }

    // The person's push publishes it.
    assert_success(&run_in(&tablet, &["--yes", "push", "alice/app@main"]));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), merged);
}

/// A session whose new history is more than one publication to this Hub can carry is published in
/// parts within one push: each part declares no more new turns than the Hub admits per request,
/// the parts together declare every new turn once, and the branch reaches them all on the Hub.
/// A selected branch with no new history still delivers the tag it owes. A
/// push that sent the whole history at once exceeds the published limit in its one manifest; one
/// that stopped after the first part leaves the branch behind the session; one that skipped the
/// branches with no new history leaves their tags off the Hub. A part refused before it sends
/// anything names the parts already published, and a rerun continues after them; a message that
/// nothing was published sends the person looking for a push that did not happen. A later part,
/// which goes out under the first part's answer without its own summary, still says how many
/// records it adds with parts the privacy check left out; said only in a shown summary, a record
/// first carried by a later part would go up unsaid, and no later upload says it again.
/// Reading and planning between parts stays a visible phase; finishing the prior acknowledgement
/// must not leave the command without progress while it checks the Hub for the next part.
#[test]
fn a_session_longer_than_one_publication_is_published_in_parts() {
    use agit::domain::session_privacy::SessionPublicationManifest;
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    repo.git(&["checkout", "-b", "talk"]).unwrap();
    // main moves on without talk, and a tag on that commit is all main still owes the Hub.
    repo.git(&["checkout", "main"]).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file, revised").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line revised").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    let revised = git(repo.root(), &["rev-parse", "HEAD"]);
    git(repo.root(), &["tag", "reviewed-main", &revised]);
    repo.git(&["checkout", "talk"]).unwrap();
    let session = meta::Meta::new(
        format!("agit-{}", "c".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let turns: Vec<String> = (0..9)
        .map(|index| {
            let content = if index == 8 {
                "turn 8 [content omitted: too large for the privacy check]".to_owned()
            } else {
                format!("turn {index}")
            };
            let log = transcript::wrap_lines(
                &format!(
                    "{}\n",
                    json!({"type":"user","message":{"role":"user","content":content}})
                ),
                "claude-code",
                &session.session,
            );
            write_snapshot(repo.root(), &log, &log).unwrap();
            meta::write(repo.root(), &session).unwrap();
            repo.add_all().unwrap();
            repo.commit(&content).unwrap();
            git(repo.root(), &["rev-parse", "HEAD"])
        })
        .collect();

    hub.max_new_commits.store(4, Ordering::Release);
    let earlier = hub.previews.lock().unwrap().len();
    *hub.strategy_budget.lock().unwrap() = Some(1);
    let stopped = run(&["--yes", "push", "alice/app@talk"]);
    assert!(!stopped.status.success(), "{stopped:?}");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&stopped.stdout),
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(said.contains("in 3 parts"), "{stopped:?}");
    assert!(
        said.contains("1 of 3 parts are published; part 2 was not sent"),
        "{stopped:?}"
    );
    assert!(
        !said.contains("no branch or tag refs were published"),
        "{stopped:?}"
    );
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/talk"]), turns[3]);
    *hub.strategy_budget.lock().unwrap() = None;
    let pushed = run(&["--yes", "push", "alice/app@talk"]);
    assert_success(&pushed);
    let progress = String::from_utf8_lossy(&pushed.stderr);
    let refresh = "Checking the Hub before the next part";
    let refresh_start = progress.find(&format!("{refresh}…")).unwrap();
    let refresh_done = progress.find(&format!("{refresh} — done")).unwrap();
    let next_part = progress.find("Preparing part 2 of 2").unwrap();
    assert!(
        refresh_start < refresh_done && refresh_done < next_part,
        "{progress}"
    );
    assert!(
        format!(
            "{}{}",
            String::from_utf8_lossy(&pushed.stdout),
            String::from_utf8_lossy(&pushed.stderr)
        )
        .contains("in 2 parts"),
        "{pushed:?}"
    );
    assert!(
        String::from_utf8_lossy(&pushed.stdout)
            .contains("1 record in this upload has parts the privacy check left out"),
        "{pushed:?}"
    );
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/talk"]), turns[8]);
    let mut declared = std::collections::BTreeSet::new();
    let previews = hub.previews.lock().unwrap()[earlier..].to_vec();
    for preview in &previews {
        let manifest: SessionPublicationManifest =
            serde_json::from_value(preview["manifest"].clone()).unwrap();
        assert!(manifest.snapshots.len() <= 4, "{manifest:?}");
        declared.extend(
            manifest
                .snapshots
                .iter()
                .map(|snapshot| snapshot.commit().to_owned()),
        );
    }
    assert_eq!(declared, turns.iter().cloned().collect());
    assert!(git(&remote, &["for-each-ref", "refs/tags/agit-*"]).is_empty());
    for turn in &turns {
        git(&remote, &["merge-base", "--is-ancestor", turn, &turns[8]]);
    }
    assert_eq!(
        git(&remote, &["rev-parse", "refs/tags/reviewed-main"]),
        revised
    );
}

/// A session larger than one privacy envelope may hold, but within what capture records, makes its
/// first publication to a new branch: a read capped below what capture admits would refuse the
/// first publication of every session that grew past that cap while it was recorded, which is how
/// an old long conversation fails to catch up.
#[test]
fn a_session_larger_than_an_envelope_makes_its_first_publication() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [28; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    repo.git(&["checkout", "-b", "long-talk"]).unwrap();
    let session = meta::Meta::new(
        format!("agit-{}", "e".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    // Records of plain prose, each well under the privacy check's unit, together past one
    // envelope's input.
    let paragraph =
        "The build reads the manifest, resolves each dependency and writes the lockfile. "
            .repeat(10_000);
    let mut records =
        vec![json!({"type":"user","message":{"role":"user","content":"tidy the build"}})];
    while records
        .iter()
        .map(|record| record.to_string().len())
        .sum::<usize>()
        <= agit::domain::privacy_publication::MAX_INPUT_BYTES
    {
        records.push(
            json!({"type":"assistant","message":{"role":"assistant","content":[
                {"type":"text","text":paragraph},
            ]}}),
        );
    }
    let native: String = records.iter().map(|record| format!("{record}\n")).collect();
    let log = transcript::wrap_lines(&native, "claude-code", &session.session);
    assert!(log.len() > agit::domain::privacy_publication::MAX_INPUT_BYTES);
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    repo.add_all().unwrap();
    repo.commit("tidy the build").unwrap();
    let pushed = run(&["--yes", "push", "alice/app@long-talk"]);
    assert_success(&pushed);
    git(&remote, &["rev-parse", "refs/heads/long-talk"]);
}

/// Every part of a push in parts goes out under a confirmation that covers it. When the repository
/// turns public after a part lands, the parts not yet sent stay unsent, since the yes was given
/// for a private audience. Without a terminal, plain parts publish to a private repository on
/// their own, but a later part carrying an encrypted session stops before it is sent, as a single
/// publication carrying it is refused. A push that checked the destination only before the first
/// part sends the rest to the public audience; one that let the first part's unattended yes cover
/// every part publishes the encrypted session unasked.
#[test]
fn every_part_goes_out_under_a_confirmation_that_covers_it() {
    use agit::domain::session_privacy::{AccountIdentity, SessionPrivacy, SessionScheme};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    // Its encrypted turns were registered that way by a client from before encrypted publication
    // was retired.
    hub.legacy_encrypted
        .lock()
        .unwrap()
        .insert(format!("agit-{}", "a".repeat(40)));
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    repo.git(&["checkout", "-b", "talk"]).unwrap();
    let plain = meta::Meta::new(
        format!("agit-{}", "c".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let mut encrypted = meta::Meta::new(
        format!("agit-{}", "a".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    encrypted.session_privacy = Some(SessionPrivacy {
        scheme: SessionScheme::SessionOwnerV2,
        ..SessionPrivacy::new(Some(
            AccountIdentity::new(&hub.base, "session-owner").unwrap(),
        ))
        .unwrap()
    });
    encrypted.committer_account = Some(AccountIdentity::new(&hub.base, "account-1").unwrap());
    let turn = |session: &meta::Meta, content: &str| {
        let log = transcript::wrap_lines(
            &format!(
                "{}\n",
                json!({"type":"user","message":{"role":"user","content":content}})
            ),
            "claude-code",
            &session.session,
        );
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), session).unwrap();
        repo.add_all().unwrap();
        repo.commit(content).unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    let plain_turns: Vec<String> = (0..8)
        .map(|index| turn(&plain, &format!("plain turn {index}")))
        .collect();
    for index in 0..5 {
        turn(&encrypted, &format!("encrypted turn {index}"));
    }
    hub.max_new_commits.store(4, Ordering::Release);

    // A milestone in the first part makes its completed receive observable to the fixture.
    git(repo.root(), &["tag", "first-part", &plain_turns[3]]);
    *hub.publicize_when.lock().unwrap() = Some("refs/tags/first-part".to_owned());
    let moved = run(&["--yes", "push", "alice/app@talk"]);
    assert!(!moved.status.success(), "{moved:?}");
    assert!(
        String::from_utf8_lossy(&moved.stderr)
            .contains("the publication endpoint or audience changed during publication"),
        "{moved:?}"
    );
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/talk"]),
        plain_turns[3]
    );

    *hub.visibility.lock().unwrap() = "private";
    let unattended = run(&["push", "alice/app@talk"]);
    assert!(!unattended.status.success(), "{unattended:?}");
    assert!(
        String::from_utf8_lossy(&unattended.stderr).contains(
            "1 of 3 parts are published; part 2 carries encrypted sessions, which need a yes from the person"
        ),
        "{unattended:?}"
    );
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/talk"]),
        plain_turns[7]
    );
}

/// An encrypted session on a Hub that doesn't yet take the declaration that its carried turns were
/// proven isn't continued: encrypted publication is retired and that Hub would keep the session
/// encrypted, so the push says so and nothing is sent.
#[test]
fn an_encrypted_session_the_hub_keeps_encrypted_is_not_continued() {
    use agit::domain::session_privacy::{AccountIdentity, SessionPrivacy};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    hub.legacy_encrypted
        .lock()
        .unwrap()
        .insert(format!("agit-{}", "a".repeat(40)));
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    repo.git(&["checkout", "-b", "work"]).unwrap();
    let mut session = meta::Meta::new(
        format!("agit-{}", "a".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    session.session_privacy = Some(SessionPrivacy {
        scheme: agit::domain::session_privacy::SessionScheme::SessionOwnerV2,
        ..SessionPrivacy::new(Some(
            AccountIdentity::new(&hub.base, "session-owner").unwrap(),
        ))
        .unwrap()
    });
    session.committer_account = Some(AccountIdentity::new(&hub.base, "account-1").unwrap());
    let turn = |content: &str| {
        let log = transcript::wrap_lines(
            &format!(
                "{}\n",
                json!({"type":"user","message":{"role":"user","content":content}})
            ),
            "claude-code",
            &session.session,
        );
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), &session).unwrap();
        repo.add_all().unwrap();
        repo.commit(content).unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    for index in 0..3 {
        turn(&format!("turn {index}"));
    }
    assert_success(&run(&["--yes", "push", "alice/app@work"]));
    let published = git(&remote, &["rev-parse", "refs/heads/work"]);
    assert!(
        git(&remote, &["ls-tree", "-r", "--name-only", &published])
            .lines()
            .any(|path| path == "privacy/envelope.json"),
        "published encrypted"
    );

    // Its next turns would continue it as plain, which this Hub doesn't take yet: the push says
    // so, and nothing is sent.
    turn("turn 3");
    turn("turn 4");
    hub.undeclared.store(true, Ordering::Release);
    let refused = run(&["--yes", "push", "alice/app@work"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains(
            "this Hub doesn't yet accept a conversation that continues one published encrypted"
        ),
        "{refused:?}"
    );
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work"]), published);
}

/// Encrypted publication is retired: a session an older client published encrypted continues as
/// plain at the next push, and its turns already out keep the projection their readers were shown.
/// The push that switches it says so once. Nothing it or a later push sends carries an envelope, or
/// a value the encrypted projection had hidden, though plain capture would leave that value alone
/// in a new turn; someone the owner gave access to the originals, who resumes the session from them
/// on their own computer and publishes, sends none either. A client that published the session's
/// local records as they are would show readers what they were never shown; one that kept the
/// session encrypted would keep uploading the originals.
#[test]
fn an_encrypted_session_continues_as_plain_and_keeps_its_published_turns() {
    use agit::domain::session_privacy::{
        AccountIdentity, PublishedSnapshot, SessionPrivacy, SessionPublicationManifest,
    };
    const CANARY: &str = "canary-k7q2";
    // A value the encrypted projection published as it was, registered only later.
    const LATER: &str = "larkspur-overture-1931";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    hub.legacy_encrypted
        .lock()
        .unwrap()
        .insert(format!("agit-{}", "a".repeat(40)));
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run_with = |args: &[&str], selected_home: &Path, vars: &[(&str, &Path)]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", selected_home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .envs(vars.iter().copied())
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let run_home = |args: &[&str], selected_home: &Path| run_with(args, selected_home, &[]);
    let run = |args: &[&str]| run_home(args, &home);
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    fs::create_dir_all(repo.root().join("memory")).unwrap();
    fs::write(repo.root().join("memory/notes.md"), "base memory").unwrap();
    // A script and a symbolic link on the file line, which the session changes while encrypted.
    fs::create_dir_all(repo.root().join("tools")).unwrap();
    fs::write(repo.root().join("tools/run.sh"), "#!/bin/sh\necho base\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(
            repo.root().join("tools/run.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::os::unix::fs::symlink("../README.md", repo.root().join("tools/readme")).unwrap();
    }
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    repo.git(&["checkout", "-b", "work"]).unwrap();
    let mut session = meta::Meta::new(
        format!("agit-{}", "a".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    session.session_privacy = Some(SessionPrivacy {
        scheme: agit::domain::session_privacy::SessionScheme::SessionOwnerV2,
        ..SessionPrivacy::new(Some(AccountIdentity::new(&hub.base, "account-1").unwrap())).unwrap()
    });
    session.committer_account = Some(AccountIdentity::new(&hub.base, "account-1").unwrap());
    let record = |content: &str| {
        transcript::wrap_lines(
            &format!(
                "{}\n",
                json!({"type":"user","message":{"role":"user","content":content}})
            ),
            "claude-code",
            &session.session,
        )
    };
    let reply = |content: &str| {
        transcript::wrap_lines(
            &format!(
                "{}\n",
                json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":content}]}})
            ),
            "claude-code",
            &session.session,
        )
    };
    let commit = |log: &str, message: &str| {
        storage::write_snapshot(repo.root(), log, log).unwrap();
        meta::write(repo.root(), &session).unwrap();
        repo.add_all().unwrap();
        repo.commit(message).unwrap();
    };
    let mut log = record(&format!("please read /Users/alice/{CANARY}/plan.txt"));
    log.push_str(&reply("noted"));
    commit(&log, "turn 0");
    log.push_str(&record("turn 1"));
    log.push_str(&record(&format!("deploy with {LATER}")));
    // While published encrypted, the session changes a memory file and adds a skill. No upload
    // carries either: an encrypted snapshot publishes its records only.
    fs::write(
        repo.root().join("memory/notes.md"),
        "MEMORY-CANARY changed while encrypted",
    )
    .unwrap();
    fs::create_dir_all(repo.root().join("skills")).unwrap();
    fs::write(
        repo.root().join("skills/new.md"),
        "SKILL-CANARY added while encrypted",
    )
    .unwrap();
    fs::write(
        repo.root().join("tools/run.sh"),
        "#!/bin/sh\necho SCRIPT-CANARY\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        fs::remove_file(repo.root().join("tools/readme")).unwrap();
        std::os::unix::fs::symlink("../memory/notes.md", repo.root().join("tools/readme")).unwrap();
    }
    commit(&log, "turn 1");
    let originals = log.clone();
    assert_success(&run(&["--yes", "push", "alice/app@work"]));
    let published = git(&remote, &["rev-parse", "refs/heads/work"]);
    let published_source = git(repo.root(), &["rev-parse", "HEAD"]);
    // Another session published encrypted then, which a later plain one merges in.
    let other = meta::Meta {
        session: format!("agit-{}", "9".repeat(40)),
        ..session.clone()
    };
    hub.legacy_encrypted
        .lock()
        .unwrap()
        .insert(other.session.clone());
    repo.git(&["checkout", "-q", "-b", "other", "main"])
        .unwrap();
    let other_log = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":format!("please read /Users/alice/{CANARY}/other.txt")}})
        ),
        "claude-code",
        &other.session,
    );
    storage::write_snapshot(repo.root(), &other_log, &other_log).unwrap();
    meta::write(repo.root(), &other).unwrap();
    repo.add_all().unwrap();
    repo.commit("other turn").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@other"]));
    let other_published = git(&remote, &["rev-parse", "refs/heads/other"]);
    assert!(
        git(&remote, &["ls-tree", "-r", "--name-only", &other_published])
            .lines()
            .any(|path| path == "privacy/envelope.json"),
        "the merged branch was published encrypted"
    );
    let other_source = git(repo.root(), &["rev-parse", "HEAD"]);
    // A third session published encrypted twice; its later snapshot leaves out a record the earlier
    // one published, as a revert does.
    let third = meta::Meta {
        session: format!("agit-{}", "8".repeat(40)),
        ..session.clone()
    };
    hub.legacy_encrypted
        .lock()
        .unwrap()
        .insert(third.session.clone());
    repo.git(&["checkout", "-q", "-b", "third", "main"])
        .unwrap();
    let third_record = |content: &str| {
        transcript::wrap_lines(
            &format!(
                "{}\n",
                json!({"type":"user","message":{"role":"user","content":content}})
            ),
            "claude-code",
            &third.session,
        )
    };
    // A full Claude Code record, as capture keeps it: its folder holds the hidden value too.
    let reverted = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({
                "type": "user",
                "uuid": "00000000-0000-4000-8000-000000000001",
                "parentUuid": null,
                "sessionId": "00000000-0000-4000-8000-000000000002",
                "cwd": format!("/Users/alice/{CANARY}/project"),
                "gitBranch": "main",
                "version": "2.1.314",
                "timestamp": "2026-11-04T08:00:00Z",
                "message": {"role": "user", "content": format!("please read /Users/alice/{CANARY}/reverted.txt")}
            })
        ),
        "claude-code",
        &third.session,
    );
    let kept_turn = third_record("a turn the revert kept");
    let third_log = format!("{reverted}{kept_turn}");
    storage::write_snapshot(repo.root(), &third_log, &third_log).unwrap();
    meta::write(repo.root(), &third).unwrap();
    // A memory file the session adds while published encrypted, which no upload carries.
    fs::create_dir_all(repo.root().join("memory")).unwrap();
    fs::write(repo.root().join("memory/third.md"), "THIRD-CANARY").unwrap();
    repo.add_all().unwrap();
    repo.commit("third turn").unwrap();
    storage::write_snapshot(repo.root(), &kept_turn, &kept_turn).unwrap();
    repo.add_all().unwrap();
    repo.commit("revert the third session's first turn")
        .unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@third"]));
    let third_published = git(&remote, &["rev-parse", "refs/heads/third"]);
    let third_earlier = git(&remote, &["rev-parse", &format!("{third_published}^")]);
    for commit in [&third_published, &third_earlier] {
        assert!(
            git(&remote, &["ls-tree", "-r", "--name-only", commit])
                .lines()
                .any(|path| path == "privacy/envelope.json"),
            "the third session was published encrypted"
        );
    }
    let third_source = git(repo.root(), &["rev-parse", "HEAD"]);
    repo.git(&["checkout", "-q", "work"]).unwrap();
    // What a commit's tree publishes outside its envelope.
    let public_text = |commit: &str| {
        git(&remote, &["ls-tree", "-r", commit])
            .lines()
            .filter(|entry| !entry.ends_with("\tprivacy/envelope.json"))
            .map(|entry| {
                let blob = entry.split_whitespace().nth(2).unwrap();
                git(&remote, &["cat-file", "blob", blob])
            })
            .collect::<String>()
    };
    assert!(
        git(&remote, &["ls-tree", "-r", "--name-only", &published])
            .lines()
            .any(|path| path == "privacy/envelope.json"),
        "an older client published the session encrypted"
    );
    let shown = public_text(&published);
    assert!(
        shown.contains("turn 1") && !shown.contains(CANARY),
        "the encrypted projection hid the path its readers were not shown"
    );

    // Every object a push added: no envelope, and nothing the projection hid.
    let added = |from: &[&str], to: &str| {
        let mut range = vec!["rev-list", "--objects", to];
        let excluded = from
            .iter()
            .map(|commit| format!("^{commit}"))
            .collect::<Vec<_>>();
        range.extend(excluded.iter().map(String::as_str));
        let objects = git(&remote, &range);
        let mut text = String::new();
        for line in objects.lines() {
            let mut fields = line.splitn(2, ' ');
            let oid = fields.next().unwrap();
            let path = fields.next().unwrap_or_default();
            assert!(
                !path.starts_with("privacy"),
                "{path} was sent after the switch"
            );
            if git(&remote, &["cat-file", "-t", oid]) == "blob" {
                text.push_str(&git(&remote, &["cat-file", "blob", oid]));
            }
        }
        assert!(
            !text.contains(CANARY),
            "a hidden value was sent after the switch"
        );
        text
    };

    hub.legacy_encrypted.lock().unwrap().clear();
    // A supervised push of the session as it is sends nothing, so nothing switches: the Hub keeps
    // it encrypted, nobody is told, and the supervisor's receipt names the encrypted snapshot.
    let request = temp.path().join("supervised.json");
    fs::write(
        &request,
        serde_json::to_vec(&json!({
            "version": 1,
            "request_id": "6f0b6a52-3f61-4f0e-9a3c-1f8f8b5b8c01",
            "repository": "alice/app",
            "branch": "work",
            "source": published_source,
            "destination": {"hub": hub.base, "agent_id": AGENT_ID},
        }))
        .unwrap(),
    )
    .unwrap();
    let registrations = hub.registrations.load(Ordering::Acquire);
    let supervised = run_with(
        &["--yes", "push", "alice/app@work"],
        &home,
        &[("AGIT_RC_SUPERVISOR_PUSH_RESULT", &request)],
    );
    assert_success(&supervised);
    assert!(
        !String::from_utf8_lossy(&supervised.stderr).contains("now publishes like"),
        "{supervised:?}"
    );
    assert_eq!(hub.registrations.load(Ordering::Acquire), registrations);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work"]), published);
    let result: serde_json::Value = serde_json::from_slice(&fs::read(&request).unwrap()).unwrap();
    assert_eq!(result["publication"]["published"], published, "{result}");
    assert_ne!(result["publication"]["mode"], "session_plain", "{result}");
    let earlier = hub.previews.lock().unwrap().len();
    log.push_str(&record("turn 2 after the switch"));
    commit(&log, "turn 2");
    // A Hub that doesn't take the declaration that the carried turns were proven refuses such a
    // push, so this client sends nothing and says why.
    hub.undeclared.store(true, Ordering::Release);
    let before_refusal = git(&remote, &["rev-parse", "refs/heads/work"]);
    let undeclared = run(&["--yes", "push", "alice/app@work"]);
    assert!(!undeclared.status.success(), "{undeclared:?}");
    assert!(
        String::from_utf8_lossy(&undeclared.stderr).contains(
            "this Hub doesn't yet accept a conversation that continues one published encrypted"
        ),
        "{undeclared:?}"
    );
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/work"]),
        before_refusal
    );
    hub.undeclared.store(false, Ordering::Release);
    // A push that stops after its proof and inspection, here for want of the person's confirmation
    // of a public repository, has registered nothing: the Hub still holds the session encrypted,
    // and nobody was told.
    *hub.visibility.lock().unwrap() = "public";
    let registrations = hub.registrations.load(Ordering::Acquire);
    let unconfirmed = run(&["push", "alice/app@work"]);
    *hub.visibility.lock().unwrap() = "private";
    assert!(!unconfirmed.status.success(), "{unconfirmed:?}");
    assert_eq!(
        hub.registrations.load(Ordering::Acquire),
        registrations,
        "nothing is registered before the push is confirmed"
    );
    assert!(
        !String::from_utf8_lossy(&unconfirmed.stderr).contains("now publishes like"),
        "{unconfirmed:?}"
    );
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/work"]),
        before_refusal
    );
    // Registered after the encrypted publication: a record the plain tip shares with it goes out
    // as today's protection writes it, not as the encrypted projection's line.
    let register_later = |selected_home: &Path| {
        let mut add = Command::new(env!("CARGO_BIN_EXE_agit"));
        add.env_clear_local();
        for (name, value) in git_command(temp.path()).get_envs() {
            if let Some(value) = value {
                add.env(name, value);
            }
        }
        let mut add = add
            .current_dir(temp.path())
            .env("AGIT_HOME", selected_home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .args(["secrets", "add", "later", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        add.stdin
            .take()
            .unwrap()
            .write_all(LATER.as_bytes())
            .unwrap();
        assert_success(&add.wait_with_output().unwrap());
    };
    register_later(&home);
    assert!(
        public_text(&published).contains(LATER),
        "the encrypted projection published the value as it was"
    );
    hub.declarations.lock().unwrap().clear();
    let switching = run(&["--yes", "push", "alice/app@work"]);
    assert_success(&switching);
    let switched = git(&remote, &["rev-parse", "refs/heads/work"]);
    // Files held back go back as the file line had them, their modes included: the script stays
    // executable and the link stays a link to where it pointed.
    let mode = |path: &str| {
        git(&remote, &["ls-tree", &switched, "--", path])
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned()
    };
    #[cfg(unix)]
    {
        assert_eq!(mode("tools/run.sh"), "100755");
        assert_eq!(mode("tools/readme"), "120000");
        assert_eq!(
            git(
                &remote,
                &["cat-file", "-p", &format!("{switched}:tools/readme")]
            ),
            "../README.md"
        );
    }
    assert_eq!(
        git(
            &remote,
            &["cat-file", "-p", &format!("{switched}:tools/run.sh")]
        ),
        "#!/bin/sh\necho base"
    );
    let switched_text = public_text(&switched);
    assert!(
        switched_text.contains("deploy with ") && !switched_text.contains(LATER),
        "the plain tip carries the registered value replaced"
    );
    // The switching push declares it on the session's registration and on its receive.
    let declared = hub.declarations.lock().unwrap().clone();
    assert!(
        declared
            .iter()
            .any(|request| request.starts_with("POST ") && request.ends_with("/privacy-config")),
        "{declared:?}"
    );
    assert!(
        declared
            .iter()
            .any(|request| request.ends_with("/git-receive-pack")),
        "{declared:?}"
    );
    let told = String::from_utf8_lossy(&switching.stderr);
    assert_eq!(
        told.matches("now publishes like your other sessions")
            .count(),
        1,
        "{told}"
    );
    assert!(
        told.contains("(`agit privacy access show alice/app@work` lists them)"),
        "{told}"
    );
    // The access the notice points to is still there, on the session's encrypted snapshots.
    let access = run(&["--json", "privacy", "access", "policy", "alice/app@work"]);
    assert_success(&access);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&access.stdout).unwrap()["result"]["value"]["policy"]
            ["session_id"],
        session.session
    );
    // A session forked from it is a session of its own, plain: it has no access to originals to
    // show or change, and the earlier session's grants are not its own.
    repo.git(&["checkout", "-q", "-b", "forkb", &published_source])
        .unwrap();
    repo.git(&["rm", "-rq", "--ignore-unmatch", "privacy"])
        .unwrap();
    let forked = meta::Meta {
        session: format!("agit-{}", "f".repeat(40)),
        session_privacy: None,
        ..session.clone()
    };
    meta::write(repo.root(), &forked).unwrap();
    repo.add_all().unwrap();
    repo.commit("fork").unwrap();
    for args in [
        vec!["--json", "privacy", "access", "policy", "alice/app@forkb"],
        vec![
            "--yes",
            "privacy",
            "access",
            "revoke",
            "alice/app@forkb",
            "--member",
            "account-2",
        ],
    ] {
        let refused = run(&args);
        assert!(!refused.status.success(), "{args:?}: {refused:?}");
        assert!(
            String::from_utf8_lossy(&refused.stdout)
                .contains("plain sessions use repository read access")
                || String::from_utf8_lossy(&refused.stderr)
                    .contains("plain sessions use repository read access"),
            "{args:?}: {refused:?}"
        );
    }
    // The same from the encrypted commit as the Hub holds it, whose envelope is in its tree and
    // names the earlier session: the fork still finds no grants of its own.
    repo.git(&[
        "fetch",
        "-q",
        remote.to_str().unwrap(),
        "refs/heads/work:refs/remotes/hub/work",
    ])
    .unwrap();
    repo.git(&["checkout", "-q", "-b", "forkc", &published])
        .unwrap();
    repo.git(&["rm", "-rq", "privacy"]).unwrap();
    meta::write(
        repo.root(),
        &meta::Meta {
            session: format!("agit-{}", "6".repeat(40)),
            ..forked.clone()
        },
    )
    .unwrap();
    repo.add_all().unwrap();
    repo.commit("fork from the published commit").unwrap();
    for args in [
        vec!["--json", "privacy", "access", "policy", "alice/app@forkc"],
        vec![
            "--yes",
            "privacy",
            "access",
            "revoke",
            "alice/app@forkc",
            "--member",
            "account-2",
        ],
    ] {
        let refused = run(&args);
        assert!(!refused.status.success(), "{args:?}: {refused:?}");
        assert!(
            String::from_utf8_lossy(&refused.stdout)
                .contains("plain sessions use repository read access")
                || String::from_utf8_lossy(&refused.stderr)
                    .contains("plain sessions use repository read access"),
            "{args:?}: {refused:?}"
        );
    }
    repo.git(&["checkout", "-q", "work"]).unwrap();
    let mode = run(&["--json", "privacy", "mode", "alice/app@work"]);
    assert_success(&mode);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&mode.stdout).unwrap()["result"]["value"]["local_mode"],
        "plain"
    );
    let switched = git(&remote, &["rev-parse", "refs/heads/work"]);
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{switched}^")]),
        published
    );
    let sent = added(&[&published], &switched);
    assert!(sent.contains("turn 2 after the switch"));
    // The files it changed while encrypted stay as the file line had them, and nothing else of
    // the file line is lost.
    assert!(
        !sent.contains("MEMORY-CANARY") && !sent.contains("SKILL-CANARY"),
        "{sent}"
    );
    assert_eq!(
        git(&remote, &["show", &format!("{switched}:memory/notes.md")]),
        "base memory"
    );
    assert_eq!(
        git(&remote, &["show", &format!("{switched}:README.md")]),
        "Shared file"
    );
    assert!(
        !git(&remote, &["ls-tree", "-r", "--name-only", &switched])
            .lines()
            .any(|path| path == "skills/new.md")
    );
    assert!(
        told.contains("Files it changed before this, such as memory or skills, are not uploaded."),
        "{told}"
    );
    for preview in &hub.previews.lock().unwrap()[earlier..] {
        let declared: SessionPublicationManifest =
            serde_json::from_value(preview["manifest"].clone()).unwrap();
        for snapshot in &declared.snapshots {
            let PublishedSnapshot::Plain {
                config_revision, ..
            } = snapshot
            else {
                panic!("a turn after the switch is declared as {snapshot:?}");
            };
            assert_eq!(*config_revision, 2);
        }
    }

    // A change made after the switch is new, and goes up.
    fs::write(
        repo.root().join("memory/notes.md"),
        "memory after the switch",
    )
    .unwrap();
    log.push_str(&record("turn 3"));
    commit(&log, "turn 3");
    let later = run(&["--yes", "push", "alice/app@work"]);
    assert_success(&later);
    assert!(
        !String::from_utf8_lossy(&later.stderr).contains("now publishes like"),
        "the switch is told once"
    );
    let head = git(&remote, &["rev-parse", "refs/heads/work"]);
    assert!(added(&[&switched], &head).contains("turn 3"));
    assert_eq!(
        git(&remote, &["show", &format!("{head}:memory/notes.md")]),
        "memory after the switch"
    );

    // Someone the owner gave access to the originals resumes the session from them, on their own
    // computer, and publishes what they hold: the original records and a turn of their own.
    let grantee = temp.path().join("grantee");
    startup_cache::seed(&grantee);
    fs::create_dir_all(grantee.join("credentials")).unwrap();
    save_at(
        &grantee
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-2".into()),
            username: "bob".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-collaborator".into(),
            refresh_token: "synthetic-collaborator-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    assert_success(&run_home(
        &["clone", "alice/app@work", "--no-bind"],
        &grantee,
    ));
    let theirs = Repo::at(grantee.join("repos/alice/app"));
    theirs
        .git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    theirs.git(&["config", "user.name", "Grantee"]).unwrap();
    theirs
        .git(&["config", "user.email", "grantee@example.invalid"])
        .unwrap();
    let publish_from = |branch: &str, log: &str| {
        theirs
            .git(&["checkout", "-q", "-b", branch, &published])
            .unwrap();
        theirs.git(&["rm", "-rq", "privacy"]).unwrap();
        storage::write_snapshot(theirs.root(), log, log).unwrap();
        meta::write(theirs.root(), &session).unwrap();
        theirs.add_all().unwrap();
        theirs.commit(branch).unwrap();
        run_home(&["--yes", "push", &format!("alice/app@{branch}")], &grantee)
    };
    let refused_as = |output: &std::process::Output, branch: &str, why: &str| {
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(why),
            "{output:?}"
        );
        assert!(
            git(&remote, &["show-ref"])
                .lines()
                .all(|line| !line.ends_with(&format!("refs/heads/{branch}")))
        );
    };
    const MISALIGNED: &str = "doesn't line up with its turns";
    // The head the owner published plain, continued on this computer as resume restores it: its
    // metadata and lines, then a turn. It goes through, its published lines go up as the Hub
    // holds them, and the encrypted snapshot below doesn't decide. Turn 1's originals in place of
    // what the head published are refused: the head proves only its own lines.
    let shown_head = storage::materialize_at(&remote, &head, meta::LOG_FILE).unwrap();
    let continue_head = |branch: &str| {
        theirs
            .git(&["checkout", "-q", "-b", branch, &head])
            .unwrap();
        let mut log = storage::materialize_at(theirs.root(), &head, meta::LOG_FILE).unwrap();
        log.push_str(&record(&format!("turn on {branch}")));
        storage::write_snapshot(theirs.root(), &log, &log).unwrap();
        theirs.add_all().unwrap();
        theirs.commit(branch).unwrap();
        assert_success(&run_home(
            &["--yes", "push", &format!("alice/app@{branch}")],
            &grantee,
        ));
        let continued = git(&remote, &["rev-parse", &format!("refs/heads/{branch}")]);
        assert!(added(&[&head], &continued).contains(&format!("turn on {branch}")));
        let sent = storage::materialize_at(&remote, &continued, meta::LOG_FILE).unwrap();
        assert!(sent.starts_with(&shown_head), "{sent}");

        let swapped = format!("{branch}-originals");
        theirs
            .git(&["checkout", "-q", "-b", &swapped, &head])
            .unwrap();
        let mut log = originals.clone();
        log.push_str(&record("turn 2 after the switch"));
        log.push_str(&record("turn 3"));
        log.push_str(&record(&format!("turn on {swapped}")));
        storage::write_snapshot(theirs.root(), &log, &log).unwrap();
        theirs.add_all().unwrap();
        theirs.commit(&swapped).unwrap();
        refused_as(
            &run_home(
                &["--yes", "push", &format!("alice/app@{swapped}")],
                &grantee,
            ),
            &swapped,
            MISALIGNED,
        );
    };
    continue_head("fromhead");
    // This computer holds the snapshot only as published, and has no access to its originals.
    // A LOG that drops a record before what it published is refused, and so is the honest
    // original LOG: without the originals, nothing proves its records are the published ones.
    let mut shifted = reply("noted");
    shifted.push_str(&record("turn 1"));
    shifted.push_str(&record("turn from a shifted log"));
    refused_as(&publish_from("shifted", &shifted), "shifted", MISALIGNED);
    let mut unproven = originals.clone();
    unproven.push_str(&record("turn from unproven originals"));
    refused_as(&publish_from("unproven", &unproven), "unproven", MISALIGNED);
    // A continuation of the projection itself proves itself, and publishes what was published.
    // This computer has no record of how the session was published, and registered a value the
    // projection published as it was: the plain continuation carries it replaced.
    register_later(&grantee);
    let mut continued = storage::materialize_at(theirs.root(), &published, meta::LOG_FILE).unwrap();
    assert!(continued.contains(LATER));
    continued.push_str(&record("turn from the projection"));
    assert_success(&publish_from("fromprojection", &continued));
    let fromprojection = git(&remote, &["rev-parse", "refs/heads/fromprojection"]);
    assert!(added(&[&head], &fromprojection).contains("turn from the projection"));
    let projected_text = public_text(&fromprojection);
    assert!(
        projected_text.contains("deploy with ") && !projected_text.contains(LATER),
        "a clone's plain continuation carries the registered value replaced"
    );

    // Once the originals are unlocked on this computer, as `agit privacy unlock` leaves them,
    // the original LOG is proven record by record. Each of its published turns goes up as the
    // line published then, and the hidden value doesn't.
    let unlocked = theirs
        .common_dir()
        .unwrap()
        .join("agit/privacy-recovery")
        .join(&published);
    fs::create_dir_all(&unlocked).unwrap();
    for (path, bytes) in storage::snapshot_files(&originals, &originals).unwrap() {
        let file = unlocked.join(&path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
    }
    fs::create_dir_all(unlocked.join("session")).unwrap();
    fs::write(unlocked.join(meta::FILE), meta::to_text(&session).unwrap()).unwrap();
    let envelope = git_command(temp.path())
        .args(["-C", theirs.root().to_str().unwrap(), "cat-file", "blob"])
        .arg(format!("{published}:privacy/envelope.json"))
        .output()
        .unwrap();
    assert!(envelope.status.success());
    agit::domain::privacy_recovery::write_manifest(&unlocked, &envelope.stdout).unwrap();
    let mut resumed = originals.clone();
    resumed.push_str(&record("turn from elsewhere"));
    assert_success(&publish_from("elsewhere", &resumed));
    let elsewhere = git(&remote, &["rev-parse", "refs/heads/elsewhere"]);
    // On this computer the published encrypted snapshot names the session by its public id, not
    // by the id the plain snapshots carry; access to its originals is still found for them.
    let public_id: meta::Meta = serde_json::from_str(&git(
        &remote,
        &["show", &format!("{published}:session/meta.json")],
    ))
    .unwrap();
    assert_ne!(
        public_id.session, session.session,
        "published under a public id"
    );
    let access = run_home(
        &[
            "--json",
            "privacy",
            "access",
            "policy",
            "alice/app@elsewhere",
        ],
        &grantee,
    );
    assert_success(&access);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&access.stdout).unwrap()["result"]["value"]["policy"]
            ["session_id"],
        session.session
    );
    assert!(added(&[&head], &elsewhere).contains("turn from elsewhere"));
    // With the originals there, a continuation of the projection itself still goes through.
    let mut continued = storage::materialize_at(theirs.root(), &published, meta::LOG_FILE).unwrap();
    continued.push_str(&record("turn from the projection, originals held"));
    assert_success(&publish_from("fromprojection2", &continued));
    continue_head("fromhead2");
    // A session forked from the encrypted snapshot with its originals is merged into a
    // conversation on the head published plain, carrying the originals past the head's own lines.
    // The head proves only its own lines: the originals past them are held to the encrypted
    // snapshot below it, as they were published.
    theirs
        .git(&["checkout", "-q", "-b", "originals-fork", &published])
        .unwrap();
    theirs.git(&["rm", "-rq", "privacy"]).unwrap();
    let mut fork_log = originals.clone();
    fork_log.push_str(&record("turn on the originals' fork"));
    storage::write_snapshot(theirs.root(), &fork_log, &fork_log).unwrap();
    meta::write(
        theirs.root(),
        &meta::Meta {
            session: format!("agit-{}", "7".repeat(40)),
            session_privacy: None,
            ..session.clone()
        },
    )
    .unwrap();
    theirs.add_all().unwrap();
    theirs.commit("fork with the originals").unwrap();
    let shown_published = storage::parse_envelopes(
        &storage::materialize_at(&remote, &published, meta::LOG_FILE).unwrap(),
    )
    .unwrap();
    theirs
        .git(&["checkout", "-q", "-b", "remerge", &head])
        .unwrap();
    let mut log = storage::materialize_at(theirs.root(), &head, meta::LOG_FILE).unwrap();
    log.push_str(&record("turn on remerge"));
    storage::write_snapshot(theirs.root(), &log, &log).unwrap();
    theirs.add_all().unwrap();
    theirs.commit("turn on remerge").unwrap();
    theirs
        .git(&[
            "merge",
            "-q",
            "--no-ff",
            "--no-commit",
            "-s",
            "ours",
            "originals-fork",
        ])
        .unwrap();
    log.push_str(&originals);
    storage::write_snapshot(theirs.root(), &log, &log).unwrap();
    theirs.add_all().unwrap();
    theirs.commit("merge the originals' continuation").unwrap();
    // Its line through the fork reaches the earlier encrypted snapshot without passing the head,
    // and this computer can't read that one's originals yet: nothing is sent.
    let refused = run_home(&["--yes", "push", "alice/app@remerge"], &grantee);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("can't tell which of its turns were already published"),
        "{refused:?}"
    );
    // It says what the person can do instead.
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("agit privacy unlock"),
        "{refused:?}"
    );
    assert!(
        git_command(temp.path())
            .args([
                "-C",
                remote.to_str().unwrap(),
                "rev-parse",
                "--verify",
                "-q",
                "refs/heads/remerge"
            ])
            .output()
            .unwrap()
            .stdout
            .is_empty(),
        "nothing was sent"
    );
    // As published, or narrowed further by today's protection: the value registered since goes
    // out replaced.
    let narrowed = |published: &str, sent: &str| {
        published == sent
            || published.split_once(LATER).is_some_and(|(before, after)| {
                !sent.contains(LATER)
                    && sent.len() > before.len() + after.len()
                    && sent.starts_with(before)
                    && sent.ends_with(after)
            })
    };
    let shown = storage::materialize_at(&remote, &published, meta::LOG_FILE).unwrap();
    let sent = storage::materialize_at(&remote, &elsewhere, meta::LOG_FILE).unwrap();
    for envelope in storage::parse_envelopes(&shown).unwrap() {
        assert!(
            storage::parse_envelopes(&sent).unwrap().iter().any(|sent| {
                sent.source == envelope.source
                    && narrowed(&envelope.content.to_string(), &sent.content.to_string())
            }),
            "a published turn goes up as it was published: {envelope:?}"
        );
    }

    // That computer can read the earlier snapshot's originals too, as access to the session gives
    // it: a merge below asks every encrypted snapshot it reaches, and one it can't read refuses.
    let earlier_public = git(&remote, &["rev-parse", &format!("{published}^")]);
    let earlier_originals =
        storage::materialize_at(repo.root(), &format!("{published_source}^"), meta::LOG_FILE)
            .unwrap();
    let unlocked = theirs
        .common_dir()
        .unwrap()
        .join("agit/privacy-recovery")
        .join(&earlier_public);
    fs::create_dir_all(&unlocked).unwrap();
    for (path, bytes) in storage::snapshot_files(&earlier_originals, &earlier_originals).unwrap() {
        let file = unlocked.join(&path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
    }
    fs::create_dir_all(unlocked.join("session")).unwrap();
    fs::write(unlocked.join(meta::FILE), meta::to_text(&session).unwrap()).unwrap();
    let envelope = git_command(temp.path())
        .args(["-C", theirs.root().to_str().unwrap(), "cat-file", "blob"])
        .arg(format!("{earlier_public}:privacy/envelope.json"))
        .output()
        .unwrap();
    assert!(envelope.status.success());
    agit::domain::privacy_recovery::write_manifest(&unlocked, &envelope.stdout).unwrap();
    // Now that it can, the re-merge goes through: past the head's own lines, every turn goes up as
    // the encrypted snapshots published it, or narrowed further by today's protection.
    assert_success(&run_home(&["--yes", "push", "alice/app@remerge"], &grantee));
    let remerge = git(&remote, &["rev-parse", "refs/heads/remerge"]);
    assert!(added(&[&head, &elsewhere], &remerge).contains("turn on remerge"));
    let sent = storage::materialize_at(&remote, &remerge, meta::LOG_FILE).unwrap();
    assert!(sent.starts_with(&shown_head), "{sent}");
    for envelope in storage::parse_envelopes(&sent[shown_head.len()..]).unwrap() {
        assert!(
            envelope.content.to_string().contains("turn on remerge")
                || shown_published.iter().any(|published| {
                    published.source == envelope.source
                        && narrowed(
                            &published.content.to_string(),
                            &envelope.content.to_string(),
                        )
                }),
            "{envelope:?}"
        );
    }

    // On that computer a plain conversation merging the published commit in, keeping its own
    // tree, holds the merged turns to it too.
    let main_tip = git(&remote, &["rev-parse", "refs/heads/main"]);
    theirs
        .git(&["checkout", "-q", "-b", "crossmerge", &main_tip])
        .unwrap();
    let crossing = meta::Meta {
        session: format!("agit-{}", "e".repeat(40)),
        session_privacy: None,
        ..session.clone()
    };
    let own = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"a turn of their own"}})
        ),
        "claude-code",
        &crossing.session,
    );
    storage::write_snapshot(theirs.root(), &own, &own).unwrap();
    meta::write(theirs.root(), &crossing).unwrap();
    theirs.add_all().unwrap();
    theirs.commit("a turn of their own").unwrap();
    theirs
        .git(&[
            "merge",
            "-q",
            "--no-ff",
            "--no-commit",
            "-s",
            "ours",
            &published,
        ])
        .unwrap();
    let mut combined = own.clone();
    combined.push_str(&originals);
    storage::write_snapshot(theirs.root(), &combined, &combined).unwrap();
    meta::write(theirs.root(), &crossing).unwrap();
    theirs.add_all().unwrap();
    theirs.commit("merge the published conversation").unwrap();
    assert_success(&run_home(
        &["--yes", "push", "alice/app@crossmerge"],
        &grantee,
    ));
    let crossmerge = git(&remote, &["rev-parse", "refs/heads/crossmerge"]);
    assert!(added(&[&main_tip, &published], &crossmerge).contains("a turn of their own"));

    // A new session whose records say encrypted, as one inherited from an encrypted link does,
    // registers plain.
    repo.git(&["checkout", "-q", "-b", "inherited", "main"])
        .unwrap();
    let inherited_session = meta::Meta {
        session: format!("agit-{}", "c".repeat(40)),
        ..session.clone()
    };
    let inherited_log = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"an inherited turn"}})
        ),
        "claude-code",
        &inherited_session.session,
    );
    storage::write_snapshot(repo.root(), &inherited_log, &inherited_log).unwrap();
    meta::write(repo.root(), &inherited_session).unwrap();
    repo.add_all().unwrap();
    repo.commit("inherited turn").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@inherited"]));
    let inherited = git(&remote, &["rev-parse", "refs/heads/inherited"]);
    assert!(added(&[&elsewhere], &inherited).contains("an inherited turn"));
    let registered: meta::Meta = serde_json::from_str(&git(
        &remote,
        &["show", &format!("{inherited}:session/meta.json")],
    ))
    .unwrap();
    assert_eq!(
        registered.session_privacy.unwrap().scheme,
        agit::domain::session_privacy::SessionScheme::Plain
    );

    // A plain conversation that merges in one published encrypted publishes the merged turns no
    // wider than that projection showed them.
    repo.git(&["checkout", "-q", "-b", "merged", "main"])
        .unwrap();
    let merging = meta::Meta {
        session: format!("agit-{}", "d".repeat(40)),
        session_privacy: None,
        ..session.clone()
    };
    let own = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"a plain turn"}})
        ),
        "claude-code",
        &merging.session,
    );
    storage::write_snapshot(repo.root(), &own, &own).unwrap();
    meta::write(repo.root(), &merging).unwrap();
    repo.add_all().unwrap();
    repo.commit("a plain turn").unwrap();
    repo.git(&[
        "merge",
        "-q",
        "--no-ff",
        "--no-commit",
        "-s",
        "ours",
        &published_source,
    ])
    .unwrap();
    let mut combined = own.clone();
    combined.push_str(&originals);
    storage::write_snapshot(repo.root(), &combined, &combined).unwrap();
    meta::write(repo.root(), &merging).unwrap();
    repo.add_all().unwrap();
    repo.commit("merge the encrypted conversation").unwrap();
    assert_eq!(
        git(repo.root(), &["rev-parse", "HEAD^2"]),
        published_source,
        "a merge commit"
    );
    assert_success(&run(&["--yes", "push", "alice/app@merged"]));
    let merged = git(&remote, &["rev-parse", "refs/heads/merged"]);
    let main_tip = git(&remote, &["rev-parse", "refs/heads/main"]);
    assert!(added(&[&main_tip, &published], &merged).contains("a plain turn"));

    // The same on the head published plain, as another computer resumes it: the merged turns are
    // held to the merged branch's projection, which the head's lines don't cover.
    repo.git(&[
        "fetch",
        "-q",
        remote.to_str().unwrap(),
        "refs/heads/work:refs/remotes/hub/work",
    ])
    .unwrap();
    repo.git(&["checkout", "-q", "-b", "headmerge", &head])
        .unwrap();
    let mut continued = storage::materialize_at(repo.root(), &head, meta::LOG_FILE).unwrap();
    continued.push_str(&record("turn on headmerge"));
    storage::write_snapshot(repo.root(), &continued, &continued).unwrap();
    repo.add_all().unwrap();
    repo.commit("turn on headmerge").unwrap();
    repo.git(&[
        "merge",
        "-q",
        "--no-ff",
        "--no-commit",
        "-s",
        "ours",
        &other_source,
    ])
    .unwrap();
    continued.push_str(&other_log);
    storage::write_snapshot(repo.root(), &continued, &continued).unwrap();
    repo.add_all().unwrap();
    repo.commit("merge the other conversation").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@headmerge"]));
    let headmerge = git(&remote, &["rev-parse", "refs/heads/headmerge"]);
    // The branch's tip on the Hub is the merge, not the turn below it.
    assert_eq!(
        git(&remote, &["rev-list", "--parents", "-n", "1", &headmerge])
            .split_whitespace()
            .skip(1)
            .collect::<Vec<_>>(),
        vec![
            git(&remote, &["rev-parse", &format!("{headmerge}^1")]).as_str(),
            other_published.as_str(),
        ],
        "the merge is published as the branch tip"
    );
    assert!(added(&[&head, &other_published], &headmerge).contains("turn on headmerge"));
    let sent = storage::materialize_at(&remote, &headmerge, meta::LOG_FILE).unwrap();
    assert!(sent.starts_with(&shown_head), "{sent}");
    // Past the head's lines, a merged turn goes up only as the merged branch's projection showed it.
    let projected = storage::parse_envelopes(
        &storage::materialize_at(&remote, &other_published, meta::LOG_FILE).unwrap(),
    )
    .unwrap();
    for envelope in storage::parse_envelopes(&sent[shown_head.len()..]).unwrap() {
        assert!(
            envelope.content.to_string().contains("turn on headmerge")
                || projected.iter().any(|published| {
                    published.source == envelope.source
                        && published.object_hash == envelope.object_hash
                        && published.content == envelope.content
                }),
            "{envelope:?}"
        );
    }

    // That plain head now holds the other session's published turn. On the grantee's computer,
    // with that session's originals unlocked, a branch continues them from its encrypted snapshot,
    // and a conversation on the plain head merges it in, carrying the originals past the head's
    // lines. They go up as the encrypted snapshot published them: the plain head proves only its
    // own lines.
    theirs
        .git(&[
            "fetch",
            "-q",
            remote.to_str().unwrap(),
            "refs/heads/headmerge:refs/remotes/hub/headmerge",
        ])
        .unwrap();
    let unlocked = theirs
        .common_dir()
        .unwrap()
        .join("agit/privacy-recovery")
        .join(&other_published);
    fs::create_dir_all(&unlocked).unwrap();
    for (path, bytes) in storage::snapshot_files(&other_log, &other_log).unwrap() {
        let file = unlocked.join(&path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
    }
    fs::create_dir_all(unlocked.join("session")).unwrap();
    fs::write(unlocked.join(meta::FILE), meta::to_text(&other).unwrap()).unwrap();
    let envelope = git_command(temp.path())
        .args(["-C", theirs.root().to_str().unwrap(), "cat-file", "blob"])
        .arg(format!("{other_published}:privacy/envelope.json"))
        .output()
        .unwrap();
    assert!(envelope.status.success());
    agit::domain::privacy_recovery::write_manifest(&unlocked, &envelope.stdout).unwrap();
    theirs
        .git(&["checkout", "-q", "-b", "continued-b", &other_published])
        .unwrap();
    theirs.git(&["rm", "-rq", "privacy"]).unwrap();
    let mut restored = other_log.clone();
    restored.push_str(&transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"a turn continuing the other session"}})
        ),
        "claude-code",
        &other.session,
    ));
    storage::write_snapshot(theirs.root(), &restored, &restored).unwrap();
    meta::write(theirs.root(), &other).unwrap();
    theirs.add_all().unwrap();
    theirs.commit("continue the other session").unwrap();
    theirs
        .git(&["checkout", "-q", "-b", "bmerge", &headmerge])
        .unwrap();
    theirs
        .git(&[
            "merge",
            "-q",
            "--no-ff",
            "--no-commit",
            "-s",
            "ours",
            "continued-b",
        ])
        .unwrap();
    let mut log = storage::materialize_at(theirs.root(), &headmerge, meta::LOG_FILE).unwrap();
    let shown_merged = log.clone();
    log.push_str(&restored);
    storage::write_snapshot(theirs.root(), &log, &log).unwrap();
    theirs.add_all().unwrap();
    theirs.commit("merge the continued session").unwrap();
    assert_success(&run_home(&["--yes", "push", "alice/app@bmerge"], &grantee));
    let bmerge = git(&remote, &["rev-parse", "refs/heads/bmerge"]);
    assert!(added(&[&headmerge], &bmerge).contains("a turn continuing the other session"));
    let sent = storage::materialize_at(&remote, &bmerge, meta::LOG_FILE).unwrap();
    assert!(sent.starts_with(&shown_merged), "{sent}");
    for envelope in storage::parse_envelopes(&sent[shown_merged.len()..]).unwrap() {
        assert!(
            envelope
                .content
                .to_string()
                .contains("a turn continuing the other session")
                || projected.iter().any(|published| {
                    published.source == envelope.source
                        && published.object_hash == envelope.object_hash
                        && published.content == envelope.content
                }),
            "{envelope:?}"
        );
    }

    // On the owner's computer, a conversation on the plain head merges the third session's later
    // snapshot, bringing back the record its revert left out, past the head's lines. Only the
    // earlier snapshot published that record, and it goes up as that one published it.
    repo.git(&["checkout", "-q", "-b", "revmerge", &head])
        .unwrap();
    let mut log = storage::materialize_at(repo.root(), &head, meta::LOG_FILE).unwrap();
    log.push_str(&record("turn on revmerge"));
    storage::write_snapshot(repo.root(), &log, &log).unwrap();
    repo.add_all().unwrap();
    repo.commit("turn on revmerge").unwrap();
    repo.git(&[
        "merge",
        "-q",
        "--no-ff",
        "--no-commit",
        "-s",
        "ours",
        &third_source,
    ])
    .unwrap();
    log.push_str(&reverted);
    storage::write_snapshot(repo.root(), &log, &log).unwrap();
    // The merge takes that memory file too; it isn't uploaded through the merge either.
    repo.git(&["checkout", &third_source, "--", "memory/third.md"])
        .unwrap();
    repo.add_all().unwrap();
    repo.commit("merge the reverted record back").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@revmerge"]));
    let revmerge = git(&remote, &["rev-parse", "refs/heads/revmerge"]);
    assert!(
        !git(&remote, &["ls-tree", "-r", "--name-only", &revmerge])
            .lines()
            .any(|path| path == "memory/third.md"),
        "a file the merged session changed while encrypted went up"
    );
    assert!(added(&[&head, &third_published], &revmerge).contains("turn on revmerge"));
    let sent = storage::materialize_at(&remote, &revmerge, meta::LOG_FILE).unwrap();
    assert!(sent.starts_with(&shown_head), "{sent}");
    let earlier_shown = storage::parse_envelopes(
        &storage::materialize_at(&remote, &third_earlier, meta::LOG_FILE).unwrap(),
    )
    .unwrap();
    let back = storage::parse_envelopes(&sent[shown_head.len()..]).unwrap();
    assert_eq!(back.len(), 2, "{sent}");
    assert!(back[0].content.to_string().contains("turn on revmerge"));
    assert_eq!(
        (&back[1].source, &back[1].object_hash, &back[1].content),
        (
            &earlier_shown[0].source,
            &earlier_shown[0].object_hash,
            &earlier_shown[0].content
        ),
        "{sent}"
    );
    assert!(!sent.contains("/Users/alice"), "{sent}");

    // The same with the Hub's copy of the later snapshot merged in, as a checkout that took it
    // from the Hub holds it: this computer published it, so the originals are still here.
    repo.git(&[
        "fetch",
        "-q",
        remote.to_str().unwrap(),
        "refs/heads/third:refs/remotes/hub/third",
    ])
    .unwrap();
    repo.git(&["checkout", "-q", "-b", "revmerge-public", &head])
        .unwrap();
    let mut log = storage::materialize_at(repo.root(), &head, meta::LOG_FILE).unwrap();
    log.push_str(&record("turn on revmerge-public"));
    storage::write_snapshot(repo.root(), &log, &log).unwrap();
    repo.add_all().unwrap();
    repo.commit("turn on revmerge-public").unwrap();
    repo.git(&[
        "merge",
        "-q",
        "--no-ff",
        "--no-commit",
        "-s",
        "ours",
        &third_published,
    ])
    .unwrap();
    log.push_str(&reverted);
    storage::write_snapshot(repo.root(), &log, &log).unwrap();
    repo.add_all().unwrap();
    repo.commit("merge the reverted record back from the Hub's copy")
        .unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@revmerge-public"]));
    let revmerge_public = git(&remote, &["rev-parse", "refs/heads/revmerge-public"]);
    assert!(
        added(&[&head, &third_published], &revmerge_public).contains("turn on revmerge-public")
    );
    let sent = storage::materialize_at(&remote, &revmerge_public, meta::LOG_FILE).unwrap();
    assert!(sent.starts_with(&shown_head), "{sent}");
    let back = storage::parse_envelopes(&sent[shown_head.len()..]).unwrap();
    assert_eq!(back.len(), 2, "{sent}");
    assert!(
        back[0]
            .content
            .to_string()
            .contains("turn on revmerge-public")
    );
    assert_eq!(
        (&back[1].source, &back[1].object_hash, &back[1].content),
        (
            &earlier_shown[0].source,
            &earlier_shown[0].object_hash,
            &earlier_shown[0].content
        ),
        "{sent}"
    );
    assert!(!sent.contains("/Users/alice"), "{sent}");
}

/// A plain conversation that takes in an encrypted session's records, on the computer that
/// published it, publishes each as the encrypted snapshot published it, or is refused with nothing
/// sent: readers were only ever shown that form. That holds whether it merges the Hub's copy or
/// this computer's own commits, forks it, or reaches it past a file-line commit, and for a record a
/// later snapshot left out, as a revert does, which goes up as the earlier one published it. On a
/// computer that holds those records but can't read the snapshot's originals, the merge is refused.
/// A plain session with no encrypted ancestry publishes as before.
#[test]
fn records_from_an_encrypted_session_go_up_as_published_or_are_refused() {
    use agit::domain::session_privacy::{AccountIdentity, SessionPrivacy};
    const CANARY: &str = "canary-r3v9";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    // An encrypted session: its first snapshot holds a full record whose folder is hidden; its
    // later one leaves that record out, as a revert does.
    repo.git(&["checkout", "-q", "-b", "secret"]).unwrap();
    let mut encrypted = meta::Meta::new(
        format!("agit-{}", "c".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    encrypted.session_privacy = Some(SessionPrivacy {
        scheme: agit::domain::session_privacy::SessionScheme::SessionOwnerV2,
        ..SessionPrivacy::new(Some(AccountIdentity::new(&hub.base, "account-1").unwrap())).unwrap()
    });
    encrypted.committer_account = Some(AccountIdentity::new(&hub.base, "account-1").unwrap());
    let reverted = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({
                "type": "user",
                "uuid": "00000000-0000-4000-8000-000000000001",
                "parentUuid": null,
                "sessionId": "00000000-0000-4000-8000-000000000002",
                "cwd": format!("/Users/alice/{CANARY}/project"),
                "gitBranch": "main",
                "version": "2.1.314",
                "timestamp": "2026-11-04T08:00:00Z",
                "message": {"role": "user", "content": format!("please read /Users/alice/{CANARY}/notes.txt")}
            })
        ),
        "claude-code",
        &encrypted.session,
    );
    let kept = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"a turn the revert kept"}})
        ),
        "claude-code",
        &encrypted.session,
    );
    let first = format!("{reverted}{kept}");
    write_snapshot(repo.root(), &first, &first).unwrap();
    meta::write(repo.root(), &encrypted).unwrap();
    repo.add_all().unwrap();
    repo.commit("encrypted turn").unwrap();
    write_snapshot(repo.root(), &kept, &kept).unwrap();
    repo.add_all().unwrap();
    repo.commit("revert the first turn").unwrap();
    let later_source = git(repo.root(), &["rev-parse", "HEAD"]);
    let earlier_source = git(repo.root(), &["rev-parse", "HEAD^"]);
    // Registered encrypted by a client from before encrypted publication was retired.
    hub.legacy_encrypted
        .lock()
        .unwrap()
        .insert(encrypted.session.clone());
    assert_success(&run(&["--yes", "push", "alice/app@secret"]));
    hub.legacy_encrypted.lock().unwrap().clear();
    let later = git(&remote, &["rev-parse", "refs/heads/secret"]);
    let earlier = git(&remote, &["rev-parse", &format!("{later}^")]);
    for commit in [&earlier, &later] {
        assert!(
            git(&remote, &["ls-tree", "-r", "--name-only", commit])
                .lines()
                .any(|path| path == "privacy/envelope.json"),
            "published encrypted"
        );
    }
    assert!(
        !storage::materialize_at(&remote, &earlier, meta::LOG_FILE)
            .unwrap()
            .contains(CANARY),
        "the encrypted snapshot hid the folder"
    );

    repo.git(&[
        "fetch",
        "-q",
        remote.to_str().unwrap(),
        "refs/heads/secret:refs/remotes/hub/secret",
    ])
    .unwrap();
    let everything = || {
        (
            git(&remote, &["for-each-ref"]),
            git(&remote, &["rev-list", "--all", "--objects"]),
        )
    };
    let shown: Vec<_> = [&earlier, &later]
        .iter()
        .flat_map(|commit| {
            storage::parse_envelopes(
                &storage::materialize_at(&remote, commit, meta::LOG_FILE).unwrap(),
            )
            .unwrap()
        })
        .collect();
    // A push of `branch` either goes through with every record of the encrypted session exactly as
    // a snapshot of it published it (only the session binding differs) and nothing hidden on the
    // Hub, or is refused with the Hub unchanged.
    let published_or_refused = |branch: &str, own: &[&str]| {
        let before = everything();
        let pushed = run(&["--yes", "push", &format!("alice/app@{branch}")]);
        if !pushed.status.success() {
            let told = String::from_utf8_lossy(&pushed.stderr).into_owned();
            assert!(told.contains("nothing was sent"), "{branch}: {told}");
            assert_eq!(everything(), before, "{branch}: the Hub gained nothing");
            return Err(told);
        }
        let tip = git(&remote, &["rev-parse", &format!("refs/heads/{branch}")]);
        for line in git(&remote, &["rev-list", "--all", "--objects"]).lines() {
            if before.1.contains(line) {
                continue;
            }
            let oid = line.split_whitespace().next().unwrap();
            if git(&remote, &["cat-file", "-t", oid]) == "blob" {
                assert!(
                    !git(&remote, &["cat-file", "blob", oid]).contains(CANARY),
                    "{branch}: a hidden value reached the Hub"
                );
            }
        }
        for envelope in storage::parse_envelopes(
            &storage::materialize_at(&remote, &tip, meta::LOG_FILE).unwrap(),
        )
        .unwrap()
        {
            let text = envelope.content.to_string();
            assert!(
                own.iter().any(|own| text.contains(own))
                    || shown.iter().any(|published| {
                        published.source == envelope.source
                            && published.object_hash == envelope.object_hash
                            && published.content == envelope.content
                    }),
                "{branch}: {envelope:?}"
            );
        }
        Ok(())
    };
    // A plain conversation takes `snapshot` and carries the record back. Its own turn publishes;
    // the merge is refused, and the Hub gains nothing.
    let carry_back = |branch: &str, session: char, snapshot: &str| {
        repo.git(&["checkout", "-q", "-b", branch, "main"]).unwrap();
        let plain = meta::Meta::new(
            format!("agit-{}", session.to_string().repeat(40)),
            "claude-code".into(),
            String::new(),
        );
        let own = transcript::wrap_lines(
            &format!(
                "{}\n",
                json!({"type":"user","message":{"role":"user","content":format!("a plain turn on {branch}")}})
            ),
            "claude-code",
            &plain.session,
        );
        write_snapshot(repo.root(), &own, &own).unwrap();
        meta::write(repo.root(), &plain).unwrap();
        repo.add_all().unwrap();
        repo.commit("a plain turn").unwrap();
        assert_success(&run(&["--yes", "push", &format!("alice/app@{branch}")]));
        repo.git(&[
            "merge",
            "-q",
            "--no-ff",
            "--no-commit",
            "-s",
            "ours",
            snapshot,
        ])
        .unwrap();
        let log = format!("{own}{reverted}");
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), &plain).unwrap();
        repo.add_all().unwrap();
        repo.commit("merge the record back").unwrap();
        if let Err(told) = published_or_refused(branch, &["a plain turn on"]) {
            panic!("{branch}: this computer can read the snapshots it merges: {told}");
        }
    };
    // The record is in the merged snapshot itself.
    carry_back("merged", 'd', &earlier);
    // The merged snapshot left it out, as a revert does; only the earlier one published it.
    carry_back("reverted", 'e', &later);
    // This computer's own commits of that session, rather than the Hub's copies.
    carry_back("merged-source", 'f', &earlier_source);
    carry_back("reverted-source", '1', &later_source);

    // A fork of the Hub's copy of the snapshot, as `agit fork` writes one: the envelope left out,
    // a new plain session holding the restored originals, and a turn of its own.
    repo.git(&["checkout", "-q", "-b", "forked", &earlier])
        .unwrap();
    repo.git(&["rm", "-rq", "privacy"]).unwrap();
    let forked = meta::Meta::new(
        format!("agit-{}", "2".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let mut log = first.clone();
    log.push_str(&transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"a turn on the fork"}})
        ),
        "claude-code",
        &forked.session,
    ));
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &forked).unwrap();
    repo.add_all().unwrap();
    repo.commit("fork").unwrap();
    published_or_refused("forked", &["a turn on the fork"]).unwrap();

    // A file-line commit between the encrypted snapshot and the plain session hides nothing.
    repo.git(&["checkout", "-q", "-b", "through-file-line", &earlier])
        .unwrap();
    repo.git(&["rm", "-rq", "privacy"]).unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    repo.add_all().unwrap();
    repo.commit("file line").unwrap();
    let on_top = meta::Meta::new(
        format!("agit-{}", "3".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let mut log = first.clone();
    log.push_str(&transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"a turn past the file line"}})
        ),
        "claude-code",
        &on_top.session,
    ));
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &on_top).unwrap();
    repo.add_all().unwrap();
    repo.commit("a plain turn past the file line").unwrap();
    published_or_refused("through-file-line", &["a turn past the file line"]).unwrap();

    let main_tip = git(&remote, &["rev-parse", "refs/heads/main"]);
    // Another computer of the same account, which holds that session's record (copied, or kept
    // from when its originals were readable) but can't read the snapshot's originals: a merge of
    // the Hub's copy carrying the record past its own line is refused, and nothing is sent.
    let other_home = temp.path().join("other");
    startup_cache::seed(&other_home);
    fs::create_dir_all(other_home.join("credentials")).unwrap();
    fs::copy(
        home.join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        other_home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
    )
    .unwrap();
    let run_other = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &other_home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    assert_success(&run_other(&["clone", "alice/app@secret", "--no-bind"]));
    let theirs = Repo::at(other_home.join("repos/alice/app"));
    theirs
        .git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    theirs
        .git(&["config", "user.name", "Second Computer"])
        .unwrap();
    theirs
        .git(&["config", "user.email", "second@example.invalid"])
        .unwrap();
    theirs
        .git(&["checkout", "-q", "-b", "unreadable", &main_tip])
        .unwrap();
    let plain = meta::Meta::new(
        format!("agit-{}", "4".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let own = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"a plain turn elsewhere"}})
        ),
        "claude-code",
        &plain.session,
    );
    write_snapshot(theirs.root(), &own, &own).unwrap();
    meta::write(theirs.root(), &plain).unwrap();
    theirs.add_all().unwrap();
    theirs.commit("a plain turn elsewhere").unwrap();
    theirs
        .git(&[
            "merge",
            "-q",
            "--no-ff",
            "--no-commit",
            "-s",
            "ours",
            &later,
        ])
        .unwrap();
    let log = format!("{own}{reverted}");
    write_snapshot(theirs.root(), &log, &log).unwrap();
    meta::write(theirs.root(), &plain).unwrap();
    theirs.add_all().unwrap();
    theirs.commit("merge the record back").unwrap();
    let before = everything();
    let refused = run_other(&["--yes", "push", "alice/app@unreadable"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("nothing was sent"),
        "{refused:?}"
    );
    assert_eq!(everything(), before, "the Hub gained nothing");
}

/// A branch the Hub refused as withdrawn stays in the checkout and out of later pushes until it is
/// named again, and `agit status` lists it as set aside for as long as it is. The refusal comes
/// from the preview, before anything is sent, so the Hub keeps the branch where the withdrawal left
/// it. The next push publishes the other branches and leaves the withdrawn one out. An automatic
/// push names its branch but does not ask again, and fails without a request rather than report a
/// push it did not make. A push that names the branch asks again and publishes it once the
/// withdrawal is restored, and so are user tags refused after their branch was already
/// published, even once a later push published the branch without them and local records show it
/// unchanged. Only the Hub accepting a named ref lets it go: a named push whose preview fails
/// leaves it set aside. A client that forgets the refusal, or lets go on being asked, meets it on
/// every push and publishes nothing else; one that never asks again keeps a restored branch, or a
/// refused tag whose branch it never had to set aside, off the Hub for good.
#[test]
fn a_branch_the_hub_withdrew_waits_until_it_is_named_again() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [27; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str], automatic: bool| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args.iter().map(|arg| {
                // An automatic push is the internal entry background spawners run.
                if automatic && *arg == "push" {
                    "__push-automatic"
                } else {
                    *arg
                }
            }))
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    repo.git(&["config", "agit.autoPush", "true"]).unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"], false));
    let turn = |branch: &str, session: char, content: &str| {
        repo.git(&["checkout", "-q", branch]).unwrap();
        let session = meta::Meta::new(
            format!("agit-{}", session.to_string().repeat(40)),
            "claude-code".into(),
            String::new(),
        );
        let log = transcript::wrap_lines(
            &format!(
                "{}\n",
                json!({"type":"user","message":{"role":"user","content":content}})
            ),
            "claude-code",
            &session.session,
        );
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), &session).unwrap();
        repo.add_all().unwrap();
        repo.commit(content).unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    repo.git(&["branch", "kept"]).unwrap();
    repo.git(&["branch", "pulled"]).unwrap();
    let kept = turn("kept", 'b', "kept turn 0");
    let pulled = turn("pulled", 'e', "pulled turn 0");
    assert_success(&run(&["--yes", "push", "alice/app", "--all"], false));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/pulled"]), pulled);

    // The owner withdraws `pulled` on the Hub; both branches gain a turn.
    *hub.withdrawn.lock().unwrap() = Some("refs/heads/pulled".into());
    let kept_next = turn("kept", 'b', "kept turn 1");
    let pulled_next = turn("pulled", 'e', "pulled turn 1");
    let received = hub.posts.load(Ordering::Acquire);
    let refused = run(&["--yes", "push", "alice/app", "--all"], false);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("withdrawn on the Hub, so not published: refs/heads/pulled"),
        "{refused:?}"
    );
    assert_eq!(hub.posts.load(Ordering::Acquire), received);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/pulled"]), pulled);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/kept"]), kept);
    let set_aside = || {
        let status = run(&["status", "--json"], false);
        assert_success(&status);
        let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
        status["result"]["value"]["repositories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|repository| repository["repo"] == "alice/app")
            .unwrap()["set_aside"]
            .clone()
    };
    assert_eq!(set_aside(), json!({"branches": ["pulled"], "error": null}));

    let planned = |from: usize| -> Vec<serde_json::Value> {
        hub.previews.lock().unwrap()[from..]
            .iter()
            .flat_map(|preview| preview["planned_refs"].as_array().unwrap().clone())
            .collect()
    };
    let earlier = hub.previews.lock().unwrap().len();
    let automatic = run(&["--yes", "push", "alice/app@pulled"], true);
    assert!(!automatic.status.success(), "{automatic:?}");
    assert_success(&run(&["--yes", "push", "alice/app", "--all"], false));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/kept"]), kept_next);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/pulled"]), pulled);
    assert!(!planned(earlier).contains(&json!("refs/heads/pulled")));

    // Naming it while the Hub answers nothing about it leaves it set aside: the next push still
    // publishes without it rather than meeting the refusal again.
    hub.previews_unavailable.store(true, Ordering::Release);
    assert!(
        !run(&["--yes", "push", "alice/app@pulled"], false)
            .status
            .success()
    );
    hub.previews_unavailable.store(false, Ordering::Release);
    let earlier = hub.previews.lock().unwrap().len();
    let after = turn("kept", 'b', "kept turn after the unanswered push");
    assert_success(&run(&["--yes", "push", "alice/app", "--all"], false));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/kept"]), after);
    assert!(!planned(earlier).contains(&json!("refs/heads/pulled")));

    // Restored on the Hub: naming the branch asks again and publishes it.
    *hub.withdrawn.lock().unwrap() = None;
    let earlier = hub.previews.lock().unwrap().len();
    assert_success(&run(&["--yes", "push", "alice/app@pulled"], false));
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/pulled"]),
        pulled_next
    );
    assert!(planned(earlier).contains(&json!("refs/heads/pulled")));
    assert_eq!(set_aside(), json!({"branches": [], "error": null}));

    // Only a user tag is refused: its branch publishes, the tag waits for a named push. The tag
    // shares its branch's receive, so a client that does not send the branch alone after that
    // receive is refused keeps the branch off the Hub with it.
    let tagged = turn("kept", 'b', "kept turn 2");
    git(repo.root(), &["tag", "kept-milestone", &tagged]);
    let version = "refs/tags/kept-milestone".to_owned();
    *hub.withdrawn.lock().unwrap() = Some(version.clone());
    let refused = run(&["--yes", "push", "alice/app@kept"], false);
    assert!(!refused.status.success(), "{refused:?}");
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/kept"]), tagged);
    // A push that names no branch publishes the next turn without the tag. Once main is the one
    // last fetched, local records show the branch unchanged, with the set-aside tag in the listing
    // its publication acknowledged.
    let next = turn("kept", 'b', "kept turn 3");
    assert_success(&run(&["--yes", "push", "alice/app", "--all"], false));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/kept"]), next);
    git(
        repo.root(),
        &["update-ref", "refs/remotes/origin/main", "refs/heads/main"],
    );
    assert_success(&run(&["--yes", "push", "alice/app", "--all"], false));
    let unchanged = run(&["--yes", "push", "alice/app", "--all"], false);
    assert_success(&unchanged);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&unchanged.stdout),
        String::from_utf8_lossy(&unchanged.stderr)
    );
    assert!(
        said.contains("unchanged since their acknowledged publication") && said.contains("kept"),
        "{unchanged:?}"
    );
    *hub.withdrawn.lock().unwrap() = None;
    assert_success(&run(&["--yes", "push", "alice/app@kept"], false));
    assert_eq!(git(&remote, &["rev-parse", &version]), tagged);
}

/// A session branch the Hub refused for a reason its later turns do not change stays out of
/// automatic pushes, and a push the person names asks the Hub again. One refusal is a snapshot
/// holding more event entries than the Hub reads: the branch stays out while its tip still holds
/// more than that. The other is a branch built on a session withdrawn on the Hub: it stays out
/// until a named push is accepted. Each refusal is told in its own words, and as a push that
/// changed nothing on the Hub: the Hub turned it down before moving any ref. The next automatic
/// push leaves the branch out before any preview, rather than uploading the whole session again
/// only to meet the same refusal; once the Hub accepts the branch, automatic pushes carry it again.
/// A refusal the Hub can also send after its ref transaction still reads as unconfirmed. A client
/// that forgets the refusal uploads the session on every turn; one that never lets it go keeps a
/// session the Hub now accepts off it for good; one that reads every named refusal as nothing moved
/// would hide a receive the Hub may have applied.
#[test]
fn a_branch_the_hub_refuses_for_good_stays_out_of_automatic_pushes() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [29; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str], automatic: bool| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args.iter().map(|arg| {
                // An automatic push is the internal entry background spawners run.
                if automatic && *arg == "push" {
                    "__push-automatic"
                } else {
                    *arg
                }
            }))
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    repo.git(&["config", "agit.autoPush", "true"]).unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"], false));
    let main = git(&remote, &["rev-parse", "refs/heads/main"]);
    repo.git(&["branch", "big"]).unwrap();
    let session = meta::Meta::new(
        format!("agit-{}", "c".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let mut lines = String::new();
    let mut turn = |content: &str| {
        repo.git(&["checkout", "-q", "big"]).unwrap();
        lines.push_str(&format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":content}})
        ));
        let log = transcript::wrap_lines(&lines, "claude-code", &session.session);
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), &session).unwrap();
        repo.add_all().unwrap();
        repo.commit(content).unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    let text = |output: &std::process::Output| String::from_utf8_lossy(&output.stderr).into_owned();

    // The Hub refuses the receive as it refuses a snapshot past its event-entry limit. Its one
    // event gives the snapshot five entries, over the limit of four the refusal names.
    turn("big turn 0");
    *hub.refuse_moved.lock().unwrap() = vec![("refs/heads/main".into(), main.clone(), None)];
    *hub.refuse_with.lock().unwrap() = Some(
        "ERR HTTP 422 provenance_rejected: refs/heads/publication: session/meta.json unreadable (reserved event topology exceeds the per-push limit of 4 entries)\n",
    );
    let refused = run(&["--yes", "push", "alice/app@big"], true);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        text(&refused).contains(
            "alice/app@big holds more event entries than the Hub accepts (at most 4 in one session snapshot)"
        ),
        "{refused:?}"
    );
    assert!(
        text(&refused).contains("no branch or tag refs were updated"),
        "{refused:?}"
    );
    assert!(!text(&refused).contains("unconfirmed"), "{refused:?}");
    // The Hub's reason, not Git's "failed to push some refs", and no rerun of the same push.
    assert!(
        text(&refused).contains(
            "publication did not complete (HTTP 422 provenance_rejected: refs/heads/publication: session/meta.json unreadable"
        ),
        "{refused:?}"
    );
    assert!(
        !text(&refused).contains("is safe after resolving it"),
        "{refused:?}"
    );
    assert!(hub.refuse_moved.lock().unwrap().is_empty());
    let on_hub = Command::new("git")
        .arg("--git-dir")
        .arg(&remote)
        .args(["rev-parse", "--verify", "--quiet", "refs/heads/big"])
        .output()
        .unwrap();
    assert!(!on_hub.status.success(), "{on_hub:?}");

    // A turn later the branch is larger still: the automatic push asks the Hub nothing.
    turn("big turn 1");
    let previews = hub.previews.lock().unwrap().len();
    let left_out = run(&["--yes", "push", "alice/app@big"], true);
    assert!(!left_out.status.success(), "{left_out:?}");
    assert!(
        text(&left_out).contains("it stays in this checkout and was not pushed"),
        "{left_out:?}"
    );
    assert_eq!(hub.previews.lock().unwrap().len(), previews);

    // The Hub accepts it now. Naming the branch asks again; the automatic push after the next
    // turn carries it.
    let named = turn("big turn 2");
    assert_success(&run(&["--yes", "push", "alice/app@big"], false));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/big"]), named);
    let next = turn("big turn 3");
    assert_success(&run(&["--yes", "push", "alice/app@big"], true));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/big"]), next);

    // A refusal the Hub can also send after its ref transaction leaves the outcome unknown.
    turn("big turn 4");
    *hub.refuse_moved.lock().unwrap() = vec![("refs/heads/big".into(), next.clone(), None)];
    *hub.refuse_with.lock().unwrap() = Some(
        "ERR HTTP 503 service_unavailable: repository commit is awaiting durable mutation reconciliation\n",
    );
    let unknown = run(&["--yes", "push", "alice/app@big"], false);
    assert!(!unknown.status.success(), "{unknown:?}");
    assert!(
        text(&unknown).contains("some ref updates are unconfirmed"),
        "{unknown:?}"
    );

    // Built on a withdrawn session: the Hub refuses the receive, and the branch is set aside as a
    // withdrawn one is until a named push is accepted.
    turn("big turn 5");
    *hub.refuse_moved.lock().unwrap() = vec![("refs/heads/big".into(), next.clone(), None)];
    *hub.refuse_with.lock().unwrap() = Some(
        "ERR HTTP 422 provenance_rejected: this push puts a withdrawn session on a branch; restore the session before publishing it again\n",
    );
    let refused = run(&["--yes", "push", "alice/app@big"], true);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        text(&refused).contains("alice/app@big builds on a session withdrawn on the Hub"),
        "{refused:?}"
    );
    assert!(
        text(&refused).contains("no branch or tag refs were updated"),
        "{refused:?}"
    );
    turn("big turn 6");
    let previews = hub.previews.lock().unwrap().len();
    let left_out = run(&["--yes", "push", "alice/app@big"], true);
    assert!(!left_out.status.success(), "{left_out:?}");
    assert_eq!(hub.previews.lock().unwrap().len(), previews);
    let restored = turn("big turn 7");
    assert_success(&run(&["--yes", "push", "alice/app@big"], false));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/big"]), restored);
    let after = turn("big turn 8");
    assert_success(&run(&["--yes", "push", "alice/app@big"], true));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/big"]), after);
}

/// The end of a session agit launched says, in one line, what became of the turns that launch
/// saved: uploaded, failed and why, or not uploaded and why, and nothing when it saved none. The
/// turns are counted from the launch rather than from the start of the conversation, and a failure
/// is told in its fixed class, never in the Hub's words. The upload runs in the settlement of each
/// turn, a process with no terminal of its own, so an end line that guessed from the settings
/// would call a failed upload uploading, one that counted the branch's turns would claim the turns
/// of earlier launches, one that read only the branch would call a turn whose settlement still
/// waits for its reply never saved, and one that trusted a leftover marker would keep saying a turn
/// is being saved after its settlement died.
#[cfg(unix)]
#[test]
fn the_end_of_a_launched_session_says_what_became_of_its_turns() {
    use std::os::unix::fs::PermissionsExt as _;
    const SID: &str = "dddddddd-0000-4000-8000-000000000004";

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [31; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let work = temp.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let work = work.canonicalize().unwrap();
    let projects = temp
        .path()
        .join(".claude/projects")
        .join(agit::domain::store::slug_for(&work));
    fs::create_dir_all(&projects).unwrap();
    let transcript = projects.join(format!("{SID}.jsonl"));
    let turn = |n: usize| {
        let cwd = work.to_string_lossy();
        format!(
            "{}\n{}\n",
            json!({"type":"user","sessionId":SID,"cwd":cwd,"uuid":format!("u{n}"),
                "timestamp":format!("2026-11-02T00:00:{n:02}.000Z"),
                "message":{"role":"user","content":format!("synthetic prompt {n}")}}),
            json!({"type":"assistant","sessionId":SID,"cwd":cwd,"uuid":format!("a{n}"),
                "timestamp":format!("2026-11-02T00:00:{n:02}.500Z"),
                "message":{"role":"assistant","stop_reason":"end_turn",
                    "content":[{"type":"text","text":format!("synthetic answer {n}")}]}}),
        )
    };
    // The runtime agit launches adds the turn it is handed and settles it as Claude Code's Stop
    // hook does, then exits.
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let next = temp.path().join("next-turn");
    fs::write(
        bin.join("claude"),
        "#!/bin/sh\nif [ -s \"$AGIT_TEST_NEXT\" ]; then\n  cat \"$AGIT_TEST_NEXT\" >> \"$AGIT_TEST_TRANSCRIPT\"\n  : > \"$AGIT_TEST_NEXT\"\n  printf '%s' \"$AGIT_TEST_STOP\" | \"$AGIT_TEST_BIN\" hooks settle --runtime claude-code\nfi\nif [ -n \"$AGIT_TEST_EXIT_GATE\" ]; then\n  : > \"$AGIT_TEST_STOPPED\"\n  while [ -e \"$AGIT_TEST_EXIT_GATE\" ]; do sleep 0.05; done\nfi\n",
    )
    .unwrap();
    fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = vec![bin.clone()];
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let path = std::env::join_paths(path).unwrap();
    let stop =
        json!({"session_id":SID,"cwd":work,"transcript_path":transcript,"hook_event_name":"Stop"});
    let command = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(&work)
            .env("PATH", &path)
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_YES", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env("AGIT_SECRETS_KEYSTORE", "file")
            .env("AGIT_TEST_NEXT", &next)
            .env("AGIT_TEST_TRANSCRIPT", &transcript)
            .env("AGIT_TEST_STOP", stop.to_string())
            .env("AGIT_TEST_BIN", env!("CARGO_BIN_EXE_agit"))
            .stdin(Stdio::null())
            .args(args);
        command
    };
    let agit = |args: &[&str]| {
        let output = command(args).output().unwrap();
        assert_success(&output);
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    repo.git(&["config", "agit.autoPush", "true"]).unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    agit(&["push", "alice/app@main"]);
    let main = git(&remote, &["rev-parse", "refs/heads/main"]);
    fs::write(&transcript, format!("{}{}", turn(1), turn(2))).unwrap();
    agit(&[
        "import",
        SID,
        "--from",
        "claude-code",
        "--into",
        "alice/app@work",
        "--independent",
    ]);
    // Each launch adds what it is handed, at most one turn; its end line is the one line agit
    // writes after it.
    let launch = |added: String, finish_before_exit: bool| {
        fs::write(&next, added).unwrap();
        let output = if finish_before_exit {
            let gate = tempfile::NamedTempFile::new_in(temp.path()).unwrap();
            let stopped = temp.path().join("runtime-stopped");
            let _ = fs::remove_file(&stopped);
            let mut child = command(&["resume", "alice/app@work"])
                .env("AGIT_TEST_EXIT_GATE", gate.path())
                .env("AGIT_TEST_STOPPED", &stopped)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(60);
            while !stopped.exists() {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "runtime ended before Stop"
                );
                assert!(Instant::now() < deadline, "runtime did not reach Stop");
                thread::sleep(Duration::from_millis(25));
            }
            stop_requests::finish(&mut command(&[]), &home, "claude-code", SID);
            drop(gate);
            let output = child.wait_with_output().unwrap();
            assert_success(&output);
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        } else {
            agit(&["resume", "alice/app@work"])
        };
        let lines: Vec<_> = output
            .lines()
            .filter(|line| line.starts_with("agit: "))
            .map(str::to_owned)
            .collect();
        assert!(lines.len() <= 1, "{output}");
        lines.into_iter().next()
    };

    assert_eq!(
        launch(turn(3), true).as_deref(),
        Some("agit: saved 1 turn of this conversation and uploaded it to alice/app.")
    );
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/work"]),
        published_form(
            &repo,
            "work",
            &git(repo.root(), &["rev-parse", "refs/heads/work"])
        )
    );
    assert_eq!(launch(String::new(), false), None);

    // The Hub refuses the upload as one past its event-entry limit.
    *hub.refuse_moved.lock().unwrap() = vec![("refs/heads/main".into(), main, None)];
    *hub.refuse_with.lock().unwrap() = Some(
        "ERR HTTP 422 provenance_rejected: refs/heads/publication: session/meta.json unreadable (reserved event topology exceeds the per-push limit of 4 entries)\n",
    );
    assert_eq!(
        launch(turn(4), true).as_deref(),
        Some(
            "agit: saved 1 turn of this conversation on this computer; the upload to alice/app failed: the session is larger than the Hub accepts, so later turns of it stay on this computer; `agit push alice/app@work` asks the Hub again."
        )
    );
    let previews = hub.previews.lock().unwrap().len();
    assert_eq!(
        launch(turn(5), true).as_deref(),
        Some(
            "agit: saved 1 turn of this conversation on this computer; not uploaded: the session is larger than the Hub accepts, so later turns of it stay on this computer; pushing it yourself asks the Hub again."
        )
    );
    assert_eq!(hub.previews.lock().unwrap().len(), previews);

    let store = agit::domain::store::Store::at(home.join("store"));
    let queue = agit::domain::stop_requests::for_session(&store, "claude-code", SID);
    let failed_publications = queue.pending().unwrap();
    agit(&["config", "--repo", "alice/app", "push.auto", "false"]);
    assert_eq!(
        launch(turn(6), true).as_deref(),
        Some(
            "agit: saved 1 turn of this conversation on this computer; not uploaded: automatic upload is off for this repository."
        )
    );
    assert!(
        queue
            .pending()
            .unwrap()
            .iter()
            .all(|id| failed_publications.contains(id))
    );

    // The last turn's reply is written after its Stop, so its settlement waits for the reply apart
    // from the runtime, which ends first. Until the turn is on its branch, the end says it is
    // still being saved.
    let last = turn(7);
    let (prompt, reply) = last.split_once('\n').unwrap();
    let before = git(repo.root(), &["rev-parse", "refs/heads/work"]);
    assert_eq!(
        launch(format!("{prompt}\n"), false).as_deref(),
        Some("agit: the last turn of this conversation is still being saved.")
    );
    let settling: Vec<_> = fs::read_dir(home.join("projects/uploads/settling"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(settling.len(), 1, "{settling:?}");
    let marker = &settling[0];
    fs::OpenOptions::new()
        .append(true)
        .open(&transcript)
        .unwrap()
        .write_all(reply.as_bytes())
        .unwrap();
    // The settlement removes its marker once the turn is on its branch; it runs apart from this
    // process, so the wait for it is bounded.
    let deadline = Instant::now() + Duration::from_secs(60);
    while marker.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!marker.exists(), "the settlement kept its marker");
    stop_requests::finish(&mut command(&[]), &home, "claude-code", SID);
    assert_ne!(git(repo.root(), &["rev-parse", "refs/heads/work"]), before);

    // A settlement that ended without removing its marker, as one that crashed does, leaves the
    // end saying nothing about a turn being saved, and its marker goes.
    let mut ended = Command::new("true").spawn().unwrap();
    let pid = ended.id();
    ended.wait().unwrap();
    fs::write(marker, json!({ "pid": pid }).to_string()).unwrap();
    assert_eq!(launch(String::new(), false), None);
    assert!(!marker.exists());

    // A queued Stop remains visible before a worker can acquire it; admission is not a save.
    let owner = queue.try_own().unwrap().unwrap();
    let before = git(repo.root(), &["rev-parse", "refs/heads/work"]);
    assert_eq!(
        launch(turn(8), false).as_deref(),
        Some("agit: a save for this conversation is pending; `agit status` shows its progress.")
    );
    assert_eq!(git(repo.root(), &["rev-parse", "refs/heads/work"]), before);
    drop(owner);
    stop_requests::finish(&mut command(&[]), &home, "claude-code", SID);
    assert_ne!(git(repo.root(), &["rev-parse", "refs/heads/work"]), before);
}

/// A conversation from a folder that doesn't upload by itself is not uploaded by an automatic
/// push, whichever path recorded its branch and whatever the checkout's own setting says; the
/// person's own push still uploads it. A client that judged only the checkout's setting would
/// upload what the folder keeps back.
/// An off the person sets for a destination before its checkout exists on this computer holds
/// once the checkout is created, whatever spelling named it: a folder bound to upload into it
/// leaves automatic upload off, and an automatic push of a saved conversation sends nothing.
/// Turning it on without a checkout says which step creates one, and a record that can't be read
/// keeps automatic upload off for every destination without its own setting. An implementation
/// that refused the off for want of a checkout, let a later checkout inherit around it, matched
/// only the exact spelling, or read a damaged record as "no record" would upload here.
#[test]
fn an_off_set_before_the_checkout_exists_holds_after_it_is_created() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [37; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    // A stand-in `claude`, so binding a folder for automatic upload finds a runtime to capture.
    let bin = temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("claude"), "#!/bin/sh\nexit 0\n").unwrap();
    fs::write(bin.join("claude.cmd"), "@exit /b 0\r\n").unwrap();
    let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("PATH", &path)
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let setting = |repository: &str| {
        let out = run(&["--json", "config", "--repo", repository, "push.auto"]);
        assert_success(&out);
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        value["result"]["value"]["setting"].clone()
    };
    // The destination exists on the Hub; this computer has no checkout of it.
    let checkout = home.join("repos/alice/app");
    let repo = Repo::init(&checkout).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    fs::remove_dir_all(&checkout).unwrap();
    assert_success(&run(&["config", "push.auto", "true"]));

    let on = run(&["config", "--repo", "alice/app", "push.auto", "true"]);
    assert_eq!(on.status.code(), Some(4), "{on:?}");
    assert!(
        String::from_utf8_lossy(&on.stderr).contains("`agit clone alice/app`"),
        "{on:?}"
    );
    assert_success(&run(&[
        "config",
        "--repo",
        "alice/App",
        "push.auto",
        "false",
    ]));
    assert_eq!(setting("alice/app")["effective"], "false");
    assert!(!checkout.exists());

    // A folder bound to upload into it creates the checkout and leaves the person's off in place.
    let folder = temp.path().join("folder");
    fs::create_dir(&folder).unwrap();
    let folder = folder.canonicalize().unwrap();
    let bound = run(&[
        "--yes",
        "project",
        "bind",
        folder.to_str().unwrap(),
        "--repo",
        "alice/app",
        "--history",
        "none",
        "--auto-upload",
    ]);
    assert_success(&bound);
    assert!(
        String::from_utf8_lossy(&bound.stdout)
            .contains("automatic upload into alice/app stays off"),
        "{bound:?}"
    );
    let repo = Repo::open(&checkout).expect("the bind created the checkout");
    assert_eq!(repo.auto_push_override().unwrap(), None);
    assert_eq!(setting("alice/app")["effective"], "false");

    // A conversation saved there is not uploaded automatically.
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    repo.git(&["checkout", "-q", "-b", "kept"]).unwrap();
    let mut session = meta::Meta::new(
        format!("agit-{}", "e".repeat(40)),
        "claude-code".into(),
        folder.to_string_lossy().into_owned(),
    );
    session.runtime_instances = vec!["019a0000-0000-7000-8000-00000000e0e0".into()];
    let log = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"stays here"}})
        ),
        "claude-code",
        &session.session,
    );
    storage::write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    repo.add_all().unwrap();
    repo.commit("stays here").unwrap();
    let posts = hub.posts.load(Ordering::Acquire);
    let refused = || {
        let automatic = run(&["__push-automatic", "alice/app@kept"]);
        assert!(!automatic.status.success(), "{automatic:?}");
        assert!(
            String::from_utf8_lossy(&automatic.stderr)
                .contains("automatic publication is disabled for this repository"),
            "{automatic:?}"
        );
        assert_eq!(hub.posts.load(Ordering::Acquire), posts);
        assert!(
            git(&remote, &["show-ref"])
                .lines()
                .all(|line| !line.ends_with("refs/heads/kept"))
        );
    };
    refused();

    // A record that can't be read keeps automatic upload off where nothing else decides it.
    fs::write(
        home.join("preferences/automatic-upload-off.json"),
        "not a record",
    )
    .unwrap();
    refused();

    // Once the checkout exists, another spelling reaches its own setting rather than a record
    // beside it, which its setting would outrank.
    fs::remove_file(home.join("preferences/automatic-upload-off.json")).unwrap();
    assert_success(&run(&[
        "config",
        "--repo",
        "alice/app",
        "push.auto",
        "true",
    ]));
    assert_success(&run(&[
        "config",
        "--repo",
        "alice/APP",
        "push.auto",
        "false",
    ]));
    assert_eq!(repo.auto_push_override().unwrap(), Some(false));
    assert_eq!(setting("alice/app")["effective"], "false");
}

#[test]
fn an_automatic_push_leaves_out_a_conversation_its_folder_keeps_back() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [31; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run_env = |args: &[&str], automatic: bool, vars: &[(&str, &str)]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .envs(vars.iter().copied())
            .stdin(Stdio::null())
            .args(args.iter().map(|arg| {
                // An automatic push is the internal entry background spawners run.
                if automatic && *arg == "push" {
                    "__push-automatic"
                } else {
                    *arg
                }
            }))
            .output()
            .unwrap()
    };
    let run = |args: &[&str], automatic: bool| run_env(args, automatic, &[]);
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"], false));

    // The folder is bound without automatic upload; the checkout's own setting is on.
    let folder = temp.path().join("folder");
    fs::create_dir(&folder).unwrap();
    let folder = folder.canonicalize().unwrap();
    assert_success(&run(
        &[
            "--yes",
            "project",
            "bind",
            folder.to_str().unwrap(),
            "--repo",
            "alice/app",
            "--history",
            "none",
        ],
        false,
    ));
    repo.git(&["config", "agit.autoPush", "true"]).unwrap();
    repo.git(&["checkout", "-q", "-b", "kept"]).unwrap();
    let mut session = meta::Meta::new(
        format!("agit-{}", "d".repeat(40)),
        "codex".into(),
        folder.to_string_lossy().into_owned(),
    );
    session.runtime_instances = vec!["019a0000-0000-7000-8000-00000000d0d0".into()];
    let log = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"kept back"}})
        ),
        "claude-code",
        &session.session,
    );
    storage::write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    repo.add_all().unwrap();
    repo.commit("kept back").unwrap();

    // The internal entry, run by hand, is an automatic push: held to the folder, and nothing more.
    let posts = hub.posts.load(Ordering::Acquire);
    let automatic = run(&["__push-automatic", "alice/app@kept"], false);
    assert!(!automatic.status.success(), "{automatic:?}");
    assert!(
        String::from_utf8_lossy(&automatic.stderr).contains(
            "`alice/app@kept` is not uploaded automatically: the folder it ran in left it out, or doesn't upload by itself"
        ),
        "{automatic:?}"
    );
    assert_eq!(hub.posts.load(Ordering::Acquire), posts);
    assert!(
        git(&remote, &["show-ref"])
            .lines()
            .all(|line| !line.ends_with("refs/heads/kept"))
    );

    // The variable background children carry doesn't make a push automatic: the person's push of
    // the branch goes through.
    assert_success(&run_env(
        &["--yes", "push", "alice/app@kept"],
        false,
        &[("AGIT_AUTO_PUSH", "1")],
    ));
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/kept"]),
        published_form(&repo, "kept", &git(repo.root(), &["rev-parse", "kept"]))
    );

    // A session the person dropped from the folder goes only where a push names its branch.
    const DROPPED: &str = "019a0000-0000-7000-8000-00000000d0d1";
    repo.git(&["checkout", "-q", "-b", "dropped", "main"])
        .unwrap();
    session.session = format!("agit-{}", "f".repeat(40));
    session.runtime_instances = vec![DROPPED.into()];
    let log = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"dropped"}})
        ),
        "claude-code",
        &session.session,
    );
    storage::write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    repo.add_all().unwrap();
    repo.commit("dropped").unwrap();
    for entry in fs::read_dir(home.join("projects")).unwrap() {
        let path = entry.unwrap().path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let mut policy: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            policy["auto_upload"] = json!(true);
            policy["excluded"]
                .as_array_mut()
                .unwrap()
                .push(json!(format!("codex:{DROPPED}")));
            fs::write(&path, serde_json::to_vec(&policy).unwrap()).unwrap();
        }
    }
    let unnamed = run(&["--yes", "push", "alice/app", "--all"], false);
    assert_success(&unnamed);
    assert!(
        String::from_utf8_lossy(&unnamed.stdout)
            .contains("skipping dropped (its folder left it out)"),
        "{unnamed:?}"
    );
    assert!(
        git(&remote, &["show-ref"])
            .lines()
            .all(|line| !line.ends_with("refs/heads/dropped"))
    );
    assert_success(&run(&["--yes", "push", "alice/app@dropped"], false));
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/dropped"]),
        published_form(
            &repo,
            "dropped",
            &git(repo.root(), &["rev-parse", "dropped"])
        )
    );
}

/// Automatic upload into a public repository is switched on by an explicit answer from anyone: a
/// terminal, the menu bar's consent naming that repository, or `--yes` from any session, an
/// agent's included. Each row names an entry point, the destination's audience, whether `--yes`
/// was given and whether a terminal is attached. A switch-on nobody answered is refused and leaves
/// automatic upload off; user-wide or destination-less switches stay allowed, but an automatic push
/// into a public repository that nobody switched on is refused before upload. A switch-on answered
/// with no person present is recorded and listed for the menu bar to tell the person; one a person
/// answered is not. A gate that refused an agent's `--yes` would block what the person allowed; a
/// gate only at the entry points would let an inherited user preference publish publicly. The dry
/// run the menu bar asks first names the audience, so its question can say the repository is public. Choosing "On", or inheriting an enabled preference, in a first checkout's
/// menu at a terminal records the same enrollment as `--auto-push=true` there; a menu that only
/// stored the switch would leave every later automatic upload refused.
#[cfg(unix)]
#[test]
fn automatic_upload_into_a_public_repository_is_switched_on_by_an_explicit_answer() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [28; 32]);
    let sign_in = |home: &Path| {
        startup_cache::seed(home);
        save_at(
            &home
                .join("credentials")
                .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
            &HubCredential {
                account_id: Some("account-1".into()),
                username: "alice".into(),
                email: None,
                hub: Some(hub.base.clone()),
                access_token: "synthetic-access".into(),
                refresh_token: "synthetic-refresh".into(),
                access_expires_at: "2099-01-01T00:00:00Z".into(),
                refresh_expires_at: "2099-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
    };
    sign_in(&home);
    let project = temp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    // A folder's automatic upload needs a runtime whose hooks capture its turns; a stand-in
    // `claude` first on the search path keeps the rows from depending on what the machine running
    // them has installed.
    let runtimes = temp.path().join("runtimes");
    fs::create_dir_all(&runtimes).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let claude = runtimes.join("claude");
        fs::write(&claude, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let search_path = std::env::join_paths(std::iter::once(runtimes.clone()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let run_in = |home: &Path, args: &[&str], automatic: bool| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .env("PATH", &search_path)
            .current_dir(temp.path())
            .env("AGIT_HOME", home)
            .env("CODEX_HOME", home.join("codex"))
            .env("CLAUDE_CONFIG_DIR", home.join("claude"))
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args.iter().map(|arg| {
                // An automatic push is the internal entry background spawners run.
                if automatic && *arg == "push" {
                    "__push-automatic"
                } else {
                    *arg
                }
            }));
        command.output().unwrap()
    };
    let run = |args: &[&str], automatic: bool| run_in(&home, args, automatic);
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(
        &["new", "alice/app", "-b", "work", "--no-launch"],
        false,
    ));
    assert_success(&run(&["--yes", "push", "alice/app@main"], false));
    let work = home.join("worktrees/alice/app/work");
    let enrollment = repo.root().join(".git/agit/privacy-auto-consent.json");
    let unattended = home.join("notices/public-switch-on.json");
    // A terminal with no agent session: the person typing the command. When `answer` is given,
    // it is typed once the automatic-upload menu is drawn.
    let run_terminal = |home: &Path, args: &[&str], answer: Option<&str>| {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_agit"));
        builder.env_clear_local();
        for (name, value) in git_command(temp.path()).get_envs() {
            if let Some(value) = value {
                builder.env(name, value);
            }
        }
        builder.env("AGIT_HOME", home);
        builder.env("CODEX_HOME", home.join("codex"));
        builder.env("CLAUDE_CONFIG_DIR", home.join("claude"));
        builder.env("AGIT_HUB_URL", &hub.base);
        builder.env("AGIT_TUI", "0");
        builder.env("AGIT_USE_SYSTEM_GIT", "1");
        builder.env("AGIT_SECRETS_KEYSTORE", "file");
        builder.env("TERM", "xterm");
        builder.cwd(temp.path());
        builder.args(args);
        let mut child = pair.slave.spawn_command(builder).unwrap();
        drop(pair.slave);
        let mut keyboard = pair.master.take_writer().unwrap();
        let mut reader = pair.master.try_clone_reader().unwrap();
        let (sender, chunks) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(count) = reader.read(&mut buffer) {
                if count == 0 || sender.send(buffer[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut answer = answer;
        let mut screen = String::new();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            while let Ok(chunk) = chunks.try_recv() {
                screen.push_str(&String::from_utf8_lossy(&chunk));
            }
            if let Some(keys) = answer
                && screen.contains("Automatically push settled turns")
            {
                keyboard.write_all(keys.as_bytes()).unwrap();
                keyboard.flush().unwrap();
                answer = None;
            }
            if let Some(status) = child.try_wait().unwrap() {
                assert!(answer.is_none(), "agit {args:?} never asked: {screen}");
                break status.success();
            }
            assert!(
                Instant::now() < deadline,
                "agit {args:?} waited at a terminal: {screen}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    };
    let effective = |home: &Path| {
        let out = run_in(
            home,
            &["--json", "config", "--repo", "alice/app", "push.auto"],
            false,
        );
        assert_success(&out);
        let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        value["result"]["value"]["setting"]["effective"] == "true"
    };
    let project_dir = project.to_str().unwrap();
    let repo_switch: &[&str] = &["config", "--repo", "alice/app", "push.auto", "true"];
    let clone_switch: &[&str] = &["clone", "alice/app", "--auto-push=true"];
    let bind_switch: &[&str] = &[
        "project",
        "bind",
        project_dir,
        "--repo",
        "alice/app",
        "--history",
        "none",
        "--auto-upload",
    ];
    let repo_consent: &[&str] = &[
        "config",
        "--repo",
        "alice/app",
        "push.auto",
        "true",
        "--public-consent",
        "alice/app",
    ];
    let repo_consent_other: &[&str] = &[
        "config",
        "--repo",
        "alice/app",
        "push.auto",
        "true",
        "--public-consent",
        "alice/other",
    ];
    let bind_consent: &[&str] = &[
        "project",
        "bind",
        project_dir,
        "--repo",
        "alice/app",
        "--history",
        "none",
        "--auto-upload",
        "--public-consent",
        "alice/app",
    ];
    let user_switch: &[&str] = &["config", "push.auto", "true"];
    let init_switch: &[&str] = &["init", "fresh", "--no-bind", "--auto-push=true"];
    let menu_clone: &[&str] = &["clone", "alice/app"];
    const ON: &str = "\x1b[B\r";
    const INHERIT: &str = "\r";
    const ESCAPE: &str = "\x1b";
    const QUIT: &str = "q";
    struct Row<'a> {
        entry: &'a [&'a str],
        audience: &'static str,
        yes: bool,
        terminal: bool,
        /// Keys typed at the automatic-upload menu of a first checkout in a fresh home.
        menu: Option<&'static str>,
        /// The user preference the menu offers to inherit is on.
        inherits_on: bool,
        /// The menu records the person's enrollment of the public destination.
        enrolls: bool,
        switched_on: bool,
        /// Whether an automatic push from the main checkout then publishes.
        publishes: Option<bool>,
    }
    let row = |entry, audience, yes, terminal, switched_on, publishes| Row {
        entry,
        audience,
        yes,
        terminal,
        menu: None,
        inherits_on: false,
        enrolls: false,
        switched_on,
        publishes,
    };
    let menu = |keys, audience, inherits_on, enrolls, publishes| Row {
        entry: menu_clone,
        audience,
        yes: false,
        terminal: true,
        menu: Some(keys),
        inherits_on,
        enrolls,
        switched_on: true,
        publishes,
    };
    let rows = [
        row(repo_switch, "public", false, false, false, None),
        row(repo_switch, "public", true, false, true, Some(true)),
        row(repo_switch, "public", false, true, true, Some(true)),
        row(repo_switch, "private", false, false, true, Some(true)),
        row(clone_switch, "public", false, false, false, None),
        row(clone_switch, "public", true, false, true, None),
        row(clone_switch, "private", false, false, true, None),
        row(bind_switch, "public", true, false, true, None),
        // The menu bar's click, outside any agent session, consents for the repository it names
        // and enrolls it as a terminal answer does; consent naming another repository answers
        // nothing.
        row(repo_consent, "public", false, false, true, Some(true)),
        row(repo_consent_other, "public", false, false, false, None),
        // The menu bar passes --yes for the bind's own question; the consent answers the public one.
        row(bind_consent, "public", true, false, true, None),
        row(user_switch, "public", true, false, true, Some(false)),
        row(init_switch, "public", false, false, true, None),
        menu(ON, "public", false, true, Some(true)),
        menu(INHERIT, "public", true, true, Some(true)),
        menu(ON, "private", false, false, None),
        // A cancelled menu is not an answer: the inherited preference stays the user's, and
        // nothing enrolls the public destination, so the next automatic upload is refused.
        menu(ESCAPE, "public", true, false, Some(false)),
        menu(QUIT, "public", true, false, Some(false)),
    ];
    for (index, row) in rows.into_iter().enumerate() {
        let Row {
            entry,
            audience,
            yes,
            terminal,
            menu,
            inherits_on,
            enrolls,
            switched_on,
            publishes,
        } = row;
        let case = format!(
            "{entry:?} {audience} yes={yes} terminal={terminal} menu={menu:?} inherits_on={inherits_on}"
        );
        repo.git(&["config", "--local", "--unset-all", "agit.autoPush"])
            .ok();
        assert_success(&run(&["config", "--unset", "push.auto"], false));
        let _ = fs::remove_file(&enrollment);
        let _ = fs::remove_file(&unattended);
        *hub.visibility.lock().unwrap() = audience;

        if let Some(keys) = menu {
            // A first checkout is where the menu is asked; the main checkout already exists.
            let fresh = temp.path().join(format!("fresh-{index}"));
            sign_in(&fresh);
            if inherits_on {
                assert_success(&run_in(&fresh, &["config", "push.auto", "true"], false));
            }
            assert!(run_terminal(&fresh, entry, Some(keys)), "{case}");
            assert_eq!(effective(&fresh), switched_on, "{case}");
            assert_eq!(
                fresh
                    .join("repos/alice/app/.git/agit/privacy-auto-consent.json")
                    .exists(),
                enrolls,
                "{case}"
            );
            if let Some(publishes) = publishes {
                let branch = format!("menu-{index}");
                git(
                    &fresh.join("repos/alice/app"),
                    &["config", "http.userAgent", TRANSPORT_USER_AGENT],
                );
                assert_success(&run_in(
                    &fresh,
                    &["new", "alice/app", "-b", &branch, "--no-launch"],
                    false,
                ));
                let work = fresh.join("worktrees/alice/app").join(&branch);
                fs::write(work.join("README.md"), format!("Revision {index}")).unwrap();
                git(
                    &work,
                    &[
                        "-c",
                        "user.name=Source Writer",
                        "-c",
                        "user.email=source@example.invalid",
                        "commit",
                        "-am",
                        "Revise file",
                    ],
                );
                let local = git(&work, &["rev-parse", "HEAD"]);
                hub.posts.store(0, Ordering::Release);
                let pushed = run_in(
                    &fresh,
                    &["--json", "push", &format!("alice/app@{branch}")],
                    true,
                );
                assert_eq!(pushed.status.success(), publishes, "{case}: {pushed:?}");
                let published = git(&remote, &["for-each-ref", &format!("refs/heads/{branch}")]);
                if publishes {
                    assert_eq!(
                        git(&remote, &["rev-parse", &format!("refs/heads/{branch}")]),
                        published_form(&Repo::at(&fresh.join("repos/alice/app")), &branch, &local)
                    );
                } else {
                    assert!(
                        format!(
                            "{}{}",
                            String::from_utf8_lossy(&pushed.stdout),
                            String::from_utf8_lossy(&pushed.stderr)
                        )
                        .contains("is not switched on;"),
                        "{case}: {pushed:?}"
                    );
                    assert_eq!(hub.posts.load(Ordering::Acquire), 0, "{case}");
                    assert_eq!(published, "", "{case}");
                }
            }
            continue;
        }

        let mut args = Vec::new();
        if yes {
            args.push("--yes");
        }
        args.extend_from_slice(entry);
        if terminal {
            assert_eq!(run_terminal(&home, &args, None), switched_on, "{case}");
        } else {
            let out = run(&args, false);
            assert_eq!(out.status.success(), switched_on, "{case}: {out:?}");
            if !switched_on {
                assert!(
                    String::from_utf8_lossy(&out.stderr).contains("needs a yes: run"),
                    "{case}: {out:?}"
                );
            }
        }
        // Only a public switch-on that enrolls a destination, answered with nobody at a terminal
        // or in the menu bar, is told; a user-wide or destination-less switch enrolls none.
        let enrolls = entry != user_switch && entry != init_switch;
        let told = switched_on
            && enrolls
            && audience == "public"
            && !terminal
            && !entry.contains(&"--public-consent");
        assert_eq!(
            fs::read_to_string(&unattended).is_ok_and(|text| text.contains("alice/app")),
            told,
            "{case}"
        );
        if entry[0] != "init" {
            assert_eq!(effective(&home), switched_on, "{case}");
        }

        if let Some(publishes) = publishes {
            fs::write(work.join("README.md"), format!("Revision {index}")).unwrap();
            git(&work, &["commit", "-am", "Revise file"]);
            let local = git(&work, &["rev-parse", "HEAD"]);
            let before = git(&remote, &["for-each-ref", "refs/heads/work"]);
            hub.posts.store(0, Ordering::Release);
            let pushed = run(&["--json", "push", "alice/app@work"], true);
            assert_eq!(pushed.status.success(), publishes, "{case}: {pushed:?}");
            if publishes {
                assert_eq!(
                    git(&remote, &["rev-parse", "refs/heads/work"]),
                    published_form(&repo, "work", &local)
                );
            } else {
                assert!(
                    format!(
                        "{}{}",
                        String::from_utf8_lossy(&pushed.stdout),
                        String::from_utf8_lossy(&pushed.stderr)
                    )
                    .contains("is not switched on;"),
                    "{case}: {pushed:?}"
                );
                assert_eq!(hub.posts.load(Ordering::Acquire), 0, "{case}");
                assert_eq!(git(&remote, &["for-each-ref", "refs/heads/work"]), before);
            }
        }
    }

    // An agent may switch a public upload on itself, with the menu bar's flag or `--yes`: it is
    // switched on and enrolled, and listed as unattended for the menu bar to tell the person.
    repo.git(&["config", "--local", "--unset-all", "agit.autoPush"])
        .ok();
    let _ = fs::remove_file(&enrollment);
    *hub.visibility.lock().unwrap() = "public";
    let mut inside = Command::new(env!("CARGO_BIN_EXE_agit"));
    inside.env_clear_local();
    for (name, value) in git_command(temp.path()).get_envs() {
        if let Some(value) = value {
            inside.env(name, value);
        }
    }
    let inside = inside
        .current_dir(temp.path())
        .env("AGIT_HOME", &home)
        .env("CODEX_HOME", home.join("codex"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("AGIT_HUB_URL", &hub.base)
        .env("CI", "1")
        .env("AGIT_TUI", "0")
        .env("AGIT_USE_SYSTEM_GIT", "1")
        .env("AGIT_SECRETS_KEYSTORE", "file")
        .env("AGIT_SESSION", "alice/app@work")
        .stdin(Stdio::null())
        .args(repo_consent)
        .output()
        .unwrap();
    assert_success(&inside);
    assert!(effective(&home));
    assert!(enrollment.exists());
    let listed = run(&["--json", "project", "list"], false);
    assert_success(&listed);
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(
        listed["result"]["value"]["public_switched_on_unattended"][0]["repository"], "alice/app",
        "{listed}"
    );

    // After the menu bar's own question, which for a repository it did not know to be public was
    // not the public one, its `--yes` does not switch a public upload on: agit asks for the public
    // consent, so the person sees the public question before anything uploads.
    repo.git(&["config", "--local", "--unset-all", "agit.autoPush"])
        .ok();
    let _ = fs::remove_file(&enrollment);
    let mut asked = Command::new(env!("CARGO_BIN_EXE_agit"));
    asked.env_clear_local();
    for (name, value) in git_command(temp.path()).get_envs() {
        if let Some(value) = value {
            asked.env(name, value);
        }
    }
    let asked = asked
        .current_dir(temp.path())
        .env("AGIT_HOME", &home)
        .env("CODEX_HOME", home.join("codex"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("AGIT_HUB_URL", &hub.base)
        .env("CI", "1")
        .env("AGIT_TUI", "0")
        .env("AGIT_USE_SYSTEM_GIT", "1")
        .env("AGIT_SECRETS_KEYSTORE", "file")
        .env("AGIT_MENUBAR_ASKED", "1")
        .stdin(Stdio::null())
        .arg("--yes")
        .args(repo_switch)
        .output()
        .unwrap();
    assert_eq!(asked.status.code(), Some(8), "{asked:?}");
    assert!(!effective(&home));
    assert!(!enrollment.exists());

    let mut probe = vec!["--json"];
    probe.extend_from_slice(bind_switch);
    probe.push("--dry-run");
    let probe = run(&probe, false);
    assert_success(&probe);
    let probe: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
    assert_eq!(
        probe["result"]["value"]["repository_visibility"], "public",
        "{probe}"
    );
}

/// A session branch that moved on the Hub while this checkout settled its own turn is refused
/// with the divergence and the commands that resolve it, piped and at a terminal. At a terminal
/// the stopped stage ends its own row: a progress display that leaves its last row open puts the
/// error on the stage's row, where a reader of that row sees only that the stage stopped.
/// Keeping both is one step (#403):
/// - Piped, the hint leaves it to the person.
/// - At a terminal the push asks, default no, and `--yes` doesn't answer that question.
/// - `--keep-both` publishes this checkout's line as `work-local` and leaves the Hub's `work` as it
///   was; it refuses, sending nothing, on a branch that hasn't diverged.
#[test]
fn diverged_session_branch_names_the_divergence_and_next_commands() {
    let temp = tempfile::tempdir().unwrap();
    let desktop = temp.path().join("desktop");
    let laptop = temp.path().join("laptop");
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [29; 32]);
    let sign_in = |home: &Path| {
        startup_cache::seed(home);
        save_at(
            &home
                .join("credentials")
                .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
            &HubCredential {
                account_id: Some("account-1".into()),
                username: "alice".into(),
                email: None,
                hub: Some(hub.base.clone()),
                access_token: "synthetic-access".into(),
                refresh_token: "synthetic-refresh".into(),
                access_expires_at: "2099-01-01T00:00:00Z".into(),
                refresh_expires_at: "2099-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
    };
    sign_in(&desktop);
    sign_in(&laptop);
    let run_in = |home: &Path, args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in git_command(temp.path()).get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", home)
            .env("CODEX_HOME", home.join("codex"))
            .env("CLAUDE_CONFIG_DIR", home.join("claude"))
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&desktop.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run_in(
        &desktop,
        &["new", "alice/app", "-b", "work", "--no-launch"],
    ));
    assert_success(&run_in(&desktop, &["--yes", "push", "alice/app@main"]));
    assert_success(&run_in(&desktop, &["--yes", "push", "alice/app@work"]));
    assert_success(&run_in(&laptop, &["clone", "alice/app@work", "--no-bind"]));
    let laptop_repo = laptop.join("repos/alice/app");
    git(
        &laptop_repo,
        &["config", "http.userAgent", TRANSPORT_USER_AGENT],
    );
    let laptop_work = laptop.join("worktrees/alice/app/work");

    let desktop_work = desktop.join("worktrees/alice/app/work");
    fs::write(desktop_work.join("README.md"), "Desktop turn").unwrap();
    git(&desktop_work, &["commit", "-am", "Desktop turn"]);
    assert_success(&run_in(&desktop, &["push", "alice/app@work"]));
    let hub_tip = git(&remote, &["rev-parse", "refs/heads/work"]);
    git(&laptop_work, &["config", "user.name", "Source Writer"]);
    git(
        &laptop_work,
        &["config", "user.email", "source@example.invalid"],
    );
    fs::write(laptop_work.join("NOTES.md"), "Laptop turn").unwrap();
    git(&laptop_work, &["add", "NOTES.md"]);
    git(
        &laptop_work,
        &["-c", "commit.gpgsign=false", "commit", "-m", "Laptop turn"],
    );
    let explains = |output: &str| {
        for expected in [
            "error remote branch work has diverged from this checkout",
            "local unpublished commits are kept",
            "keep both: `agit push alice/app@work --keep-both` publishes this checkout's line as work-local, beside the Hub's",
            &format!(
                "`agit fetch alice/app`, then `agit merge alice/app@{} --into alice/app@work`",
                &hub_tip[..12]
            ),
        ] {
            assert!(output.contains(expected), "{expected}: {output}");
        }
    };
    let refused = run_in(&laptop, &["push", "alice/app@work"]);
    assert!(!refused.status.success(), "{refused:?}");
    explains(&String::from_utf8_lossy(&refused.stderr));
    // Nobody at a terminal to ask: keeping both is the person's to choose.
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("→ if the user wants to keep both:"),
        "{refused:?}"
    );

    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    const ASKED: &str = "Publish this checkout's line as alice/app@work-local (";
    // Runs `args` at a terminal, answering the keep-both question with Enter (its default, no)
    // when it is asked; returns whether it succeeded, the screen, and whether it asked.
    let at_terminal = |args: &[&str]| {
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut builder = CommandBuilder::new(env!("CARGO_BIN_EXE_agit"));
        builder.env_clear_local();
        for (name, value) in git_command(temp.path()).get_envs() {
            if let Some(value) = value {
                builder.env(name, value);
            }
        }
        builder.env("AGIT_HOME", &laptop);
        builder.env("CODEX_HOME", laptop.join("codex"));
        builder.env("CLAUDE_CONFIG_DIR", laptop.join("claude"));
        builder.env("AGIT_HUB_URL", &hub.base);
        builder.env("AGIT_TUI", "0");
        builder.env("AGIT_USE_SYSTEM_GIT", "1");
        builder.env("AGIT_SECRETS_KEYSTORE", "file");
        builder.env("TERM", "xterm");
        builder.cwd(temp.path());
        builder.args(args);
        let mut child = pair.slave.spawn_command(builder).unwrap();
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut writer = pair.master.take_writer().unwrap();
        let (sender, chunks) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(count) = reader.read(&mut buffer) {
                if count == 0 || sender.send(buffer[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut screen = Vec::new();
        let mut asked = false;
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            while let Ok(chunk) = chunks.try_recv() {
                screen.extend(chunk);
            }
            if !asked && String::from_utf8_lossy(&screen).contains(ASKED) {
                asked = true;
                writer.write_all(b"\r").unwrap();
                writer.flush().unwrap();
            }
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "push waited at a terminal: {}",
                String::from_utf8_lossy(&screen)
            );
            thread::sleep(Duration::from_millis(20));
        };
        thread::sleep(Duration::from_millis(200));
        while let Ok(chunk) = chunks.try_recv() {
            screen.extend(chunk);
        }
        let screen = String::from_utf8_lossy(&screen)
            .replace("\u{1b}[2K", "")
            .replace("\u{1b}[31m", "")
            .replace("\u{1b}[39m", "");
        (status.success(), screen, asked)
    };
    let (succeeded, screen, asked) = at_terminal(&["push", "alice/app@work"]);
    assert!(!succeeded, "{screen}");
    explains(&screen);
    assert!(!screen.contains("if the user wants"), "{screen}");
    let stopped = screen
        .lines()
        .find(|row| row.contains("Reading remote history and session modes — stopped"))
        .unwrap_or_else(|| panic!("{screen}"));
    assert!(!stopped.contains("error"), "{screen}");
    // Asked, and declined by default: nothing is forked or sent.
    assert!(asked, "{screen}");
    let local_branch = |name: &str| {
        Command::new("git")
            .args([
                "-C",
                laptop_repo.to_str().unwrap(),
                "rev-parse",
                "--verify",
                "--quiet",
            ])
            .arg(format!("refs/heads/{name}"))
            .status()
            .unwrap()
            .success()
    };
    let hub_branch = |name: &str| {
        Command::new("git")
            .args([
                "--git-dir",
                remote.to_str().unwrap(),
                "rev-parse",
                "--verify",
                "--quiet",
            ])
            .arg(format!("refs/heads/{name}"))
            .status()
            .unwrap()
            .success()
    };
    assert!(!local_branch("work-local") && !hub_branch("work-local"));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work"]), hub_tip);
    // `--yes` answers the push's own questions, never this one.
    let (succeeded, screen, asked) = at_terminal(&["--yes", "push", "alice/app@work"]);
    assert!(!succeeded && !asked, "{screen}");
    explains(&screen);
    assert!(!local_branch("work-local") && !hub_branch("work-local"));
    // A preview publishes nothing, so it neither asks to keep both nor forks.
    let (_, screen, asked) = at_terminal(&["push", "alice/app@work", "--dry-run"]);
    assert!(!asked, "{screen}");
    assert!(
        !screen.contains("published this checkout's line"),
        "{screen}"
    );
    assert!(!local_branch("work-local") && !hub_branch("work-local"));

    // Asked for, keeping both publishes this checkout's line beside the Hub's and leaves it be.
    let kept = run_in(&laptop, &["push", "alice/app@work", "--keep-both"]);
    assert_success(&kept);
    let said = String::from_utf8_lossy(&kept.stdout);
    // With nothing asked, the branch it creates is named before anything is published.
    let named = said
        .find("keeping both: this checkout's line goes up as alice/app@work-local (")
        .expect("the kept branch is named first");
    assert!(
        said[named..].contains("), and work stays as the Hub has it")
            && said
                .find("published this checkout's line")
                .is_some_and(|done| named < done),
        "{kept:?}"
    );
    assert!(
        said.contains("published this checkout's line as alice/app@work-local (")
            && said.contains(
                "; work stays as the Hub has it. To continue from your line: `agit resume alice/app@work-local`"
            ),
        "{kept:?}"
    );
    assert!(hub_branch("work-local"), "{kept:?}");
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work"]), hub_tip);
    // A branch the Hub's copy didn't move away from has nothing to keep beside it.
    let tip = git(&remote, &["rev-parse", "refs/heads/work-local"]);
    let again = run_in(&laptop, &["push", "alice/app@work-local", "--keep-both"]);
    assert!(!again.status.success(), "{again:?}");
    assert!(
        String::from_utf8_lossy(&again.stderr).contains(
            "work-local hasn't diverged from the Hub, so there is nothing to keep beside it; `agit push alice/app@work-local` pushes it"
        ),
        "{again:?}"
    );
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work-local"]), tip);
    assert!(!local_branch("work-local-2") && !hub_branch("work-local-2"));
}

/// An automatic upload the Hub refuses because the conversation also continued on another
/// computer is told, and stays told: its record names the class, the next turn's end says it in
/// the class's own words, and `agit status` lists the branch with the command that shows what to
/// do, in text and in JSON, whatever page of sessions it shows; `project list --json`, which the
/// menu bar polls, carries the same list. Another conversation's successful upload in the same
/// folder hides none of it, and is not told the failure. The refusal repeats on every turn, so an
/// implementation that classed it as one the next turn gets past, read one last result for the
/// whole folder, listed only the rows of the page, or gave the menu bar a list of its own would
/// leave this conversation's turns on this computer with nothing said, or said differently.
#[cfg(unix)]
#[test]
fn an_upload_refused_as_diverged_is_told_at_the_turns_end_and_in_status() {
    const SID: &str = "eeeeeeee-0000-4000-8000-000000000005";
    const OTHER: &str = "ffffffff-0000-4000-8000-000000000006";

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [32; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let work = temp.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let work = work.canonicalize().unwrap();
    let projects = temp
        .path()
        .join(".claude/projects")
        .join(agit::domain::store::slug_for(&work));
    fs::create_dir_all(&projects).unwrap();
    let transcript = |session: &str| projects.join(format!("{session}.jsonl"));
    let add_turn = |session: &str, n: usize| {
        let cwd = work.to_string_lossy();
        let records = format!(
            "{}\n{}\n",
            json!({"type":"user","sessionId":session,"cwd":cwd,"uuid":format!("{session}-u{n}"),
                "timestamp":format!("2026-11-02T00:00:{n:02}.000Z"),
                "message":{"role":"user","content":format!("synthetic prompt {n}")}}),
            json!({"type":"assistant","sessionId":session,"cwd":cwd,"uuid":format!("{session}-a{n}"),
                "timestamp":format!("2026-11-02T00:00:{n:02}.500Z"),
                "message":{"role":"assistant","stop_reason":"end_turn",
                    "content":[{"type":"text","text":format!("synthetic answer {n}")}]}}),
        );
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(transcript(session))
            .unwrap()
            .write_all(records.as_bytes())
            .unwrap();
    };
    let agit = |args: &[&str], input: Option<String>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in git_command(temp.path()).get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        let mut child = command
            .current_dir(&work)
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_YES", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env("AGIT_SECRETS_KEYSTORE", "file")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(args)
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(input.unwrap_or_default().as_bytes())
            .unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert_success(&output);
        output
    };
    // A turn's end in Claude Code: its Stop hook, which settles the turn and uploads it.
    let stop = |session: &str| {
        let output = agit(
            &["hooks", "settle", "--runtime", "claude-code"],
            Some(
                json!({"session_id":session,"cwd":work,"transcript_path":transcript(session),
                    "hook_event_name":"Stop"})
                .to_string(),
            ),
        );
        let mut recovery = Command::new(env!("CARGO_BIN_EXE_agit"));
        recovery.env_clear_local();
        for (name, value) in git_command(temp.path()).get_envs() {
            if let Some(value) = value {
                recovery.env(name, value);
            }
        }
        recovery
            .current_dir(&work)
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env("AGIT_SECRETS_KEYSTORE", "file");
        stop_requests::finish(&mut recovery, &home, "claude-code", session);
        String::from_utf8(output.stdout).unwrap()
    };

    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    repo.git(&["config", "agit.autoPush", "true"]).unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    agit(&["push", "alice/app@main"], None);
    for (session, branch) in [(SID, "alice/app@work"), (OTHER, "alice/app@other")] {
        add_turn(session, 1);
        agit(
            &[
                "import",
                session,
                "--from",
                "claude-code",
                "--into",
                branch,
                "--independent",
            ],
            None,
        );
    }
    agit(&["push", "alice/app@work"], None);

    // The conversation goes on on another computer, whose turn the Hub now holds.
    let hub_tip = git(&remote, &["rev-parse", "refs/heads/work"]);
    let tree = git(&remote, &["rev-parse", &format!("{hub_tip}^{{tree}}")]);
    let elsewhere = git(
        &remote,
        &[
            "-c",
            "user.name=Source Writer",
            "-c",
            "user.email=source@example.invalid",
            "commit-tree",
            &tree,
            "-p",
            &hub_tip,
            "-m",
            "A turn on another computer",
        ],
    );
    git(&remote, &["update-ref", "refs/heads/work", &elsewhere]);

    add_turn(SID, 2);
    assert!(!stop(SID).contains("systemMessage"));
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/work"]), elsewhere);
    // The other conversation in this folder uploads, and is not told this one's failure.
    add_turn(OTHER, 2);
    assert!(!stop(OTHER).contains("systemMessage"));
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/other"]),
        published_form(
            &repo,
            "other",
            &git(repo.root(), &["rev-parse", "refs/heads/other"])
        )
    );

    add_turn(SID, 3);
    let said = stop(SID);
    let message: serde_json::Value =
        serde_json::from_str(said.lines().next().unwrap_or_default()).unwrap_or_default();
    assert_eq!(
        message["systemMessage"],
        "agit: the last automatic upload to alice/app failed: this conversation also continued on another computer, so the Hub has turns this computer doesn't; turns here stay on this computer: `agit push alice/app@work --keep-both` keeps both, and `agit push alice/app@work` shows how to merge them instead.",
        "{said}"
    );

    let status = agit(&["status"], None);
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(
        shown.contains("uploads that didn't go through")
            && shown.contains(
                "alice/app@work: this conversation also continued on another computer, so the Hub has turns this computer doesn't"
            )
            && shown.contains("`agit push alice/app@work`")
            && !shown.contains("alice/app@other:"),
        "{shown}"
    );
    // Past the last page of sessions, the list is the same.
    let status = agit(&["status", "--json", "--offset", "1000"], None);
    let value =
        &serde_json::from_slice::<serde_json::Value>(&status.stdout).unwrap()["result"]["value"];
    assert_eq!(value["sessions"]["items"], json!([]), "{value}");
    // Read by a program, the push that keeps both is the user's to ask for. What the push said is
    // there too, for `agit status` alone.
    let items = value["uploads_not_through"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{value}");
    let mut item = items[0].clone();
    let said = item["said"].take();
    assert!(
        said.as_str().is_some_and(
            |said| said.starts_with("remote branch work has diverged from this checkout")
        ),
        "{value}"
    );
    item.as_object_mut().unwrap().remove("said");
    assert_eq!(
        item,
        json!({
            "target": "alice/app@work",
            "state": "failed",
            "reason": "diverged",
            "description": "this conversation also continued on another computer, so the Hub has turns this computer doesn't; turns here stay on this computer; if the user wants to keep both: `agit push alice/app@work --keep-both`, and `agit push alice/app@work` shows how to merge them instead",
            "command": "agit push alice/app@work",
        }),
        "{value}"
    );
    let listed = agit(&["project", "list", "--json"], None);
    let listed =
        &serde_json::from_slice::<serde_json::Value>(&listed.stdout).unwrap()["result"]["value"];
    assert_eq!(
        listed["uploads_not_through"], value["uploads_not_through"],
        "{listed}"
    );
}

// Failure observations project metadata only; a concurrent worker can change it between reads.
fn project_stop_timeout_snapshot(
    home: &Path,
    work: &Path,
    session: &str,
    observed: Option<&str>,
    refs: &std::collections::BTreeSet<String>,
    upload_path: &dyn Fn(&str) -> PathBuf,
) -> String {
    use agit::domain::stop_requests::Phase;
    use sha2::{Digest as _, Sha256};
    use std::collections::{BTreeMap, BTreeSet};

    const RECORD_LIMIT: u64 = 64 * 1024;
    const ENTRY_LIMIT: usize = 1024;
    const OUTPUT_LIMIT: usize = 8 * 1024;
    type Record = Result<(Vec<u8>, serde_json::Value), &'static str>;

    fn canonical_id(id: &str) -> bool {
        uuid::Uuid::parse_str(id).is_ok_and(|parsed| parsed.to_string() == id)
    }

    fn io_status(error: std::io::Error) -> &'static str {
        if error.kind() == std::io::ErrorKind::NotFound {
            "missing"
        } else {
            "unreadable"
        }
    }

    fn read(path: &Path) -> Record {
        let metadata = fs::symlink_metadata(path).map_err(io_status)?;
        if !metadata.file_type().is_file() {
            return Err("wrong_type");
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            options.custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
            );
        }
        let file = options.open(path).map_err(io_status)?;
        let opened = file.metadata().map_err(io_status)?;
        if !opened.is_file() {
            return Err("wrong_type");
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            if opened.file_attributes()
                & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
                != 0
            {
                return Err("wrong_type");
            }
        }
        if metadata.len() > RECORD_LIMIT || opened.len() > RECORD_LIMIT {
            return Err("oversized");
        }
        let mut bytes = Vec::new();
        file.take(RECORD_LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(io_status)?;
        if bytes.len() as u64 > RECORD_LIMIT {
            return Err("oversized");
        }
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| "malformed")?;
        if !value.is_object() {
            return Err("malformed");
        }
        Ok((bytes, value))
    }

    fn envelope(path: &Path, id: &str) -> Record {
        let record = read(path)?;
        let value = &record.1;
        if value["version"] != 1 {
            return Err("unsupported_version");
        }
        if value["id"].as_str().is_none() {
            return Err("malformed");
        }
        if value["id"] != id {
            return Err("identity_mismatch");
        }
        if value["payload"]["authority"]["runtime"].as_str().is_none()
            || value["payload"]["authority"]["session"].as_str().is_none()
        {
            return Err("malformed");
        }
        Ok(record)
    }

    fn status(record: &Record) -> &'static str {
        match record {
            Ok(_) => "present",
            Err(reason) => reason,
        }
    }

    let queue = home.join("store.stop-requests").join(format!(
        "project-{}",
        hex::encode(Sha256::digest(work.as_os_str().as_encoded_bytes()))
    ));
    let mut directory_status = "complete";
    let mut ids = BTreeSet::new();
    let entries = match fs::symlink_metadata(&queue) {
        Ok(metadata) if metadata.file_type().is_dir() => fs::read_dir(&queue),
        Ok(_) => {
            directory_status = "wrong_type";
            Err(std::io::ErrorKind::InvalidInput.into())
        }
        Err(error) => Err(error),
    };
    match entries {
        Ok(entries) => {
            for (index, entry) in entries.take(ENTRY_LIMIT + 1).enumerate() {
                if index == ENTRY_LIMIT {
                    directory_status = "entry_limit";
                    break;
                }
                let Ok(entry) = entry else {
                    directory_status = "unreadable";
                    continue;
                };
                let path = entry.path();
                if !matches!(
                    path.extension().and_then(|s| s.to_str()),
                    Some("json" | "done")
                ) {
                    continue;
                }
                if let Some(id) = path.file_stem().and_then(|s| s.to_str())
                    && canonical_id(id)
                {
                    ids.insert(id.to_owned());
                } else {
                    directory_status = "invalid_name";
                }
            }
        }
        Err(error) if directory_status == "complete" => {
            directory_status = if error.kind() == std::io::ErrorKind::NotFound {
                "missing"
            } else {
                "unreadable"
            };
        }
        Err(_) => {}
    }

    let claim = read(
        &home
            .join("store/claude-code")
            .join(format!("{session}.json")),
    );
    let mut target = observed.map(str::to_owned);
    let branch = match &claim {
        Err(_) => "unobserved",
        Ok((_, value)) => match value.get("branch") {
            None | Some(serde_json::Value::Null) => "absent",
            Some(serde_json::Value::String(branch))
                if gix::refs::FullName::try_from(format!("refs/heads/{branch}")).is_ok() =>
            {
                target.get_or_insert_with(|| branch.clone());
                "present_valid"
            }
            Some(_) => "present_invalid",
        },
    };
    let mut output = format!(
        "non_atomic=true; directory={directory_status}; claim={}; claim_branch={branch}",
        status(&claim)
    );
    let mut unclassified = BTreeMap::<&str, usize>::new();
    let mut matched = 0;
    let mut output_limited = false;
    let mut adoptions = BTreeMap::<String, Record>::new();
    for id in ids {
        let records = [
            envelope(&queue.join(format!("{id}.json")), &id),
            envelope(&queue.join(format!("{id}.done")), &id),
        ];
        let matches = |record: &Record| {
            record.as_ref().is_ok_and(|(_, value)| {
                value["payload"]["authority"]["runtime"] == "claude-code"
                    && value["payload"]["authority"]["session"] == session
            })
        };
        for record in &records {
            if let Err(reason) = record
                && *reason != "missing"
            {
                *unclassified.entry(reason).or_default() += 1;
            }
        }
        if !records.iter().any(&matches) {
            continue;
        }
        let pair = match (&records[0], &records[1]) {
            (Ok((left, _)), Ok((right, _))) if left == right => "equal",
            (Ok(_), Ok(_)) => "conflicting",
            _ => "incomplete",
        };
        let state = read(&queue.join(format!("{id}.state")));
        let mut row = format!(
            "; request={id} json={} done={} pair={pair} state={}",
            status(&records[0]),
            status(&records[1]),
            status(&state)
        );
        match &state {
            Err("missing") => row.push_str(" phase=unobserved reader_default=accepted"),
            Ok((_, value)) => {
                let phase = serde_json::from_value::<Phase>(value["phase"].clone());
                let digest = value["request_sha256"].as_str();
                let tip = match phase.as_ref() {
                    Ok(Phase::Saving { parent }) => parent.as_deref(),
                    Ok(
                        Phase::Saved { tip, .. }
                        | Phase::Publishing { tip, .. }
                        | Phase::Published { tip, .. },
                    ) => Some(tip.as_str()),
                    Ok(Phase::Blocked { tip, .. }) => tip.as_deref(),
                    _ => None,
                };
                if value.as_object().is_none_or(|fields| fields.len() != 3)
                    || digest
                        .is_none_or(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
                    || phase.is_err()
                    || tip.is_some_and(|s| {
                        !matches!(s.len(), 40 | 64) || !s.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                {
                    row.push_str(" progress=malformed");
                } else if value["version"] != 1 {
                    row.push_str(" progress=unsupported_version");
                } else if let Ok(phase) = phase {
                    let (tag, reason) = match phase {
                        Phase::Accepted => ("accepted", None),
                        Phase::Saving { .. } => ("saving", None),
                        Phase::Saved { .. } => ("saved", None),
                        Phase::Publishing { .. } => ("publishing", None),
                        Phase::Published { .. } => ("published", None),
                        Phase::Blocked { reason, .. } => ("blocked", Some(reason)),
                    };
                    row.push_str(&format!(" phase={tag}"));
                    if let Some(reason) = reason
                        && let Ok(reason) = serde_json::to_string(&reason)
                    {
                        row.push_str(&format!(" reason={reason}"));
                    }
                }
                for (name, record) in ["json", "done"].into_iter().zip(&records) {
                    if let Ok((bytes, _)) = record {
                        row.push_str(&format!(
                            " {name}_digest_match={}",
                            digest == Some(hex::encode(Sha256::digest(bytes)).as_str())
                        ));
                    }
                }
            }
            Err(_) => {}
        }
        for (name, record) in ["json", "done"].into_iter().zip(&records) {
            if !matches(record) {
                continue;
            }
            let Ok((_, value)) = record else { continue };
            let project = &value["payload"]["project"];
            row.push_str(&format!(
                " {name}_root_match={}",
                project["root"]
                    .as_str()
                    .is_some_and(|root| Path::new(root) == work)
            ));
            let Some(generation) = project["generation"].as_str().filter(|id| canonical_id(id))
            else {
                let category = if project["generation"].is_null() {
                    "missing"
                } else {
                    "malformed"
                };
                row.push_str(&format!(" {name}_generation={category}"));
                continue;
            };
            let adoption = adoptions
                .entry(generation.to_owned())
                .or_insert_with(|| read(&queue.join(format!("{generation}.adoption"))));
            row.push_str(&format!(" {name}_adoption={}", status(adoption)));
            if let Ok((_, value)) = adoption {
                let tag = value["state"]["state"].as_str();
                let request = value["state"]["request"].as_str();
                row.push_str(&format!(
                    " adoption_version_supported={} adoption_id_match={}",
                    value["version"] == 1,
                    value["id"] == generation
                ));
                if !matches!(tag, Some("accepting" | "planned" | "adopted"))
                    || (tag != Some("accepting") && request.is_none_or(|id| !canonical_id(id)))
                {
                    row.push_str(" adoption_fields=malformed");
                } else if let Some(tag) = tag {
                    row.push_str(&format!(" adoption_state={tag}"));
                    if tag != "accepting" {
                        // A failed declaration can remove the birth ref before a claim exists.
                        let planned = &value["state"]["claim"];
                        if request == Some(id.as_str())
                            && planned["session"] == session
                            && let Some(branch) = planned["branch"].as_str()
                        {
                            target.get_or_insert_with(|| branch.to_owned());
                        }
                        row.push_str(&format!(
                            " adoption_request_match={}",
                            request == Some(id.as_str())
                        ));
                    }
                }
            }
        }
        if output.len() + row.len() + 512 > OUTPUT_LIMIT {
            output_limited = true;
            break;
        }
        output.push_str(&row);
        matched += 1;
    }
    let (git_ref, upload) = match target {
        Some(branch) => {
            let upload = match read(&upload_path(&branch)) {
                Err("missing") => "absent",
                Ok((_, value)) if value["state"] == "started" => "started",
                Ok((_, value))
                    if matches!(value["state"].as_str(), Some("uploaded" | "failed")) =>
                {
                    "terminal"
                }
                _ => "unreadable",
            };
            (
                if refs.contains(&branch) {
                    "present"
                } else {
                    "absent"
                },
                upload,
            )
        }
        None => ("unknown", "unknown"),
    };
    output.push_str(&format!(
        "; git_ref={git_ref}; upload_file={upload}; matched_observed={matched}; unclassified={unclassified:?}; output_limited={output_limited}; absence_is_not_nonadmission=true"
    ));
    output
}

/// An automatic upload the Hub didn't answer is settled by what the Hub holds, and one that did
/// not land is tried again by the folder's own worker at its time, by the same entry and gates as
/// its first try, up to the tip it failed at:
/// - a push the Hub took before its answer was lost is recorded as uploaded and not sent again;
/// - one cut off before the Hub took anything is retried once its time comes, with no turn,
///   command or daemon to start it, and a turn settled after the failure is not in the retry;
/// - one that waited out another upload of the repository preparing is retried the same way, and
///   so is one the Hub turned away while another write to the repository held it, told as
///   someone else writing rather than a Hub that didn't answer;
/// - one the Hub refused (403) is never retried, and one dropped after the failure goes with its
///   record and is never tried again;
/// - one whose worker is gone before its next try, as when the computer was off, is started by the
///   folder's next agit command once it is due, and uploads;
/// - one the person pushes before its next try is recorded as uploaded, listed as uploaded, and no
///   longer told as the folder's failed upload;
/// - one whose folder is turned off before its next try is not tried again: nothing of it is sent
///   once its time comes.
///
/// A worker that pushed a landed upload again would send it twice; one that waited for a trigger
/// would leave the retry to the next turn; one that published the branch's tip would send a turn
/// nobody's turn-end upload judged; one that retried a refusal or a dropped conversation would
/// send what the Hub or the person turned down.
#[test]
fn an_automatic_upload_the_hub_did_not_answer_is_tried_again_by_its_folder() {
    const LANDED: &str = "aaaaaaaa-0000-4000-8000-00000000000a";
    const RETRIED: &str = "bbbbbbbb-0000-4000-8000-00000000000b";
    const REFUSED: &str = "cccccccc-0000-4000-8000-00000000000c";
    const DROPPED: &str = "dddddddd-0000-4000-8000-00000000000d";
    const WAITED: &str = "eeeeeeee-0000-4000-8000-00000000000e";
    const CONTENDED: &str = "ffffffff-0000-4000-8000-00000000000f";
    const PUSHED: &str = "cdcdcdcd-0000-4000-8000-0000000000cd";
    const ASLEEP: &str = "efefefef-0000-4000-8000-0000000000ef";
    const TURNED_OFF: &str = "abababab-0000-4000-8000-0000000000ab";
    const START: i64 = 1_900_000_000;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [33; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    // The clock every agit process here reads, the folder's detached worker included.
    let clock = temp.path().join("clock");
    fs::write(&clock, START.to_string()).unwrap();
    let work = temp.path().join("work with spaces");
    fs::create_dir_all(&work).unwrap();
    let work = work.canonicalize().unwrap();
    let projects = temp
        .path()
        .join(".claude/projects")
        .join(agit::domain::store::slug_for(&work));
    fs::create_dir_all(&projects).unwrap();
    let transcript = |session: &str| projects.join(format!("{session}.jsonl"));
    let add_turn = |session: &str, prompt: &str| {
        let cwd = work.to_string_lossy();
        let records = format!(
            "{}\n{}\n",
            json!({"type":"user","sessionId":session,"cwd":cwd,"uuid":format!("{session}-u1"),
                "timestamp":"2026-11-02T00:00:01.000Z",
                "message":{"role":"user","content":prompt}}),
            json!({"type":"assistant","sessionId":session,"cwd":cwd,"uuid":format!("{session}-a1"),
                "timestamp":"2026-11-02T00:00:01.500Z",
                "message":{"role":"assistant","stop_reason":"end_turn",
                    "content":[{"type":"text","text":"synthetic answer"}]}}),
        );
        fs::write(transcript(session), records).unwrap();
    };
    let invoke = |args: &[&str], input: Option<String>, envs: &[(&str, &str)]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in git_command(temp.path()).get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        let mut child = command
            .current_dir(&work)
            .env("AGIT_HOME", &home)
            .env("CODEX_HOME", temp.path().join(".codex"))
            .env("AGIT_HUB_URL", &hub.base)
            .env("AGIT_TEST_CLOCK_FILE", &clock)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env("AGIT_SECRETS_KEYSTORE", "file")
            .envs(envs.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(args)
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(input.unwrap_or_default().as_bytes())
            .unwrap();
        drop(stdin);
        child.wait_with_output().unwrap()
    };
    let agit = |args: &[&str], input: Option<String>, envs: &[(&str, &str)]| {
        let output = invoke(args, input, envs);
        assert_success(&output);
        output
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    repo.git(&["config", "agit.autoPush", "true"]).unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    agit(&["--yes", "push", "alice/app@main"], None, &[]);
    agit(
        &[
            "--yes",
            "project",
            "bind",
            work.to_str().unwrap(),
            "--repo",
            "alice/app",
            "--history",
            "none",
        ],
        None,
        &[],
    );
    let policy = |change: &dyn Fn(&mut serde_json::Value)| {
        for entry in fs::read_dir(home.join("projects")).unwrap() {
            let path = entry.unwrap().path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let mut policy: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                change(&mut policy);
                fs::write(&path, serde_json::to_vec(&policy).unwrap()).unwrap();
            }
        }
    };
    policy(&|policy| policy["auto_upload"] = json!(true));

    let digest = |value: &str| {
        use sha2::Digest as _;
        hex::encode(sha2::Sha256::digest(value.as_bytes()))[..24].to_owned()
    };
    let upload_path = |branch: &str| {
        home.join("projects/uploads")
            .join(digest("alice/app"))
            .join(format!("{}.json", digest(branch)))
    };
    let record = |branch: &str| -> Option<serde_json::Value> {
        serde_json::from_slice(&fs::read(upload_path(branch)).ok()?).ok()
    };
    let branches = || -> std::collections::BTreeSet<String> {
        git(
            repo.root(),
            &["for-each-ref", "--format=%(refname:short)", "refs/heads/"],
        )
        .lines()
        .map(str::to_owned)
        .collect()
    };
    let on_hub = |branch: &str| {
        git(
            &remote,
            &[
                "for-each-ref",
                "--format=%(objectname)",
                &format!("refs/heads/{branch}"),
            ],
        )
    };
    // The folder's worker runs detached from the Stop hook that starts it, so its outcome is
    // waited for, within a bound.
    let wait_with_diagnostic =
        |what: &str, done: &dyn Fn() -> bool, diagnostic: &dyn Fn() -> String| {
            let deadline = Instant::now() + Duration::from_secs(90);
            while !done() {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {what}{}",
                    diagnostic()
                );
                thread::sleep(Duration::from_millis(50));
            }
        };
    let wait = |what: &str, done: &dyn Fn() -> bool| wait_with_diagnostic(what, done, &String::new);
    // A conversation's first turn ends: its Stop hook hands it to the folder's worker, which
    // captures it on a branch of its own and uploads it.
    let upload = |session: &str, prompt: &str, envs: &[(&str, &str)]| -> String {
        let before = branches();
        add_turn(session, prompt);
        let stopped = agit(
            &["hooks", "settle", "--runtime", "claude-code"],
            Some(
                json!({"session_id":session,"cwd":work,"transcript_path":transcript(session),
                    "hook_event_name":"Stop"})
                .to_string(),
            ),
            envs,
        );
        let found = std::cell::RefCell::new(None);
        let branch_wait = format!(
            "the conversation's branch for Stop {session}; hook stdout: {}; hook stderr: {}",
            String::from_utf8_lossy(&stopped.stdout),
            String::from_utf8_lossy(&stopped.stderr),
        );
        let diagnostic = |branch: Option<&str>| {
            format!(
                "; Stop metadata: {}",
                project_stop_timeout_snapshot(
                    &home,
                    &work,
                    session,
                    branch,
                    &branches(),
                    &upload_path
                )
            )
        };
        wait_with_diagnostic(
            &branch_wait,
            &|| {
                *found.borrow_mut() = branches().difference(&before).next().cloned();
                found.borrow().is_some()
            },
            &|| diagnostic(None),
        );
        let branch = found.into_inner().unwrap();
        wait_with_diagnostic(
            &format!("the upload outcome for Stop {session} on {branch}"),
            &|| record(&branch).is_some_and(|record| record["state"] != "started"),
            &|| diagnostic(Some(&branch)),
        );
        branch
    };

    // Explicit intent must return while an uploader holds both locks. Naming a dropped
    // conversation admits only that one; a sweep still leaves the other dropped one out.
    const QUEUED_NAMED: &str = "acacacac-0000-4000-8000-000000000001";
    const QUEUED_SWEEP: &str = "acacacac-0000-4000-8000-000000000002";
    const QUEUED_DROP: &str = "acacacac-0000-4000-8000-000000000003";
    for (id, title) in [
        (QUEUED_NAMED, "named request"),
        (QUEUED_SWEEP, "swept request"),
        (QUEUED_DROP, "left dropped"),
    ] {
        add_turn(id, title);
    }
    policy(&|policy| {
        policy["excluded"] = json!([
            format!("claude-code:{QUEUED_NAMED}"),
            format!("claude-code:{QUEUED_DROP}")
        ]);
        policy["earlier"] = json!([format!("claude-code:{QUEUED_SWEEP}")]);
    });
    let project_state = home.join("projects").join(digest(&work.to_string_lossy()));
    let hold = |extension: &str| {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(project_state.with_extension(extension))
            .unwrap();
        fs2::FileExt::lock_exclusive(&file).unwrap();
        file
    };
    let requests = project_state.with_extension("save-requests");
    let receipt = |id: &str| -> Option<serde_json::Value> {
        let entries = fs::read_dir(&requests).ok()?;
        entries
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "result"))
            .filter_map(|entry| {
                serde_json::from_slice::<serde_json::Value>(&fs::read(entry.path()).ok()?).ok()
            })
            .find(|value| value["session_id"] == id)
    };
    // A Stop whose worker cannot start must return before a policy lock is released. Its
    // retained work has an explicit recovery path without a new turn or detached folder worker.
    const STOP_RECOVERED: &str = "acacacac-0000-4000-8000-000000000006";
    add_turn(STOP_RECOVERED, "recover stopped turn");
    drop(hold("capture"));
    let marker = home.join("layout-v1.complete");
    let prepared = fs::read(&marker).unwrap();
    fs::remove_file(&marker).unwrap();
    let refused = invoke(
        &["hooks", "settle", "--runtime", "claude-code"],
        Some(
            json!({"session_id": STOP_RECOVERED, "cwd": work,
            "transcript_path": transcript(STOP_RECOVERED), "hook_event_name": "Stop"})
            .to_string(),
        ),
        &[("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")],
    );
    assert!(!refused.status.success(), "{refused:?}");
    assert!(String::from_utf8_lossy(&refused.stderr).contains("this Stop was not queued"));
    assert!(!marker.exists(), "the project hook prepared storage inline");
    assert!(
        !project_state
            .with_extension("pending")
            .join(digest(&format!("claude-code:{STOP_RECOVERED}")))
            .exists()
    );
    fs::write(&marker, prepared).unwrap();
    let unrelated_index = temp
        .path()
        .join(".claude/projects/-elsewhere/memory/MEMORY.md");
    fs::create_dir_all(unrelated_index.parent().unwrap()).unwrap();
    let personal_memory = "# Memory\n\nPersonal notes.\n";
    let legacy_memory = format!(
        "{personal_memory}\n<!-- agit:memory:begin alice/app@old -->\nshared notes\n<!-- agit:memory:end -->\n"
    );
    let own_index = projects.join("memory/MEMORY.md");
    fs::create_dir_all(own_index.parent().unwrap()).unwrap();
    fs::write(&own_index, &legacy_memory).unwrap();
    fs::write(&unrelated_index, &legacy_memory).unwrap();
    let swept = home.join("memory-swept");
    let _ = fs::remove_file(&swept);
    let before = branches();
    let policy_lock = hold("lock");
    let (send, receive) = std::sync::mpsc::channel();
    let stopped = thread::scope(|scope| {
        scope.spawn(|| {
            let output = agit(
                &["hooks", "settle"],
                Some(
                    json!({
                        "session_id": STOP_RECOVERED,
                        "transcript_path": transcript(STOP_RECOVERED),
                        "cwd": work,
                        "hook_event_name": "Stop",
                    })
                    .to_string(),
                ),
                &[("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")],
            );
            send.send(output).unwrap();
        });
        let returned = receive.recv_timeout(Duration::from_secs(15)).ok();
        drop(policy_lock);
        returned
    })
    .expect("Stop must not drain queued work when its worker cannot start");
    let notice: serde_json::Value = serde_json::from_slice(&stopped.stdout).unwrap();
    assert!(
        notice["systemMessage"]
            .as_str()
            .unwrap()
            .contains("agit project recover .")
    );
    assert_eq!(branches(), before, "Stop only queues this turn");
    assert!(
        !swept.exists(),
        "the project hook performed the global memory sweep"
    );
    assert_eq!(fs::read_to_string(&unrelated_index).unwrap(), legacy_memory);
    assert_eq!(fs::read_to_string(&own_index).unwrap(), legacy_memory);
    let status = agit(
        &["project", "status", "."],
        None,
        &[("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")],
    );
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["capture_recovery"]["state"], "recovery_required");
    let status_text = agit(&["status"], None, &[("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")]);
    let status_text = format!(
        "{}{}",
        String::from_utf8_lossy(&status_text.stdout),
        String::from_utf8_lossy(&status_text.stderr)
    );
    let recovery = status_text
        .lines()
        .find_map(|line| line.split_once("; recover with `"))
        .and_then(|(_, command)| command.split_once('`'))
        .map(|(command, _)| shlex::split(command).unwrap())
        .expect("status must show an executable recovery command for the queued project Stop");
    assert_eq!(
        recovery,
        vec!["agit", "project", "recover", work.to_str().unwrap()]
    );
    agit(&["status", "--json"], None, &[]);
    // Upload success precedes request retirement; recovery also waits for the folder to be idle.
    wait(
        "the original Stop restarted by an ordinary folder command",
        &|| {
            let uploaded = branches()
                .difference(&before)
                .next()
                .is_some_and(|branch| record(branch).is_some_and(|row| row["state"] == "uploaded"));
            if !uploaded {
                return false;
            }
            let status = agit(&["project", "status", "."], None, &[]);
            let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
            status["capture_recovery"]["state"] == "idle"
        },
    );
    assert_eq!(branches().difference(&before).count(), 1);
    assert!(
        swept.exists(),
        "project recovery omitted deferred preparation"
    );
    assert_eq!(fs::read_to_string(&own_index).unwrap(), personal_memory);
    assert_eq!(
        fs::read_to_string(&unrelated_index).unwrap(),
        personal_memory
    );
    let status = agit(&["project", "status", "."], None, &[]);
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["capture_recovery"]["state"], "idle");

    // Consecutive Stops share only their own first adoption. Each publishes its original
    // completed prefix even when the native completion marker and later output arrive afterward.
    const ORIGINAL_STOPS: &str = "dededede-0000-4000-8000-000000000001";
    const INTERRUPTED_STOP: &str = "dededede-0000-4000-8000-000000000002";
    let codex_sessions = temp.path().join(".codex/sessions/2026/11/19");
    fs::create_dir_all(&codex_sessions).unwrap();
    let rollout =
        |session: &str| codex_sessions.join(format!("rollout-2026-11-19T00-00-00-{session}.jsonl"));
    let open_rollout = |session: &str| {
        fs::write(rollout(session), format!("{}\n", json!({"type":"session_meta","payload":{"id":session,"cwd":work,"timestamp":"2026-11-19T00:00:00Z"}}))).unwrap();
    };
    let append_codex = |session: &str, record: serde_json::Value| {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(rollout(session))
            .unwrap();
        writeln!(file, "{record}").unwrap();
    };
    let user_record = |text: &str| json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}});
    let reply_record = |text: &str| json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}});
    let native_complete = || json!({"type":"event_msg","payload":{"type":"task_complete"}});
    let codex_stop = |session: &str| {
        agit(
        &["hooks", "settle", "--runtime", "codex"],
        Some(json!({"session_id":session,"cwd":work,"transcript_path":rollout(session),"hook_event_name":"Stop"}).to_string()),
        &[("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")],
    )
    };
    let project_queue = {
        use sha2::Digest as _;
        agit::domain::stop_requests::Journal::at(home.join("store.stop-requests").join(format!(
            "project-{}",
            hex::encode(sha2::Sha256::digest(work.as_os_str().as_encoded_bytes()))
        )))
    };
    open_rollout(ORIGINAL_STOPS);
    append_codex(ORIGINAL_STOPS, user_record("Keep each accepted execution"));
    append_codex(ORIGINAL_STOPS, reply_record("First admitted execution"));
    codex_stop(ORIGINAL_STOPS);
    append_codex(ORIGINAL_STOPS, native_complete());
    append_codex(ORIGINAL_STOPS, reply_record("Second admitted execution"));
    codex_stop(ORIGINAL_STOPS);
    let mut original_requests = project_queue
        .pending()
        .unwrap()
        .into_iter()
        .map(|id| project_queue.read::<serde_json::Value>(&id).unwrap())
        .filter(|request| request.payload["authority"]["session"] == ORIGINAL_STOPS)
        .collect::<Vec<_>>();
    original_requests.sort_by_key(|request| request.payload["input"]["bytes"].as_u64().unwrap());
    assert_eq!(original_requests.len(), 2);
    assert_ne!(original_requests[0].id, original_requests[1].id);
    assert_eq!(
        original_requests[0].payload["project"]["generation"],
        original_requests[1].payload["project"]["generation"]
    );
    assert!(
        original_requests
            .iter()
            .all(|request| request.payload["input"]["receipt"].is_object())
    );
    let native_store = agit::domain::store::Store::at(home.join("store"));
    assert!(
        agit::domain::link::get_checked(&native_store, "codex", ORIGINAL_STOPS)
            .unwrap()
            .is_none()
    );
    append_codex(ORIGINAL_STOPS, native_complete());
    append_codex(ORIGINAL_STOPS, reply_record("Later unadmitted execution"));
    agit(
        &["project", "recover", "."],
        None,
        &[("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")],
    );
    let mut saved_tips = Vec::new();
    for request in &original_requests {
        let outcome: serde_json::Value = serde_json::from_slice(
            &fs::read(
                project_queue
                    .directory()
                    .join(format!("{}.state", request.id.as_str())),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(outcome["phase"]["state"], "published", "{outcome}");
        assert!(
            project_queue
                .directory()
                .join(format!("{}.done", request.id.as_str()))
                .exists()
        );
        saved_tips.push(outcome["phase"]["tip"].as_str().unwrap().to_owned());
    }
    assert_ne!(saved_tips[0], saved_tips[1]);
    let first_view = agit::domain::storage::materialize_pair_at(repo.root(), &saved_tips[0])
        .unwrap()
        .1;
    let second_view = agit::domain::storage::materialize_pair_at(repo.root(), &saved_tips[1])
        .unwrap()
        .1;
    assert!(first_view.contains("First admitted execution"));
    assert!(!first_view.contains("Second admitted execution"));
    assert!(second_view.contains("Second admitted execution"));
    assert!(!second_view.contains("Later unadmitted execution"));

    // Parent withdrawal history survives restoration even when the child and its folder do
    // not change. Route replacement and session exclusion have independent cancellation proofs.
    const PARENT: &str = "dededede-0000-4000-8000-000000000004";
    open_rollout(PARENT);
    append_codex(PARENT, user_record("Authorize a delegated conversation"));
    for (child, change_route) in [
        ("dededede-0000-4000-8000-000000000005", false),
        ("dededede-0000-4000-8000-000000000006", true),
    ] {
        fs::write(
            rollout(child),
            format!(
                "{}\n",
                json!({"type":"session_meta","payload":{
                    "id":child,"cwd":work,"timestamp":"2026-11-19T00:00:00Z",
                    "source":{"subagent":{"thread_spawn":{"parent_thread_id":PARENT}}}
                }})
            ),
        )
        .unwrap();
        append_codex(child, user_record("Retain delegated authority"));
        append_codex(child, reply_record("An accepted delegated reply"));
        codex_stop(child);
        let request = project_queue
            .pending()
            .unwrap()
            .into_iter()
            .find(|id| {
                project_queue.read::<serde_json::Value>(id).unwrap().payload["authority"]["session"]
                    == child
            })
            .unwrap();
        if change_route {
            let registration = agit::domain::link::Link::new("codex", PARENT, Some(&work));
            let mut foreign = registration.clone();
            foreign.owner = Some("alice".into());
            foreign.agent = Some("app".into());
            foreign.branch = Some("foreign-parent-claim".into());
            agit::domain::link::write(&native_store, &foreign).unwrap();
            agit::domain::link::remove(&native_store, "codex", PARENT).unwrap();
        } else {
            agit(
                &["project", "drop"],
                None,
                &[
                    ("CODEX_THREAD_ID", PARENT),
                    ("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1"),
                ],
            );
            policy(&|policy| {
                policy["excluded"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|value| value != &json!(format!("codex:{PARENT}")));
            });
        }
        let before = branches();
        agit(
            &["project", "recover", "."],
            None,
            &[("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")],
        );
        assert_eq!(branches(), before);
        assert!(matches!(
            project_queue
                .read::<serde_json::Value>(&request)
                .unwrap()
                .phase,
            agit::domain::stop_requests::Phase::Blocked { tip: None, .. }
        ));
        assert!(
            agit::domain::link::get_checked(&native_store, "codex", child)
                .unwrap()
                .is_none()
        );
        fs::remove_file(rollout(child)).unwrap();
    }
    fs::remove_file(rollout(PARENT)).unwrap();

    // Restoring the registration after a foreign writer cannot revive the accepted generation.
    const REVOKED_STOP: &str = "dededede-0000-4000-8000-000000000003";
    open_rollout(REVOKED_STOP);
    append_codex(
        REVOKED_STOP,
        user_record("Keep withdrawn adoption separate"),
    );
    append_codex(REVOKED_STOP, reply_record("Withdrawn execution"));
    let registration = agit::domain::link::Link::new("codex", REVOKED_STOP, Some(&work));
    agit::domain::link::write(&native_store, &registration).unwrap();
    codex_stop(REVOKED_STOP);
    let revoked = project_queue
        .pending()
        .unwrap()
        .into_iter()
        .find(|id| {
            project_queue.read::<serde_json::Value>(id).unwrap().payload["authority"]["session"]
                == REVOKED_STOP
        })
        .unwrap();
    let mut foreign = registration.clone();
    foreign.owner = Some("alice".into());
    foreign.agent = Some("app".into());
    foreign.branch = Some("independent-claim".into());
    agit::domain::link::write(&native_store, &foreign).unwrap();
    agit::domain::link::write(&native_store, &registration).unwrap();
    let before_revoked = branches();
    agit(
        &["project", "recover", "."],
        None,
        &[("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")],
    );
    assert_eq!(branches(), before_revoked);
    assert!(
        agit::domain::link::get_checked(&native_store, "codex", REVOKED_STOP)
            .unwrap()
            .unwrap()
            .branch
            .is_none()
    );
    assert!(matches!(
        project_queue
            .read::<serde_json::Value>(&revoked)
            .unwrap()
            .phase,
        agit::domain::stop_requests::Phase::Blocked { tip: None, .. }
    ));

    // A registered session is still awaiting first adoption. A claim written before its durable
    // completion receipt cannot be treated as proof that this request owns the new branch.
    open_rollout(INTERRUPTED_STOP);
    append_codex(
        INTERRUPTED_STOP,
        user_record("Retain an interrupted first claim"),
    );
    append_codex(
        INTERRUPTED_STOP,
        reply_record("Interrupted admission output"),
    );
    agit::domain::link::write(
        &native_store,
        &agit::domain::link::Link::new("codex", INTERRUPTED_STOP, Some(&work)),
    )
    .unwrap();
    codex_stop(INTERRUPTED_STOP);
    let interrupted = project_queue
        .pending()
        .unwrap()
        .into_iter()
        .find(|id| {
            project_queue.read::<serde_json::Value>(id).unwrap().payload["authority"]["session"]
                == INTERRUPTED_STOP
        })
        .unwrap();
    let crashed = invoke(
        &["project", "recover", "."],
        None,
        &[("AGIT_TEST_SAVE_REQUEST_CRASH", "project_stop_after_claim")],
    );
    assert_eq!(crashed.status.code(), Some(86), "{crashed:?}");
    let claim = agit::domain::link::get_checked(&native_store, "codex", INTERRUPTED_STOP)
        .unwrap()
        .unwrap();
    let claimed_branch = claim.branch.unwrap();
    let before_recovery = repo
        .git(&["rev-parse", &format!("refs/heads/{claimed_branch}")])
        .unwrap();
    agit(
        &["project", "recover", "."],
        None,
        &[("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")],
    );
    assert!(matches!(
        project_queue
            .read::<serde_json::Value>(&interrupted)
            .unwrap()
            .phase,
        agit::domain::stop_requests::Phase::Blocked {
            reason: agit::domain::stop_requests::BlockedBy::InterruptedAdoption,
            tip: None,
            ..
        }
    ));
    assert_eq!(
        repo.git(&["rev-parse", &format!("refs/heads/{claimed_branch}")])
            .unwrap(),
        before_recovery
    );
    assert!(on_hub(&claimed_branch).is_empty());
    for session in [ORIGINAL_STOPS, REVOKED_STOP, INTERRUPTED_STOP] {
        fs::remove_file(rollout(session)).unwrap();
    }

    // A synchronous save owns capture while another Stop arrives. Releasing that owner must
    // start the Stop's successor without another turn or command to wake it.
    const SYNC_SAVE: &str = "dededede-0000-4000-8000-000000000007";
    const HANDOFF_STOP: &str = "dededede-0000-4000-8000-000000000008";
    add_turn(SYNC_SAVE, "Hold synchronous capture ownership");
    open_rollout(HANDOFF_STOP);
    append_codex(HANDOFF_STOP, user_record("Keep the arriving Stop"));
    append_codex(
        HANDOFF_STOP,
        reply_record("Publish after synchronous save exits"),
    );
    let publication_lock = repo.root().join(".git/agit/privacy-publication/lock");
    let held = agit::infra::local_state::HeldLock::try_exclusive(
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&publication_lock)
            .unwrap(),
        &publication_lock,
        "held",
    )
    .unwrap();
    thread::scope(|scope| {
        let saving = scope.spawn(|| {
            agit(
                &[
                    "--json",
                    "save",
                    SYNC_SAVE,
                    "--branch",
                    "synchronous-handoff",
                ],
                None,
                &[],
            )
        });
        wait("the synchronous save to claim its branch", &|| {
            agit::domain::link::get_checked(&native_store, "claude-code", SYNC_SAVE)
                .unwrap()
                .is_some_and(|claim| claim.branch.as_deref() == Some("synchronous-handoff"))
        });
        codex_stop(HANDOFF_STOP);
        assert!(
            agit::domain::link::get_checked(&native_store, "codex", HANDOFF_STOP)
                .unwrap()
                .is_none()
        );
        drop(held);
        saving.join().unwrap();
    });
    wait("the Stop's capture-owner handoff", &|| {
        agit::domain::link::get_checked(&native_store, "codex", HANDOFF_STOP)
            .unwrap()
            .and_then(|claim| claim.branch)
            .is_some_and(|branch| record(&branch).is_some_and(|row| row["state"] == "uploaded"))
    });
    fs::remove_file(rollout(HANDOFF_STOP)).unwrap();

    // A launch failure acknowledges durable acceptance honestly. The next folder command
    // must recover it without another save or another completed turn.
    const RECOVERED: &str = "acacacac-0000-4000-8000-000000000005";
    add_turn(RECOVERED, "recover accepted intent");
    let captured = hold("capture");
    let accepted = agit(
        &["--json", "save", RECOVERED],
        None,
        &[("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")],
    );
    let value: serde_json::Value = serde_json::from_slice(&accepted.stdout).unwrap();
    let row = &value["result"]["value"]["sessions"][0];
    assert_eq!(row["status"], "pending", "{value}");
    assert_eq!(row["accepted_locally"], true, "{value}");
    assert_eq!(row["worker_started"], false, "{value}");
    assert!(receipt(RECOVERED).is_none());
    drop(captured);
    agit(&["status", "--json"], None, &[]);
    wait("the restarted explicit request", &|| {
        receipt(RECOVERED).is_some_and(|row| row["status"] == "uploaded")
    });

    let captured = hold("capture");
    let policy_lock = hold("lock");
    let (send, receive) = std::sync::mpsc::channel();
    let queued = thread::scope(|scope| {
        scope.spawn(|| {
            let swept = agit(&["--json", "save", "--all"], None, &[]);
            let named = agit(&["--json", "save", QUEUED_NAMED], None, &[]);
            send.send((swept, named)).unwrap();
        });
        let returned = receive.recv_timeout(Duration::from_secs(15)).ok();
        let before: serde_json::Value =
            serde_json::from_slice(&fs::read(project_state.with_extension("json")).unwrap())
                .unwrap();
        assert!(
            before["excluded"]
                .as_array()
                .unwrap()
                .contains(&json!(format!("claude-code:{QUEUED_NAMED}")))
        );
        drop(policy_lock);
        drop(captured);
        returned
    })
    .expect("ordinary save must return pending before either uploader lock is released");
    for (output, expected) in [(&queued.0, QUEUED_SWEEP), (&queued.1, QUEUED_NAMED)] {
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let sessions = value["result"]["value"]["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1, "{value}");
        assert_eq!(sessions[0]["session_id"], expected);
        assert_eq!(sessions[0]["status"], "pending");
        assert_eq!(sessions[0]["accepted_locally"], true);
        assert!(sessions[0]["branch"].is_null());
        assert!(sessions[0]["link"].is_null());
    }
    for id in [QUEUED_NAMED, QUEUED_SWEEP] {
        wait("the accepted request's upload", &|| {
            receipt(id).is_some_and(|row| row["status"] == "uploaded")
        });
        let result = receipt(id).unwrap();
        assert!(!on_hub(result["branch"].as_str().unwrap()).is_empty());
    }
    let after: serde_json::Value =
        serde_json::from_slice(&fs::read(project_state.with_extension("json")).unwrap()).unwrap();
    assert_eq!(
        after["excluded"],
        json!([format!("claude-code:{QUEUED_DROP}")])
    );
    assert!(receipt(QUEUED_DROP).is_none());

    // Off followed by a new binding must not revive a previously accepted named request.
    const CANCELLED: &str = "acacacac-0000-4000-8000-000000000004";
    add_turn(CANCELLED, "cancel this request");
    let captured = hold("capture");
    let accepted = agit(&["--json", "save", CANCELLED], None, &[]);
    let accepted: serde_json::Value = serde_json::from_slice(&accepted.stdout).unwrap();
    assert_eq!(
        accepted["result"]["value"]["sessions"][0]["accepted_locally"],
        true
    );
    agit(&["off"], None, &[]);
    agit(
        &[
            "--yes",
            "project",
            "bind",
            work.to_str().unwrap(),
            "--repo",
            "alice/app",
            "--history",
            "none",
        ],
        None,
        &[],
    );
    policy(&|policy| policy["auto_upload"] = json!(true));
    drop(captured);
    wait("the cancelled request's receipt", &|| {
        receipt(CANCELLED).is_some_and(|row| row["status"] == "cancelled")
    });
    assert!(receipt(CANCELLED).unwrap()["branch"].is_null());

    // A retry is still the accepted request after its worker exits at a persistence boundary.
    // The captured tip and every request receipt survive; revoking consent outranks recovery.
    let request_branch = |session: &str| -> Option<String> {
        fs::read_dir(&requests)
            .ok()?
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "request"))
            .filter_map(|entry| {
                serde_json::from_slice::<serde_json::Value>(&fs::read(entry.path()).ok()?).ok()
            })
            .find(|request| request["intent"]["candidate"]["session_id"] == session)?["publication"]
            ["branch"]
            .as_str()
            .map(str::to_owned)
    };
    for (session, point, action) in [
        (
            "adadadad-0000-4000-8000-000000000004",
            "between_origin_and_publication",
            "recover",
        ),
        (
            "adadadad-0000-4000-8000-000000000001",
            "after_upload",
            "revoke",
        ),
        (
            "adadadad-0000-4000-8000-000000000002",
            "after_retry_claim",
            "recover",
        ),
        (
            "adadadad-0000-4000-8000-000000000003",
            "after_retry_upload",
            "recover",
        ),
        (
            "adadadad-0000-4000-8000-000000000005",
            "between_origin_and_publication",
            "revoke",
        ),
        (
            "adadadad-0000-4000-8000-000000000006",
            "after_upload",
            "rewrite",
        ),
    ] {
        let revoke = action == "revoke";
        let rewrite = action == "rewrite";
        let before_publication = point == "between_origin_and_publication";
        let before = branches();
        add_turn(session, "recover publication ownership");
        let crash_clock = temp.path().join(format!("{session}-clock"));
        fs::write(&crash_clock, START.to_string()).unwrap();
        let crash_marker = temp.path().join(format!("{session}-exited"));
        let captured = hold("capture");
        if !before_publication {
            hub.cut_receives.lock().unwrap().push(Cut::BeforeApplying);
        }
        let accepted = agit(
            &["--json", "save", session],
            None,
            &[
                ("AGIT_TEST_CLOCK_FILE", crash_clock.to_str().unwrap()),
                ("AGIT_TEST_SAVE_REQUEST_CRASH", point),
                (
                    "AGIT_TEST_SAVE_REQUEST_CRASH_MARKER",
                    crash_marker.to_str().unwrap(),
                ),
            ],
        );
        let accepted: serde_json::Value = serde_json::from_slice(&accepted.stdout).unwrap();
        assert_eq!(
            accepted["result"]["value"]["sessions"][0]["accepted_locally"],
            true
        );
        drop(captured);
        let (branch, due) = if before_publication {
            wait("the origin's durable crash boundary", &|| {
                crash_marker.exists()
            });
            assert!(
                request_branch(session).is_none(),
                "the fault must land before the request's publication write"
            );
            (
                branches().difference(&before).next().cloned().unwrap(),
                START,
            )
        } else {
            wait("the queued upload's retry record", &|| {
                request_branch(session).is_some_and(|branch| {
                    record(&branch).is_some_and(|row| row["retry_after"].is_i64())
                })
            });
            let branch = request_branch(session).unwrap();
            let due = record(&branch).unwrap()["retry_after"].as_i64().unwrap();
            (branch, due)
        };
        if point != "after_upload" {
            fs::write(&crash_clock, (due + 1).to_string()).unwrap();
        }
        wait("the explicit worker's crash boundary", &|| {
            crash_marker.exists()
        });
        let captured = hold("capture");
        if revoke {
            agit(
                &[
                    "--yes",
                    "project",
                    "bind",
                    work.to_str().unwrap(),
                    "--repo",
                    "alice/app",
                    "--history",
                    "none",
                ],
                None,
                &[],
            );
            policy(&|policy| policy["auto_upload"] = json!(true));
            if !before_publication {
                assert!(
                    record(&branch).unwrap()["retry_after"].is_i64(),
                    "the cancelled intent still has an executable retry to fence"
                );
            }
        }
        if rewrite {
            // A branch rewrite actively cancels the old tip. Recovery must finish the request,
            // even though its upload failure would otherwise qualify for another attempt.
            let unrelated = git(repo.root(), &["rev-parse", "refs/heads/main"]);
            git(
                repo.root(),
                &["update-ref", &format!("refs/heads/{branch}"), &unrelated],
            );
        }
        let posts = hub.posts.load(Ordering::Acquire);
        drop(captured);
        let recovery_clock = temp.path().join(format!("{session}-recovery-clock"));
        fs::write(&recovery_clock, (due + 1).to_string()).unwrap();
        agit(
            &["status", "--json"],
            None,
            &[("AGIT_TEST_CLOCK_FILE", recovery_clock.to_str().unwrap())],
        );
        let expected = if revoke || rewrite {
            "cancelled"
        } else {
            "uploaded"
        };
        wait("the recovered request's terminal receipt", &|| {
            receipt(session).is_some_and(|row| row["status"] == expected)
        });
        if revoke || rewrite {
            assert!(on_hub(&branch).is_empty());
            assert_eq!(hub.posts.load(Ordering::Acquire), posts);
        } else {
            assert!(!on_hub(&branch).is_empty());
            if point == "after_retry_upload" {
                assert_eq!(
                    hub.posts.load(Ordering::Acquire),
                    posts,
                    "receipt recovery must not publish again"
                );
            }
        }
        fs::write(&recovery_clock, START.to_string()).unwrap();
    }

    let stop_retry_at = |record: &serde_json::Value| {
        assert!(
            record.get("retry_after").is_none(),
            "legacy retry readers must not accept a Stop: {record}"
        );
        assert!(record["stop"].is_object(), "{record}");
        record["stop_retry_after"].as_i64().unwrap()
    };

    // The Hub takes the push, and only its answer is lost: it is recorded as uploaded, once.
    hub.cut_receives.lock().unwrap().push(Cut::AfterApplying);
    let receives = hub.posts.load(Ordering::Acquire);
    // Hold the WAL journal exclusively until the metadata worker actually encounters
    // contention. Closing on a timer could let an implementation without retries pass.
    let landed = {
        use agit::domain::privacy::keys;
        let owner = keys::owner(&hub.base, "account-1").unwrap();
        let journal =
            keys::owner_directory(&home.join("privacy"), &owner).join("dictionary/journal.sqlite");
        let connection = rusqlite::Connection::open_with_flags(
            journal,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .unwrap();
        connection
            .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
            .unwrap();
        let marker = temp.path().join("journal-retry");
        thread::scope(|scope| {
            let signal = &marker;
            scope.spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(90);
                while !signal.exists() {
                    assert!(
                        Instant::now() < deadline,
                        "metadata did not retry journal contention"
                    );
                    thread::sleep(Duration::from_millis(2));
                }
                connection.close().unwrap();
            });
            upload(
                LANDED,
                "alpha landed",
                &[("AGIT_TEST_JOURNAL_RETRY_MARKER", marker.to_str().unwrap())],
            )
        })
    };
    let claim = agit::domain::link::get_checked(&native_store, "claude-code", LANDED)
        .unwrap()
        .unwrap();
    assert_eq!(claim.branch.as_ref(), Some(&landed));
    let adoptions = fs::read_dir(project_queue.directory())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "adoption"))
        .map(|path| serde_json::from_slice::<serde_json::Value>(&fs::read(path).unwrap()).unwrap())
        .filter(|row| row["state"]["claim"]["session"] == LANDED)
        .collect::<Vec<_>>();
    assert_eq!(adoptions.len(), 1);
    assert_eq!(adoptions[0]["state"]["state"], "adopted");
    assert_eq!(adoptions[0]["state"]["claim"]["branch"], landed);
    assert_eq!(record(&landed).unwrap()["state"], "uploaded");
    assert_eq!(
        on_hub(&landed),
        published_form(&repo, &landed, &git(repo.root(), &["rev-parse", &landed]))
    );
    assert_eq!(hub.posts.load(Ordering::Acquire), receives + 1);

    // Cut off before the Hub took anything: it waits for the worker's next try.
    hub.cut_receives.lock().unwrap().push(Cut::BeforeApplying);
    let retried = upload(RETRIED, "bravo retried", &[]);
    let failed_at = git(repo.root(), &["rev-parse", &retried]);
    let failed = record(&retried).unwrap();
    assert_eq!(
        (
            &failed["state"],
            &failed["reason"],
            &json!(stop_retry_at(&failed))
        ),
        (&json!("failed"), &json!("hub"), &json!(START + 60)),
        "{failed}"
    );
    assert!(on_hub(&retried).is_empty());
    let status = agit(&["status", "--json"], None, &[]);
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    let items = &status["result"]["value"]["uploads_not_through"]["items"];
    let item = items
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["target"] == format!("alice/app@{retried}"))
        .unwrap_or_else(|| panic!("{status}"));
    assert_eq!(item["state"], "retrying", "{item}");
    assert!(
        item["description"]
            .as_str()
            .unwrap()
            .starts_with("the Hub didn't answer; agit tries again by itself (next try about "),
        "{item}"
    );

    // Refused by the Hub: it is not tried again.
    hub.cut_receives.lock().unwrap().push(Cut::Refused);
    let refused = upload(REFUSED, "charlie refused", &[]);
    hub.cut_receives.lock().unwrap().clear();
    let refusal = record(&refused).unwrap();
    assert_eq!(refusal["state"], "failed", "{refusal}");
    assert!(refusal.get("retry_after").is_none(), "{refusal}");
    assert!(refusal.get("stop_retry_after").is_none(), "{refusal}");

    // Cut off too, and then dropped from the folder before its next try.
    hub.cut_receives.lock().unwrap().push(Cut::BeforeApplying);
    let dropped = upload(DROPPED, "delta dropped", &[]);
    assert_eq!(stop_retry_at(&record(&dropped).unwrap()), START + 60);
    agit(
        &["project", "drop", &format!("alice/app@{dropped}")],
        None,
        &[],
    );
    assert_eq!(record(&dropped), None);
    // A drop is for good, and a later `agit save` of the conversation saves it into another
    // branch: the dropped one stays where it was. Every hint that offers the drop says both
    // (#491).
    let kept = git(repo.root(), &["rev-parse", &dropped]);
    let before = branches();
    agit(&["--json", "save", DROPPED], None, &[]);
    let added: Vec<String> = branches().difference(&before).cloned().collect();
    assert_eq!(added.len(), 1, "{added:?}");
    assert_ne!(added[0], dropped);
    assert_eq!(git(repo.root(), &["rev-parse", &dropped]), kept);

    // Another upload of the repository is preparing for the whole wait: tried again as well.
    let lock = repo.root().join(".git/agit/privacy-publication/lock");
    let preparing = agit::infra::local_state::HeldLock::try_exclusive(
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock)
            .unwrap(),
        &lock,
        "held",
    )
    .unwrap();
    let waited = upload(WAITED, "echo waited", &[("AGIT_TEST_LOCK_WAIT_MS", "300")]);
    drop(preparing);
    let busy = record(&waited).unwrap();
    assert_eq!(
        (&busy["reason"], &json!(stop_retry_at(&busy))),
        (&json!("another_upload"), &json!(START + 60)),
        "{busy}"
    );

    // Turned away by the Hub while another write held the repository: an answer, so nothing is
    // settled as unanswered, the push says plainly that nothing moved, and it is tried again the
    // same way.
    hub.cut_receives.lock().unwrap().push(Cut::Busy);
    let contended = upload(CONTENDED, "foxtrot contended", &[]);
    let contended_at = git(repo.root(), &["rev-parse", &contended]);
    let lost = record(&contended).unwrap();
    assert_eq!(
        (&lost["reason"], &json!(stop_retry_at(&lost))),
        (&json!("another_writer"), &json!(START + 60)),
        "{lost}"
    );
    let said = lost["said"].as_str().unwrap();
    assert!(
        said.contains("someone else was writing to this repository, so nothing was changed")
            && !said.contains("didn't answer"),
        "{lost}"
    );
    assert!(on_hub(&contended).is_empty());
    let status = agit(&["status", "--json"], None, &[]);
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    let item = status["result"]["value"]["uploads_not_through"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["target"] == format!("alice/app@{contended}"))
        .unwrap_or_else(|| panic!("{status}"))
        .clone();
    assert!(
        item["description"].as_str().unwrap().starts_with(
            "someone else was writing to this repository at the same time; agit tries again by itself (next try about "
        ),
        "{item}"
    );

    // A turn settled on the branch after its upload failed waits for its own upload.
    let tree = git(
        repo.root(),
        &["rev-parse", &format!("{failed_at}^{{tree}}")],
    );
    let later = git(
        repo.root(),
        &[
            "-c",
            "user.name=Source Writer",
            "-c",
            "user.email=source@example.invalid",
            "commit-tree",
            &tree,
            "-p",
            &failed_at,
            "-m",
            "A later turn",
        ],
    );
    git(
        repo.root(),
        &["update-ref", &format!("refs/heads/{retried}"), &later],
    );

    // Signed in as someone else, nothing is retried: a retry is the folder's own upload, made
    // under the account the folder was bound to. The folder's worker runs here by itself, with a
    // clock of its own past the retries' time, while the sleeping workers' clock stands still.
    let account = home
        .join("credentials")
        .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap()));
    let signed_in = fs::read(&account).unwrap();
    save_at(
        &account,
        &HubCredential {
            account_id: Some("account-2".into()),
            username: "bob".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let later_clock = temp.path().join("later-clock");
    fs::write(&later_clock, (START + 61).to_string()).unwrap();
    let pending = record(&retried);
    agit(
        &["--quiet", "project", "capture", work.to_str().unwrap()],
        None,
        &[("AGIT_TEST_CLOCK_FILE", later_clock.to_str().unwrap())],
    );
    assert_eq!(record(&retried), pending);
    assert!(on_hub(&retried).is_empty());
    fs::write(&account, signed_in).unwrap();

    // Nothing runs in the folder: only the worker's own clock brings the retry.
    let previews = hub.previews.lock().unwrap().len();
    fs::write(&clock, (START + 61).to_string()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(90);
    while record(&retried).is_none_or(|record| record["state"] != "uploaded") {
        assert!(
            Instant::now() < deadline,
            "the retry did not land: {:?}",
            record(&retried)
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        on_hub(&retried),
        published_form(&repo, &retried, &failed_at)
    );
    wait("the waited upload's retry", &|| {
        record(&waited).is_some_and(|record| record["state"] == "uploaded")
    });
    assert_eq!(
        on_hub(&waited),
        published_form(&repo, &waited, &git(repo.root(), &["rev-parse", &waited]))
    );
    wait("the contended upload's retry", &|| {
        record(&contended).is_some_and(|record| record["state"] == "uploaded")
    });
    assert_eq!(
        on_hub(&contended),
        published_form(&repo, &contended, &contended_at)
    );
    // The retry is an upload of its own, previewed and confirmed again.
    assert!(hub.previews.lock().unwrap().len() > previews);
    // The conversation dropped meanwhile was not tried again.
    assert_eq!(record(&dropped), None);
    assert!(on_hub(&dropped).is_empty());
    assert!(on_hub(&refused).is_empty());
    assert_eq!(record(&refused).unwrap(), refusal);

    // Cut off, then pushed by the person before the folder's next try: this computer says the Hub
    // holds it, in its record, in `agit status` and in the folder's last upload, so nothing sends
    // the person to push it again.
    let session_upload = || {
        let status = agit(
            &[
                "--json",
                "--json-version",
                "2",
                "status",
                "--offset",
                "0",
                "--limit",
                "50",
            ],
            None,
            &[],
        );
        let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
        status["result"]["value"]["sessions"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["session_id"] == PUSHED)
            .unwrap_or_else(|| panic!("{status}"))["upload"]
            .clone()
    };
    let last_upload = || {
        let listed = agit(&["--json", "project", "list"], None, &[]);
        let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
        listed["result"]["value"]["folders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|folder| folder["folder"] == work.to_str().unwrap())
            .unwrap_or_else(|| panic!("{listed}"))["last_upload"]
            .clone()
    };
    hub.cut_receives.lock().unwrap().push(Cut::BeforeApplying);
    let pushed = upload(PUSHED, "golf pushed", &[]);
    let pushed_at = git(repo.root(), &["rev-parse", &pushed]);
    assert_eq!(record(&pushed).unwrap()["reason"], "hub");
    assert_eq!(session_upload(), "not_uploaded");
    assert_eq!(last_upload()["ok"], false);
    agit(
        &["--yes", "push", &format!("alice/app@{pushed}")],
        None,
        &[],
    );
    assert_eq!(on_hub(&pushed), published_form(&repo, &pushed, &pushed_at));
    assert_eq!(
        record(&pushed).unwrap(),
        json!({"state": "uploaded", "tip": pushed_at})
    );
    assert_eq!(session_upload(), "uploaded");
    assert!(last_upload().is_null(), "{}", last_upload());
    let listed = agit(&["project", "list"], None, &[]);
    assert!(
        !String::from_utf8_lossy(&listed.stdout).contains("the last upload failed"),
        "{}",
        String::from_utf8_lossy(&listed.stdout)
    );

    // A local-only recovery cancels its scheduled upload before retiring the request, so a
    // later retry cannot follow a dangling request or block another conversation's upload.
    const LOCAL_ONLY: &str = "acacacac-0000-4000-8000-000000000009";
    hub.cut_receives.lock().unwrap().push(Cut::BeforeApplying);
    let local_only = upload(LOCAL_ONLY, "keep the recovered save local", &[]);
    let failure = record(&local_only).unwrap();
    let local_retry_at = stop_retry_at(&failure);
    let local_request =
        agit::domain::stop_requests::RequestId::parse(failure["stop"]["request"].as_str().unwrap())
            .unwrap();
    let captured = hold("capture");
    agit(
        &["config", "--repo", "alice/app", "push.auto", "false"],
        None,
        &[("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")],
    );
    drop(captured);
    let posts = hub.posts.load(Ordering::Acquire);
    wait_with_diagnostic(
        "the local-only Stop's retirement before its retry is due",
        &|| {
            agit(
                &["project", "recover", "."],
                None,
                &[("AGIT_TEST_CAPTURE_SPAWN_FAIL", "1")],
            );
            project_queue
                .read_completed::<serde_json::Value>(&local_request)
                .is_ok()
        },
        &|| {
            format!(
                "; retained phase: {:?}",
                project_queue
                    .read::<serde_json::Value>(&local_request)
                    .map(|request| request.phase)
            )
        },
    );
    assert!(record(&local_only).unwrap()["stop_retry_after"].is_null());
    assert!(on_hub(&local_only).is_empty());
    assert_eq!(hub.posts.load(Ordering::Acquire), posts);
    agit(
        &["config", "--repo", "alice/app", "push.auto", "true"],
        None,
        &[],
    );

    // Cut off, and the computer off before the folder's next try: its worker is gone. The worker
    // here reads a clock that stands still before the try, so it never acts, as one a shutdown
    // ended. Once the try is due, the folder's next agit command starts a worker of its own, which
    // uploads it; that worker's clock is set back after, so it takes no later try.
    let frozen = temp.path().join("frozen-clock");
    fs::write(&frozen, START.to_string()).unwrap();
    hub.cut_receives.lock().unwrap().push(Cut::BeforeApplying);
    let asleep = upload(
        ASLEEP,
        "hotel asleep",
        &[("AGIT_TEST_CLOCK_FILE", frozen.to_str().unwrap())],
    );
    let asleep_at = git(repo.root(), &["rev-parse", &asleep]);
    let pending = record(&asleep).unwrap();
    assert_eq!(pending["reason"], "hub", "{pending}");
    let due = stop_retry_at(&pending);
    let restarted = temp.path().join("restarted-clock");
    fs::write(&restarted, (due.max(local_retry_at) + 1).to_string()).unwrap();
    agit(
        &["status"],
        None,
        &[("AGIT_TEST_CLOCK_FILE", restarted.to_str().unwrap())],
    );
    wait("the retry the folder's next command started", &|| {
        record(&asleep).is_some_and(|record| record["state"] == "uploaded")
    });
    assert_eq!(on_hub(&asleep), published_form(&repo, &asleep, &asleep_at));
    assert!(on_hub(&local_only).is_empty());
    assert!(record(&local_only).unwrap()["stop_retry_after"].is_null());
    fs::write(&restarted, START.to_string()).unwrap();

    // Cut off, and the folder turned off before its next try: its record goes with the folder,
    // and the folder's worker, run past the time the try was due, sends nothing.
    hub.cut_receives.lock().unwrap().push(Cut::BeforeApplying);
    let turned_off = upload(TURNED_OFF, "golf turned off", &[]);
    let pending = record(&turned_off).unwrap();
    assert_eq!(pending["reason"], "hub", "{pending}");
    let retry_at = stop_retry_at(&pending);
    let posts = hub.posts.load(Ordering::Acquire);
    let previews = hub.previews.lock().unwrap().len();
    agit(&["off"], None, &[]);
    assert_eq!(record(&turned_off), None);
    fs::write(&later_clock, (retry_at + 1).to_string()).unwrap();
    agit(
        &["--quiet", "project", "capture", work.to_str().unwrap()],
        None,
        &[("AGIT_TEST_CLOCK_FILE", later_clock.to_str().unwrap())],
    );
    assert!(on_hub(&turned_off).is_empty());
    assert_eq!(hub.posts.load(Ordering::Acquire), posts);
    assert_eq!(hub.previews.lock().unwrap().len(), previews);
    // The workers still waiting for a try find nothing due, and end.
    for file in [&clock, &frozen, &restarted] {
        fs::write(file, (retry_at + 1).to_string()).unwrap();
    }
}

/// A file line that diverged from the Hub's, as when two people distill the same memory into
/// main, is refused with `pull` as the way out: pull merges a file line's files and stops only
/// where both sides changed the same lines. When the Hub's tip is here and holds exactly the
/// same files, the refusal says so. Offering only a fork or a merge by hand left a person
/// merging two mains that held the same files.
#[test]
fn a_diverged_file_line_is_offered_pull_and_told_when_the_files_match() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [29; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    let published = git(&remote, &["rev-parse", "refs/heads/main"]);

    // A teammate's distill lands on the Hub, and the same files are distilled here.
    let theirs = git(
        &remote,
        &[
            "-c",
            "user.name=Teammate",
            "-c",
            "user.email=teammate@example.invalid",
            "commit-tree",
            &format!("{published}^{{tree}}"),
            "-p",
            &published,
            "-m",
            "Teammate's distill",
        ],
    );
    git(&remote, &["update-ref", "refs/heads/main", &theirs]);
    repo.git(&["commit", "--allow-empty", "-m", "Distill here"])
        .unwrap();
    let mine = git(repo.root(), &["rev-parse", "refs/heads/main"]);

    // Before a fetch the Hub's tip isn't here, so nothing is said about its files or counted.
    let refused = run(&["--yes", "push", "alice/app@main"]);
    assert!(!refused.status.success(), "{refused:?}");
    let said = String::from_utf8_lossy(&refused.stderr).into_owned();
    for expected in [
        "remote branch main has diverged from this checkout (each side has commits the other does not;",
        "→ bring the Hub's changes in: `agit pull alice/app@main` (it merges the files and stops only where both sides changed the same lines), then `agit push alice/app@main`",
    ] {
        assert!(said.contains(expected), "{expected}: {said}");
    }
    assert!(!said.contains("same files"), "{said}");
    assert!(!said.contains("agit fork"), "{said}");

    assert_success(&run(&["fetch", "alice/app"]));
    let refused = run(&["--yes", "push", "alice/app@main"]);
    assert!(!refused.status.success(), "{refused:?}");
    let said = String::from_utf8_lossy(&refused.stderr).into_owned();
    for expected in [
        "(local +1 / Hub +1; Hub tip ",
        ", but both sides hold the same files; local unpublished commits are kept",
        "→ bring the Hub's line in: `agit pull alice/app@main`, then `agit push alice/app@main`",
    ] {
        assert!(said.contains(expected), "{expected}: {said}");
    }
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), theirs);

    // The two commands it names are the whole way: the pull merges, and the push publishes both.
    assert_success(&run(&["pull", "alice/app@main"]));
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    let merged = git(&remote, &["rev-parse", "refs/heads/main"]);
    assert_eq!(merged, git(repo.root(), &["rev-parse", "refs/heads/main"]));
    for side in [&mine, &theirs] {
        git(&remote, &["merge-base", "--is-ancestor", side, &merged]);
    }
}

/// A turn published without the records plain publication leaves out reaches the Hub as another
/// commit on the same parent, and the accepted publication record names the turn it publishes.
/// `agit run`, `agit resume` and `agit pull` take that Hub tip as the turn: the branch continues as
/// it is and reads as up to date. Compared as raw tips, the turn and its published form count as
/// one turn here and one on the Hub, and the session is refused right after its own upload. The
/// Hub tip stands for the turn only on a branch that holds it: a branch started again under the
/// same name after the upload is still a divergence. Taking the record's word without checking that
/// the branch holds the turn continues the new branch over the published one. A branch that tracks
/// the Hub's is held to have integrated its tracking ref when that ref is the published form of a
/// turn it holds; read as a commit to merge in, the uploader is told to merge its own turn.
/// `agit merge` of the Hub tip into the branch says there is nothing to merge.
#[test]
fn run_resume_and_pull_take_a_published_form_as_the_turn_it_publishes() {
    const NATIVE: &str = "eeeeeeee-0000-4000-8000-000000000005";
    const REMADE: &str = "eeeeeeee-0000-4000-8000-000000000006";
    const CONTINUE: [&[&str]; 2] = [
        &["resume", "alice/app@talk", "--no-launch"],
        &["run", "alice/app@talk", "--no-launch"],
    ];
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [30; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let work = temp.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let work = work.canonicalize().unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(&work)
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let said = |output: &Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    // Settles the first turn of session `id` on a `talk` started from main.
    let settle = |id: char, records: &[serde_json::Value]| {
        let mut session = meta::Meta::new(
            format!("agit-{}", id.to_string().repeat(40)),
            "claude-code".into(),
            work.to_string_lossy().into_owned(),
        );
        session.turn = Some(1);
        let text: String = records.iter().map(|record| format!("{record}\n")).collect();
        let log = transcript::wrap_lines(&text, "claude-code", &session.session);
        release_fixture_checkout(&repo, "talk");
        repo.git(&["checkout", "--quiet", "-B", "talk", "main"])
            .unwrap();
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), &session).unwrap();
        repo.add_all().unwrap();
        repo.commit("Turn 1").unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    let head = || git(repo.root(), &["rev-parse", "refs/heads/talk"]);

    let turn = settle(
        'f',
        &[
            json!({"type":"user","sessionId":NATIVE,"cwd":work,"uuid":"u1","parentUuid":null,
                "message":{"role":"user","content":"Rename the flag."}}),
            // Instructions the runtime put into the model's context: plain publication leaves
            // this record out.
            json!({"type":"attachment","sessionId":NATIVE,"cwd":work,"uuid":"u2","parentUuid":"u1",
                "attachment":{"type":"instructions","path":"/work/CLAUDE.md","content":"Project rules."}}),
            json!({"type":"assistant","sessionId":NATIVE,"cwd":work,"uuid":"u3","parentUuid":"u2",
                "message":{"role":"assistant","content":[{"type":"text","text":"Renamed."}]}}),
        ],
    );
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    let published = git(&remote, &["rev-parse", "refs/heads/talk"]);
    assert_ne!(published, turn, "the Hub holds the turn's published form");
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{published}^")]),
        git(repo.root(), &["rev-parse", &format!("{turn}^")])
    );
    for args in CONTINUE {
        let output = run(args);
        assert_success(&output);
        assert!(
            !said(&output).contains("diverged"),
            "{args:?}: {}",
            said(&output)
        );
        assert_eq!(head(), turn, "{args:?}");
    }
    let pulled = run(&["pull", "alice/app"]);
    assert_success(&pulled);
    let pulled = said(&pulled);
    assert!(
        pulled.contains("talk is up to date") && !pulled.contains("diverged"),
        "{pulled}"
    );
    assert_eq!(head(), turn);
    // Merging the Hub tip brings nothing: merged anyway, the turn would land a second time beside
    // its original, and every later upload would add another published copy to merge.
    let merged = run(&[
        "merge",
        &format!("alice/app@{published}"),
        "--into",
        "alice/app@talk",
        "--manual",
    ]);
    assert_success(&merged);
    let merged = said(&merged);
    assert!(merged.contains("nothing to merge"), "{merged}");
    assert_eq!(head(), turn);
    // With the branch tracking the Hub's, its tracking ref names the published form, a sibling of
    // the turn, and run and resume still take it as the turn: read as a tip to merge in, the
    // computer that uploaded would be told to merge its own turn.
    repo.git(&["branch", "--quiet", "--set-upstream-to=origin/talk", "talk"])
        .unwrap();
    assert_eq!(
        repo.git(&["rev-parse", "talk@{upstream}"]).unwrap().trim(),
        published
    );
    for args in CONTINUE {
        let output = run(args);
        assert_success(&output);
        assert!(
            !said(&output).contains("not integrated"),
            "{args:?}: {}",
            said(&output)
        );
        assert_eq!(head(), turn, "{args:?}");
    }
    repo.git(&["branch", "--quiet", "--unset-upstream", "talk"])
        .unwrap();

    // `talk` deleted here and started again under its name, as `agit branch rm` and
    // `agit new -b talk` leave it: the Hub tip publishes a turn this branch does not hold.
    let remade = settle(
        'e',
        &[
            json!({"type":"user","sessionId":REMADE,"cwd":work,"uuid":"u1","parentUuid":null,
                "message":{"role":"user","content":"Start over."}}),
            json!({"type":"assistant","sessionId":REMADE,"cwd":work,"uuid":"u2","parentUuid":"u1",
                "message":{"role":"assistant","content":[{"type":"text","text":"Started."}]}}),
        ],
    );
    for args in CONTINUE {
        let output = run(args);
        assert_eq!(output.status.code(), Some(4), "{args:?}: {}", said(&output));
        assert!(
            said(&output).contains("diverged from the published tip"),
            "{args:?}: {}",
            said(&output)
        );
        assert_eq!(head(), remade, "{args:?}");
    }
}

/// A turn another computer published on top of what this computer uploaded is brought onto the
/// branch as the Hub holds it, after the turns this computer ran, which keep their bytes. Resume
/// continues from it, and the next push sends only the turn after it, on top of the Hub's. It is
/// brought over only when this computer's own publication of it gives the Hub's lines: a turn
/// holding a value this computer protects is refused, and nothing moves. A branch with a turn of
/// its own that isn't uploaded continued in two places, and is refused as that. Stopped after the
/// record is written and before the branch moves, the next resume fast-forwards it, and brings over
/// a turn the Hub gained meanwhile on top of the recorded one. Fast-forwarding
/// onto the Hub's tip replaces the turns run here with their published forms. Bringing the turn
/// over without recording it leaves the next push to publish it again beside the Hub's. Taking the
/// published form of an older local commit continues past this computer's own turn. Not finishing a
/// recorded bring-over, or building a later Hub turn only on the branch's tip, reads the branch as
/// continued in two places.
#[test]
fn a_newer_turn_from_another_computer_is_brought_over_as_the_hub_holds_it() {
    const NATIVE: &str = "eeeeeeee-0000-4000-8000-000000000007";
    const PROTECTED: &str = "laptop-deploy-key-7f3a9c41d2";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [31; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let work = temp.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let work = work.canonicalize().unwrap();
    let command = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(&work)
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .args(args);
        command
    };
    let run = |args: &[&str]| command(args).stdin(Stdio::null()).output().unwrap();
    let said = |output: &Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    let session_id = format!("agit-{}", "f".repeat(40));
    let lines = |records: &[serde_json::Value]| {
        let text: String = records.iter().map(|record| format!("{record}\n")).collect();
        transcript::wrap_lines(&text, "claude-code", &session_id)
    };
    let turn_meta = |turn: u32| {
        let mut session = meta::Meta::new(
            session_id.clone(),
            "claude-code".into(),
            work.to_string_lossy().into_owned(),
        );
        session.turn = Some(turn);
        session
    };
    // Settles turn `turn` on the checked-out `talk`, holding all of `log`.
    let settle = |log: &str, turn: u32| {
        write_snapshot(repo.root(), log, log).unwrap();
        meta::write(repo.root(), &turn_meta(turn)).unwrap();
        repo.add_all().unwrap();
        repo.commit(&format!("Turn {turn}")).unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    let head = || git(repo.root(), &["rev-parse", "refs/heads/talk"]);
    let log_of =
        |root: &Path, commit: &str| git(root, &["cat-file", "blob", &format!("{commit}:LOG")]);
    let user = |uuid: &str, parent: &str, text: &str| {
        json!({"type":"user","sessionId":NATIVE,"cwd":work,"uuid":uuid,"parentUuid":parent,
            "message":{"role":"user","content":text}})
    };
    let assistant = |uuid: &str, parent: &str, text: &str| {
        json!({"type":"assistant","sessionId":NATIVE,"cwd":work,"uuid":uuid,"parentUuid":parent,
            "message":{"role":"assistant","content":[{"type":"text","text":text}]}})
    };

    // Two turns here, both uploaded. Plain publication leaves the instructions record out, so the
    // Hub holds each turn's published form, a commit other than the local one.
    let mut records = vec![
        json!({"type":"user","sessionId":NATIVE,"cwd":work,"uuid":"u1","parentUuid":null,
            "message":{"role":"user","content":"Rename the flag."}}),
        json!({"type":"attachment","sessionId":NATIVE,"cwd":work,"uuid":"u2","parentUuid":"u1",
            "attachment":{"type":"instructions","path":"/work/CLAUDE.md","content":"Project rules."}}),
        assistant("u3", "u2", "Renamed."),
    ];
    repo.git(&["checkout", "--quiet", "-B", "talk", "main"])
        .unwrap();
    settle(&lines(&records), 1);
    records.extend([
        user("u4", "u3", "Now the tests."),
        assistant("u5", "u4", "Updated the tests."),
    ]);
    let uploaded = settle(&lines(&records), 2);
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    let published = git(&remote, &["rev-parse", "refs/heads/talk"]);
    assert_ne!(
        published, uploaded,
        "the Hub holds the turns' published forms"
    );

    // Another computer adds turn 3 to the Hub's branch: the published LOG, one more exchange.
    let laptop = temp.path().join("laptop");
    git(
        temp.path(),
        &[
            "clone",
            "--quiet",
            "--branch",
            "talk",
            remote.to_str().unwrap(),
            laptop.to_str().unwrap(),
        ],
    );
    // The other computer's turn `number` on the Hub commit `on`, holding `records`.
    let laptop_turn = |on: &str, records: &[serde_json::Value], number: u32| {
        git(&laptop, &["fetch", "--quiet", "origin"]);
        git(&laptop, &["checkout", "--quiet", "-B", "talk", on]);
        let (log, _) = storage::materialize_pair_at(&laptop, on).unwrap();
        let log = format!("{log}{}", lines(records));
        write_snapshot(&laptop, &log, &log).unwrap();
        let mut session = meta::read_at_ref(&Repo::at(&laptop), "HEAD").unwrap();
        session.turn = Some(number);
        meta::write(&laptop, &session).unwrap();
        git(&laptop, &["add", "LOG", "VIEW", "events", "session"]);
        git(
            &laptop,
            &[
                "-c",
                "user.name=Laptop Writer",
                "-c",
                "user.email=laptop@example.invalid",
                "commit",
                "--quiet",
                "-m",
                &format!("Turn {number}"),
            ],
        );
        let turn = git(&laptop, &["rev-parse", "HEAD"]);
        git(&laptop, &["push", "--quiet", "--force", "origin", "talk"]);
        turn
    };
    let elsewhere = |said: &str| {
        laptop_turn(
            &published,
            &[user("u6", "u5", said), assistant("u7", "u6", "Shipped.")],
            3,
        )
    };
    let refused = |expected: &str, at: &str| {
        let output = run(&["resume", "alice/app@talk", "--no-launch"]);
        assert_eq!(output.status.code(), Some(4), "{}", said(&output));
        assert!(said(&output).contains(expected), "{}", said(&output));
        assert_eq!(head(), at);
    };

    // A value this computer protects, in the other computer's turn: publishing it from here would
    // change the line, so it isn't brought over, and nothing moves.
    let mut add = command(&["secrets", "add", "deploy", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    add.stdin
        .take()
        .unwrap()
        .write_all(PROTECTED.as_bytes())
        .unwrap();
    assert_success(&add.wait_with_output().unwrap());
    elsewhere(&format!("Ship it with {PROTECTED}."));
    refused(
        "The Hub has a newer turn from another computer on top of what you uploaded.",
        &uploaded,
    );

    // A turn of this computer's own that isn't uploaded: the session continued in two places.
    let turn = elsewhere("Ship it.");
    let mut own = records.clone();
    own.extend([
        user("u6", "u5", "Hold on."),
        assistant("u7", "u6", "Holding."),
    ]);
    let unpublished = settle(&lines(&own), 3);
    refused("continued in two places", &unpublished);
    release_fixture_checkout(&repo, "talk");
    repo.git(&["checkout", "--quiet", "-B", "talk", &uploaded])
        .unwrap();

    // Nothing here is new, so a push names the Hub's turn as the other computer's and the pull
    // that brings it over, never an encrypted copy this plain session never had.
    let pushed = run(&["--yes", "push", "alice/app@talk"]);
    assert!(!pushed.status.success(), "{}", said(&pushed));
    let refusal = said(&pushed);
    assert!(
        refusal.contains(
            "the Hub has a newer turn from another computer on top of what this checkout uploaded"
        ) && refusal.contains("bring it over: `agit pull alice/app@talk`")
            && refusal.contains("clone alice/app into a separate checkout")
            && !refusal.contains("encrypted"),
        "{refusal}"
    );
    assert_eq!(head(), uploaded);

    let output = run(&["resume", "alice/app@talk", "--no-launch"]);
    assert_success(&output);
    assert!(
        said(&output).contains(
            "The Hub has a newer turn from another computer on top of what you uploaded; it's brought over here"
        ),
        "{}",
        said(&output)
    );
    let brought = head();
    assert_eq!(
        git(repo.root(), &["rev-parse", &format!("{brought}^")]),
        uploaded
    );
    let (here, there) = (log_of(repo.root(), &brought), log_of(&remote, &turn));
    let (ours, theirs) = (log_of(repo.root(), &uploaded), log_of(&remote, &published));
    assert_eq!(
        here.strip_prefix(&ours).map(str::trim),
        there.strip_prefix(&theirs).map(str::trim),
        "the turns run here keep their records, and the Hub's turn follows as the Hub holds it"
    );
    for id in there.strip_prefix(&theirs).unwrap().split_whitespace() {
        let path = meta::event_path(id).unwrap();
        assert_eq!(
            git(repo.root(), &["rev-parse", &format!("{brought}:{path}")]),
            git(&remote, &["rev-parse", &format!("{turn}:{path}")])
        );
    }
    // Stopped after the record was written and before the branch moved, which leaves the branch
    // and its checkout at the uploaded turn: the next resume moves it.
    release_fixture_checkout(&repo, "talk");
    repo.git(&["checkout", "--quiet", "-B", "talk", &uploaded])
        .unwrap();
    let output = run(&["resume", "alice/app@talk", "--no-launch"]);
    assert_success(&output);
    assert!(
        said(&output).contains("fast-forwarded `talk` +1 to the published tip"),
        "{}",
        said(&output)
    );
    assert_eq!(head(), brought);
    // Stopped there again, and meanwhile the other computer adds another turn on the Hub: the next
    // resume moves the branch over the recorded turn and brings the new one over on top of it.
    release_fixture_checkout(&repo, "talk");
    repo.git(&["checkout", "--quiet", "-B", "talk", &uploaded])
        .unwrap();
    let again = laptop_turn(
        &turn,
        &[
            user("u8", "u7", "Ship it again."),
            assistant("u9", "u8", "Shipped again."),
        ],
        4,
    );
    let output = run(&["resume", "alice/app@talk", "--no-launch"]);
    assert_success(&output);
    assert!(
        said(&output).contains("it's brought over here"),
        "{}",
        said(&output)
    );
    assert_eq!(
        git(repo.root(), &["rev-parse", "refs/heads/talk^"]),
        brought
    );
    let (brought, turn) = (head(), again);
    let there = log_of(&remote, &turn);
    const CONTINUE: [&[&str]; 2] = [
        &["resume", "alice/app@talk", "--no-launch"],
        &["run", "alice/app@talk", "--no-launch"],
    ];
    for args in CONTINUE {
        let output = run(args);
        assert_success(&output);
        assert!(
            !said(&output).contains("Hub has"),
            "{args:?}: {}",
            said(&output)
        );
        assert_eq!(head(), brought, "{args:?}");
    }
    let pulled = run(&["pull", "alice/app"]);
    assert_success(&pulled);
    assert!(
        said(&pulled).contains("talk is up to date"),
        "{}",
        said(&pulled)
    );

    // The next turn here goes up on top of the Hub's turn, adding only its own records.
    let (log, _) = storage::materialize_pair_at(repo.root(), &brought).unwrap();
    let next = format!(
        "{log}{}",
        lines(&[
            user("u10", "u9", "Add a changelog line."),
            assistant("u11", "u10", "Added.")
        ])
    );
    // Resume leaves the checkout on the file line, so the turn is settled on its own commit.
    repo.git(&["checkout", "--quiet", "--detach", &brought])
        .unwrap();
    let next = settle(&next, 5);
    repo.git(&["update-ref", "refs/heads/talk", &next, &brought])
        .unwrap();
    let push = run(&["--yes", "push", "alice/app@talk"]);
    assert_success(&push);
    let pushed = git(&remote, &["rev-parse", "refs/heads/talk"]);
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{pushed}^")]),
        turn,
        "{}\nHub: {}\nhere: {}\nbrought {brought}, next {next}",
        said(&push),
        git(
            &remote,
            &["log", "--format=%H %P %s", "-6", "refs/heads/talk"]
        ),
        git(
            repo.root(),
            &["log", "--format=%H %P %s", "-6", "refs/heads/talk"]
        ),
    );
    let added = log_of(&remote, &pushed);
    let added = added
        .strip_prefix(&there)
        .unwrap()
        .split_whitespace()
        .count();
    assert_eq!(added, 2, "only the new turn's two records are sent");
}

/// A Claude Code session claimed here, whose transcript ends with the records Claude Code writes
/// after a turn (its prompt snapshot among them), continues from a turn another computer added on
/// the Hub. Resume brings the turn over and hands Claude Code a new session holding it; the old
/// transcript stays where it is, untouched, and its claim is superseded. A turn written into the
/// old transcript afterwards is no turn of the branch: its turn end records nothing, and nothing
/// reaches the Hub. Counted line for line, the tail meets the other computer's turn and reads as a
/// rewritten transcript, and resume refuses to continue.
#[test]
fn a_claimed_session_continues_from_a_brought_over_turn_past_its_bookkeeping_tail() {
    const NATIVE: &str = "eeeeeeee-0000-4000-8000-000000000008";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    let claude = temp.path().join("claude");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [31; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let work = temp.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let work = work.canonicalize().unwrap();
    let command = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(&work)
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CLAUDE_CONFIG_DIR", &claude)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .args(args);
        command
    };
    let run = |args: &[&str]| command(args).stdin(Stdio::null()).output().unwrap();
    let said = |output: &Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    let session_id = format!("agit-{}", "f".repeat(40));
    let raw = |records: &[serde_json::Value]| -> String {
        records.iter().map(|record| format!("{record}\n")).collect()
    };
    let lines = |records: &[serde_json::Value]| {
        transcript::wrap_lines(&raw(records), "claude-code", &session_id)
    };
    let settle = |log: &str, turn: u32| {
        write_snapshot(repo.root(), log, log).unwrap();
        let mut session = meta::Meta::new(
            session_id.clone(),
            "claude-code".into(),
            work.to_string_lossy().into_owned(),
        );
        session.turn = Some(turn);
        meta::write(repo.root(), &session).unwrap();
        repo.add_all().unwrap();
        repo.commit(&format!("Turn {turn}")).unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    let head = || git(repo.root(), &["rev-parse", "refs/heads/talk"]);
    let user = |uuid: &str, parent: &str, text: &str| {
        json!({"type":"user","sessionId":NATIVE,"cwd":work,"uuid":uuid,"parentUuid":parent,
            "message":{"role":"user","content":text}})
    };
    let assistant = |uuid: &str, parent: &str, text: &str| {
        json!({"type":"assistant","sessionId":NATIVE,"cwd":work,"uuid":uuid,"parentUuid":parent,
            "message":{"role":"assistant","content":[{"type":"text","text":text}]}})
    };

    // Two turns here, both uploaded; the Hub holds their published forms.
    let records = vec![
        json!({"type":"user","sessionId":NATIVE,"cwd":work,"uuid":"u1","parentUuid":null,
            "message":{"role":"user","content":"Rename the flag."}}),
        json!({"type":"attachment","sessionId":NATIVE,"cwd":work,"uuid":"u2","parentUuid":"u1",
            "attachment":{"type":"instructions","path":"/work/CLAUDE.md","content":"Project rules."}}),
        assistant("u3", "u2", "Renamed."),
        user("u4", "u3", "Now the tests."),
        assistant("u5", "u4", "Updated the tests."),
    ];
    repo.git(&["checkout", "--quiet", "-B", "talk", "main"])
        .unwrap();
    settle(&lines(&records[..3]), 1);
    let uploaded = settle(&lines(&records), 2);
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    let published = git(&remote, &["rev-parse", "refs/heads/talk"]);
    assert_ne!(published, uploaded);

    // Claude Code's own transcript of those turns, claimed by the branch, ends with what Claude
    // Code 2.1.311 writes after a turn, repeating the prompt settled last.
    let native = claude
        .join("projects")
        .join(agit::adapter::claude_code::slug_for(&work))
        .join(format!("{NATIVE}.jsonl"));
    fs::create_dir_all(native.parent().unwrap()).unwrap();
    let tail = include_str!("fixtures/cc-2.1.311-trailing-records.jsonl").replace(
        "\"lastPrompt\": \"<text>\"",
        &format!("\"lastPrompt\": {}", json!("Now the tests.")),
    );
    let transcript_text = format!("{}{tail}", raw(&records));
    fs::write(&native, &transcript_text).unwrap();
    let store = agit::domain::store::Store::at(home.join("store"));
    let mut claim = agit::domain::link::Link::new("claude-code", NATIVE, Some(&work));
    claim.owner = Some("alice".into());
    claim.agent = Some("app".into());
    claim.branch = Some("talk".into());
    agit::domain::link::write(&store, &claim).unwrap();

    // Another computer adds turn 3 on the Hub's branch.
    let laptop = temp.path().join("laptop");
    git(
        temp.path(),
        &[
            "clone",
            "--quiet",
            "--branch",
            "talk",
            remote.to_str().unwrap(),
            laptop.to_str().unwrap(),
        ],
    );
    let (log, _) = storage::materialize_pair_at(&laptop, &published).unwrap();
    let log = format!(
        "{log}{}",
        lines(&[
            user("u6", "u5", "Ship it."),
            assistant("u7", "u6", "Shipped.")
        ])
    );
    write_snapshot(&laptop, &log, &log).unwrap();
    let mut session = meta::read_at_ref(&Repo::at(&laptop), "HEAD").unwrap();
    session.turn = Some(3);
    meta::write(&laptop, &session).unwrap();
    git(&laptop, &["add", "LOG", "VIEW", "events", "session"]);
    git(
        &laptop,
        &[
            "-c",
            "user.name=Laptop Writer",
            "-c",
            "user.email=laptop@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "Turn 3",
        ],
    );
    let turn = git(&laptop, &["rev-parse", "HEAD"]);
    git(&laptop, &["push", "--quiet", "origin", "talk"]);

    // Resume brings the turn over and continues in a new session that holds it.
    let output = run(&["resume", "alice/app@talk", "--no-launch"]);
    assert_success(&output);
    assert!(
        said(&output).contains("it's brought over here, and this continues from it"),
        "{}",
        said(&output)
    );
    assert!(!said(&output).contains("zero-copy"), "{}", said(&output));
    let brought = head();
    assert_eq!(
        git(repo.root(), &["rev-parse", &format!("{brought}^")]),
        uploaded
    );
    assert_eq!(fs::read_to_string(&native).unwrap(), transcript_text);
    let old = agit::domain::link::get(&store, "claude-code", NATIVE).unwrap();
    let successor = old
        .superseded_by
        .clone()
        .unwrap_or_else(|| panic!("the old claim is superseded: {}", said(&output)));
    let continued = successor
        .strip_prefix("claude-code/")
        .unwrap_or_else(|| panic!("a Claude Code successor: {successor}"))
        .to_owned();
    let new = agit::domain::link::get(&store, "claude-code", &continued).unwrap();
    assert_eq!(new.branch.as_deref(), Some("talk"));
    assert!(new.baseline_bytes.is_some());
    let handed = fs::read_to_string(
        claude
            .join("projects")
            .join(agit::adapter::claude_code::slug_for(&work))
            .join(format!("{continued}.jsonl")),
    )
    .unwrap();
    assert!(handed.contains("Ship it."), "{handed}");

    // A turn written into the old transcript afterwards is no turn of the branch.
    let mut later = fs::OpenOptions::new().append(true).open(&native).unwrap();
    later
        .write_all(
            raw(&[
                user("u8", "u7", "Old window turn."),
                assistant("u9", "u8", "Answered there."),
            ])
            .as_bytes(),
        )
        .unwrap();
    drop(later);
    let mut hook = command(&["hooks", "settle"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(
            json!({"session_id":NATIVE,"cwd":work,"transcript_path":native,"hook_event_name":"Stop"})
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    let settled = hook.wait_with_output().unwrap();
    assert_eq!(head(), brought, "{}", said(&settled));
    // Its turn's end says so, and so does its next start, instead of naming an upload.
    let superseded = format!(
        "agit: this conversation continues as another session ({}), so its turns here stay on this computer and aren't uploaded. To continue alice/app@talk: `agit resume alice/app@talk`.",
        &continued[..8]
    );
    assert!(
        String::from_utf8_lossy(&settled.stdout).contains(&superseded),
        "{}",
        said(&settled)
    );
    let mut start = command(&["hooks", "ingest", "--runtime", "claude-code"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    start
        .stdin
        .take()
        .unwrap()
        .write_all(
            json!({"session_id":NATIVE,"cwd":work,"transcript_path":native,
                "hook_event_name":"SessionStart","source":"resume"})
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    let started = start.wait_with_output().unwrap();
    let started_said = String::from_utf8_lossy(&started.stdout);
    assert!(started_said.contains(&superseded), "{}", said(&started));
    assert!(
        !started_said.contains("is uploaded to"),
        "{}",
        said(&started)
    );
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/talk"]), turn);
    let branch_log = git(
        repo.root(),
        &["cat-file", "blob", &format!("{brought}:LOG")],
    );
    assert!(!branch_log.contains("Old window turn."));
}

/// A merge whose source grew from the Hub's plain copy of the target's own turn records that turn
/// once. The copy leaves a record out, so it is another commit with fewer records; the accepted
/// publication record and the pairwise event map prove which of the target's records each of its
/// events stands for. Appended again, they read as a second first turn on the session's page.
#[test]
fn a_merge_from_the_hubs_copy_records_the_shared_turn_once() {
    const NATIVE: &str = "eeeeeeee-0000-4000-8000-000000000007";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [31; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let work = temp.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let work = work.canonicalize().unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(&work)
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    let claim = format!("agit-{}", "f".repeat(40));
    let wrap = |records: &[serde_json::Value]| {
        let text: String = records.iter().map(|record| format!("{record}\n")).collect();
        transcript::wrap_lines(&text, "claude-code", &claim)
    };
    let settle = |log: &str, view: &str, turn: u32| {
        let mut session = meta::Meta::new(
            claim.clone(),
            "claude-code".into(),
            work.to_string_lossy().into_owned(),
        );
        session.turn = Some(turn);
        write_snapshot(repo.root(), log, view).unwrap();
        meta::write(repo.root(), &session).unwrap();
        repo.add_all().unwrap();
        repo.commit(&format!("Turn {turn}")).unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    repo.git(&["checkout", "--quiet", "-B", "talk", "main"])
        .unwrap();
    let first = wrap(&[
        json!({"type":"user","sessionId":NATIVE,"cwd":work,"uuid":"u1","parentUuid":null,
            "message":{"role":"user","content":"SHARED-PROMPT"}}),
        // Instructions the runtime put into the model's context: plain publication leaves this
        // record out.
        json!({"type":"attachment","sessionId":NATIVE,"cwd":work,"uuid":"u2","parentUuid":"u1",
            "attachment":{"type":"instructions","path":"/work/CLAUDE.md","content":"Project rules."}}),
        json!({"type":"assistant","sessionId":NATIVE,"cwd":work,"uuid":"u3","parentUuid":"u2",
            "message":{"role":"assistant","content":[{"type":"text","text":"SHARED-ANSWER"}]}}),
    ]);
    let turn = settle(&first, &first, 1);
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    let published = git(&remote, &["rev-parse", "refs/heads/talk"]);
    assert_ne!(published, turn, "the Hub holds the turn's published form");
    git(
        repo.root(),
        &[
            "fetch",
            "--quiet",
            &remote.to_string_lossy(),
            "+refs/heads/talk:refs/remotes/origin/talk",
        ],
    );
    let pairs = agit::domain::privacy_git::published_events(&repo, "talk", &published)
        .unwrap()
        .expect("the accepted record maps the Hub's copy");
    assert_eq!(pairs.len(), 2, "the left-out record has no public event");

    // This computer goes on from its turn; another one went on from the Hub's copy.
    let laptop = first.clone()
        + &wrap(&[
            json!({"type":"user","sessionId":NATIVE,"cwd":work,"uuid":"u4","parentUuid":"u3",
            "message":{"role":"user","content":"LAPTOP-TURN"}}),
        ]);
    let target = settle(&laptop, &laptop, 2);
    repo.git(&["checkout", "--quiet", "-B", "desk", &published])
        .unwrap();
    let copy = repo.show(&published, meta::LOG_FILE).unwrap();
    assert!(!copy.contains("Project rules."), "{copy}");
    let desktop = copy
        + &wrap(&[
            json!({"type":"user","sessionId":NATIVE,"cwd":work,"uuid":"u5","parentUuid":"u3",
            "message":{"role":"user","content":"DESKTOP-TURN"}}),
        ]);
    let source = settle(&desktop, &desktop, 2);
    repo.git(&["checkout", "--quiet", "talk"]).unwrap();
    agit::domain::mergetx::lock(
        repo.root(),
        &agit::domain::mergetx::Tx {
            mode: Some(agit::domain::mergetx::Mode::Manual),
            exploration: None,
            generation: None,
            target: "talk".into(),
            source: "alice/app@desk".into(),
            source_repo: Some("alice/app".into()),
            source_branch: Some("desk".into()),
            base: git(repo.root(), &["merge-base", &target, &source]),
            target_head: target.clone(),
            source_head: source.clone(),
            picked: vec!["alice/app@desk#1".into(), "alice/app@desk#2".into()],
            summary: Some("both computers".into()),
        },
    )
    .unwrap();
    let landed = run(&["merge", "--into", "alice/app@talk", "--continue"]);
    assert_success(&landed);
    let merged = git(repo.root(), &["rev-parse", "refs/heads/talk"]);
    assert_ne!(merged, target, "the merge landed");
    let log = repo.show(&merged, meta::LOG_FILE).unwrap();
    let view = repo.show(&merged, meta::VIEW_FILE).unwrap();
    for text in [&log, &view] {
        for record in [
            "SHARED-PROMPT",
            "SHARED-ANSWER",
            "LAPTOP-TURN",
            "DESKTOP-TURN",
        ] {
            assert_eq!(text.matches(record).count(), 1, "{record}: {text}");
        }
    }
}

/// Two computers on one session, each with its own copy of the repository: this one uploaded its
/// three turns, and the other went on from the Hub's copy of them. Merging the other computer's
/// line here, before this repository has fetched that copy, records this computer's turns once,
/// its third included, and the other computer's turn once.
#[test]
fn a_merge_from_another_computers_line_records_this_computers_turns_once() {
    const NATIVE: &str = "eeeeeeee-0000-4000-8000-000000000008";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [32; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let work = temp.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let work = work.canonicalize().unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(&work)
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    let claim = format!("agit-{}", "f".repeat(40));
    let wrap = |records: &[serde_json::Value]| {
        let text: String = records.iter().map(|record| format!("{record}\n")).collect();
        transcript::wrap_lines(&text, "claude-code", &claim)
    };
    let settle = |log: &str, view: &str, turn: u32| {
        let mut session = meta::Meta::new(
            claim.clone(),
            "claude-code".into(),
            work.to_string_lossy().into_owned(),
        );
        session.turn = Some(turn);
        write_snapshot(repo.root(), log, view).unwrap();
        meta::write(repo.root(), &session).unwrap();
        repo.add_all().unwrap();
        repo.commit(&format!("Turn {turn}")).unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    repo.git(&["checkout", "--quiet", "-B", "talk", "main"])
        .unwrap();
    let first = wrap(&[
        json!({"type":"user","sessionId":NATIVE,"cwd":work,"uuid":"u1","parentUuid":null,
            "message":{"role":"user","content":"SHARED-PROMPT"}}),
        // Instructions the runtime put into the model's context: plain publication leaves this
        // record out.
        json!({"type":"attachment","sessionId":NATIVE,"cwd":work,"uuid":"u2","parentUuid":"u1",
            "attachment":{"type":"instructions","path":"/work/CLAUDE.md","content":"Project rules."}}),
        json!({"type":"assistant","sessionId":NATIVE,"cwd":work,"uuid":"u3","parentUuid":"u2",
            "message":{"role":"assistant","content":[{"type":"text","text":"SHARED-ANSWER"}]}}),
    ]);
    let mut log = first.clone();
    settle(&log, &log, 1);
    for (turn, text) in [(2, "LAPTOP-TURN-2"), (3, "LAPTOP-TURN-3")] {
        log += &wrap(&[
            json!({"type":"user","sessionId":NATIVE,"cwd":work,"uuid":format!("t{turn}"),
            "parentUuid":"u3","message":{"role":"user","content":text}}),
        ]);
        settle(&log, &log, turn);
    }
    let target = git(repo.root(), &["rev-parse", "refs/heads/talk"]);
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    let published = git(&remote, &["rev-parse", "refs/heads/talk"]);
    assert!(
        repo.git_opt(&["cat-file", "-e", &format!("{published}^{{commit}}")])
            .is_none(),
        "this repository holds only its own turns, not the Hub's copy"
    );
    // The other computer's repository: the Hub's line, and a turn on top of it.
    let other_root = home.join("repos/alice/desk");
    git(
        temp.path(),
        &[
            "clone",
            "--quiet",
            &remote.to_string_lossy(),
            &other_root.to_string_lossy(),
        ],
    );
    let other = Repo::open(&other_root).unwrap();
    other.git(&["config", "user.name", "Desk Writer"]).unwrap();
    other
        .git(&["config", "user.email", "desk@example.invalid"])
        .unwrap();
    other
        .git(&["checkout", "--quiet", "-B", "desk", "origin/talk"])
        .unwrap();
    let copy = other.show("HEAD", meta::LOG_FILE).unwrap();
    let desktop = copy
        + &wrap(&[
            json!({"type":"user","sessionId":NATIVE,"cwd":work,"uuid":"d4","parentUuid":"t3",
            "message":{"role":"user","content":"DESKTOP-TURN-4"}}),
        ]);
    write_snapshot(other.root(), &desktop, &desktop).unwrap();
    other.add_all().unwrap();
    other.commit("Turn 4").unwrap();
    let source = git(other.root(), &["rev-parse", "HEAD"]);
    agit::domain::mergetx::lock(
        repo.root(),
        &agit::domain::mergetx::Tx {
            mode: Some(agit::domain::mergetx::Mode::Manual),
            exploration: None,
            generation: None,
            target: "talk".into(),
            source: "alice/desk@desk".into(),
            source_repo: Some("alice/desk".into()),
            source_branch: Some("desk".into()),
            base: String::new(),
            target_head: target.clone(),
            source_head: source.clone(),
            picked: vec![],
            summary: Some("both computers".into()),
        },
    )
    .unwrap();
    let landed = run(&["merge", "--into", "alice/app@talk", "--continue"]);
    assert_success(&landed);
    let merged = git(repo.root(), &["rev-parse", "refs/heads/talk"]);
    assert_ne!(merged, target, "the merge landed");
    let log = repo.show(&merged, meta::LOG_FILE).unwrap();
    for record in [
        "SHARED-PROMPT",
        "LAPTOP-TURN-2",
        "LAPTOP-TURN-3",
        "DESKTOP-TURN-4",
    ] {
        assert_eq!(log.matches(record).count(), 1, "{record}: {log}");
    }
}

/// The publication summary says how many records the upload adds that keep parts the privacy check
/// left out, too large or with too many findings, each counted in the upload that first carries
/// it. A session goes on publishing its whole LOG, so a count over each snapshot would repeat an
/// old record on every later upload, and one that read only what the summary already showed would
/// leave such a record unsaid.
#[test]
fn an_upload_says_once_which_records_keep_parts_left_out() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let hub = Hub::start(&remote_root, [28; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    repo.git(&["checkout", "-b", "talk"]).unwrap();
    let session = meta::Meta::new(
        format!("agit-{}", "d".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let mut records = Vec::new();
    let mut upload = |added: &[serde_json::Value]| {
        records.extend_from_slice(added);
        let text: String = records.iter().map(|record| format!("{record}\n")).collect();
        let log = transcript::wrap_lines(&text, "claude-code", &session.session);
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), &session).unwrap();
        repo.add_all().unwrap();
        repo.commit(&format!("turn {}", records.len())).unwrap();
        let pushed = run(&["--yes", "push", "alice/app@talk"]);
        assert_success(&pushed);
        String::from_utf8_lossy(&pushed.stdout).into_owned()
    };
    let user = |text: &str| json!({"type":"user","message":{"role":"user","content":text}});
    let result = |text: &str| {
        json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_1","content":text}
        ]}})
    };

    let said = upload(&[
        user("read the log"),
        result("[content omitted: too large for the privacy check]"),
    ]);
    assert!(
        said.contains("1 record in this upload has parts the privacy check left out"),
        "{said}"
    );
    let said = upload(&[user("and the next one")]);
    assert!(!said.contains("left out"), "{said}");
    let said = upload(&[
        result("[content omitted: too many findings for the privacy check]"),
        result("[content omitted: too large for the privacy check] and more"),
    ]);
    assert!(
        said.contains("2 records in this upload have parts the privacy check left out"),
        "{said}"
    );
}

/// A push that decided to create its repository creates only a new one. When the name is taken
/// by the time it asks the Hub, nothing is created or published, the push says so by name, and
/// only the person decides whether to publish into the repository that exists: the `--yes` given
/// for creating it does not answer that, and with nobody to ask the whole push ends, also with
/// `--keep-going` over several branches. A push that took the existing repository in place of the
/// new one would publish where nobody chose to; one that went on to publish the branches one at a
/// time would find it there and do the same.
#[test]
fn a_repository_that_appears_before_its_creation_is_asked_about_again() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [29; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    repo.git(&["checkout", "-b", "talk"]).unwrap();
    let session = meta::Meta::new(
        format!("agit-{}", "e".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let log = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"hello"}})
        ),
        "claude-code",
        &session.session,
    );
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    repo.add_all().unwrap();
    repo.commit("turn 1").unwrap();
    repo.git(&["checkout", "main"]).unwrap();

    hub.taken_on_create.store(true, Ordering::Release);
    let refused = run(&["--yes", "push", "alice/app", "--all", "--keep-going"]);
    assert!(!refused.status.success(), "{refused:?}");
    let said = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert!(
        said.contains("alice/app already exists on the Hub, so this push did not create it and published nothing")
            && said.contains("run `agit push` again at a terminal"),
        "{refused:?}"
    );
    assert!(git(&remote, &["for-each-ref"]).is_empty(), "{refused:?}");

    // A new push sees the repository that exists, and a `--yes` given for it publishes there.
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/main"]),
        git(repo.root(), &["rev-parse", "HEAD"])
    );
}

/// A push whose answer was lost, as when a proxy answers 502 for a push the Hub went on to take,
/// asks the Hub what it holds, finds the branch there and succeeds, sending nothing a second time.
/// A push after it finds nothing to send and says that the branch is on the Hub, also when a local
/// tag it leaves out means there is still something the Hub lacks. A push that took the lost
/// answer for a failure reports one the Hub doesn't have; one that pushed again sends the branch
/// twice.
#[test]
fn a_push_whose_answer_was_lost_finds_the_branch_on_the_hub() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [29; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let said = |output: &std::process::Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    repo.git(&["config", "tag.gpgsign", "false"]).unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    repo.git(&["checkout", "-b", "talk"]).unwrap();
    let session = meta::Meta::new(
        format!("agit-{}", "e".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let log = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"hello"}})
        ),
        "claude-code",
        &session.session,
    );
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    repo.add_all().unwrap();
    repo.commit("turn 1").unwrap();
    repo.git(&["checkout", "main"]).unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    fs::write(repo.root().join("README.md"), "Shared file, merged").unwrap();
    repo.add_all().unwrap();
    repo.commit("Take main's decisions").unwrap();
    let merged = git(repo.root(), &["rev-parse", "refs/heads/main"]);
    hub.lose_receive_answer.store(true, Ordering::Release);
    let receives = hub.posts.load(Ordering::Acquire);
    let landed = run(&["--yes", "push", "alice/app@main"]);
    assert_success(&landed);
    assert!(
        said(&landed)
            .contains("the Hub's answer to this push was lost, and the Hub holds what it sent"),
        "{landed:?}"
    );
    assert_eq!(hub.posts.load(Ordering::Acquire), receives + 1);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), merged);

    let refs = || {
        git(
            &remote,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
    };
    let before = refs();
    let retried = run(&["--yes", "push", "alice/app@main"]);
    assert_success(&retried);
    assert!(
        said(&retried).contains("alice/app: already up to date; main is on the Hub."),
        "{retried:?}"
    );
    assert_eq!(refs(), before);

    // A tag the push leaves out still keeps the repository from being up to date, and the branch
    // is named as on the Hub all the same.
    assert_success(&run(&["tag", "ms-talk", "alice/app@talk"]));
    let tagged = run(&["--yes", "push", "alice/app@main"]);
    assert_success(&tagged);
    let tagged = said(&tagged);
    assert!(
        tagged.contains("alice/app: main is already on the Hub; nothing new to upload.")
            && tagged.contains("tag ms-talk is not uploaded"),
        "{tagged}"
    );
    assert!(!tagged.contains("already up to date"), "{tagged}");
    assert_eq!(refs(), before);
}

/// A push of main after a distill sends main's own commits and files and nothing of a session: a
/// session branch never pushed, in a repository whose automatic upload is off, stays on this
/// computer. The remote's whole object store is read after the push, so a session record that
/// reached it by any path, reachable or not, is found.
#[test]
fn a_main_push_after_a_distill_sends_nothing_of_a_session() {
    main_push_after_a_distill(false);
}

/// The same with the never-pushed turn tagged, by `agit tag`, by an annotated tag and by a
/// lightweight one: a main push names those tags as left out and sends none of them, nor the turn
/// they point at.
#[test]
fn a_main_push_after_a_distill_sends_no_tag_of_an_unpushed_turn() {
    main_push_after_a_distill(true);
}

fn main_push_after_a_distill(tagged: bool) {
    const MARKER: &str = "session-only-marker-7f3a";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [29; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    repo.git(&["config", "tag.gpgsign", "false"]).unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    assert_success(&run(&[
        "config",
        "--repo",
        "alice/app",
        "push.auto",
        "false",
    ]));

    // A session branch with a memory file, never pushed.
    repo.git(&["checkout", "-b", "talk"]).unwrap();
    let mut session = meta::Meta::new(
        format!("agit-{}", "e".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    session.committer_account =
        Some(agit::domain::session_privacy::AccountIdentity::new(&hub.base, "account-1").unwrap());
    let log = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":format!("keep this here: {MARKER}")}})
        ),
        "claude-code",
        &session.session,
    );
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    fs::create_dir_all(repo.root().join("memory")).unwrap();
    fs::write(
        repo.root().join("memory/decisions.md"),
        "---\nname: decisions\n---\nuid, not user_id\n",
    )
    .unwrap();
    repo.add_all().unwrap();
    repo.commit("turn 1").unwrap();
    repo.git(&["checkout", "main"]).unwrap();
    assert!(git(&remote, &["for-each-ref", "refs/heads/talk"]).is_empty());
    if tagged {
        assert_success(&run(&["tag", "ms-talk", "alice/app@talk"]));
        repo.git(&["tag", "-a", "annotated-talk", "-m", "turn 1", "talk"])
            .unwrap();
        repo.git(&["tag", "light-talk", "talk"]).unwrap();
    }

    assert_success(&run(&[
        "privacy",
        "policy",
        "allow-memory",
        "--repo",
        "alice/app",
        "--",
        "decisions.md",
    ]));
    assert_success(&run(&[
        "distill",
        "decisions.md",
        "-y",
        "--into",
        "alice/app@talk",
    ]));
    let main = git(repo.root(), &["rev-parse", "refs/heads/main"]);
    assert_eq!(
        git(
            repo.root(),
            &["show", "refs/heads/main:memory/decisions.md"]
        ),
        "---\nname: decisions\n---\nuid, not user_id"
    );

    let objects = || {
        git(
            &remote,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname) %(objecttype)",
            ],
        )
        .lines()
        .map(|line| {
            let (oid, kind) = line.split_once(' ').unwrap();
            (oid.to_owned(), kind.to_owned())
        })
        .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = objects();
    let pushed = run(&["--yes", "push", "alice/app@main"]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&pushed.stdout),
        String::from_utf8_lossy(&pushed.stderr)
    );
    let after = objects();
    let mut kinds = std::collections::BTreeMap::<&str, usize>::new();
    for (oid, kind) in &after {
        if !before.contains_key(oid) {
            *kinds.entry(kind.as_str()).or_default() += 1;
        }
    }
    eprintln!(
        "tagged: {tagged}; push succeeded: {}; new objects on the Hub by kind: {kinds:?}",
        pushed.status.success()
    );
    // Nothing on the Hub holds the session's text, a session record's path, or a commit main
    // doesn't hold.
    for (oid, kind) in &after {
        match kind.as_str() {
            "blob" => {
                let body = git(&remote, &["cat-file", "-p", oid]);
                assert!(
                    !body.contains(MARKER),
                    "a session record reached the Hub: {oid}"
                );
            }
            "tree" => {
                let entries = git(&remote, &["ls-tree", "--name-only", oid]);
                for name in entries.lines() {
                    assert!(
                        ![meta::EVENTS_DIR, meta::LOG_FILE, meta::VIEW_FILE].contains(&name),
                        "a session record's path reached the Hub: {name} in {oid}"
                    );
                }
            }
            "commit" => {
                git(repo.root(), &["merge-base", "--is-ancestor", oid, &main]);
            }
            _ => {}
        }
    }
    assert!(git(&remote, &["for-each-ref", "refs/heads/talk"]).is_empty());
    // The person's tags of an unpushed turn remain local.
    assert!(git(&remote, &["for-each-ref", "refs/tags"]).is_empty());
    assert_success(&pushed);
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/main"]),
        main,
        "{said}"
    );
}

/// A distill plans against this clone's main, so while the Hub's main holds a teammate's change
/// that this clone hasn't pulled, it stops with nothing written and names the pull; after the
/// pull the teammate's change to the same file is merged in, and the landing says so for the
/// file. A distill that skips the Hub's tip lands without a word of the teammate's change, and
/// only the push then refuses main as diverged. At a terminal, once the change is confirmed, it
/// offers to publish main, and Enter leaves main unpublished: publishing is never the default
/// answer. With the Hub unreachable it says the Hub's main was not checked and lands all the
/// same.
#[test]
fn a_distill_against_a_main_the_hub_moved_past_stops_until_pulled() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [29; 32]);
    let base = hub.base.clone();
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    const HEADER: &str = "---\nname: decisions\n---\n";
    // A blank line between decisions keeps a change to one from touching the next, as git
    // merges changes only when an unchanged line separates them.
    let decisions = |lines: [&str; 3]| format!("{HEADER}{}\n", lines.join("\n\n"));
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::create_dir_all(repo.root().join("memory")).unwrap();
    fs::write(
        repo.root().join("memory/decisions.md"),
        decisions([
            "1. ids are uids",
            "2. retry three times",
            "3. ping every 30 seconds",
        ]),
    )
    .unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    for name in ["decisions.md", "team.md"] {
        assert_success(&run(&[
            "privacy",
            "policy",
            "allow-memory",
            "--repo",
            "alice/app",
            "--",
            name,
        ]));
    }

    // This session changes decision 2 and adds a file of its own.
    repo.git(&["checkout", "-b", "talk"]).unwrap();
    let mut session = meta::Meta::new(
        format!("agit-{}", "e".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    session.committer_account =
        Some(agit::domain::session_privacy::AccountIdentity::new(&base, "account-1").unwrap());
    let log = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"retry five times"}})
        ),
        "claude-code",
        &session.session,
    );
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    fs::write(
        repo.root().join("memory/decisions.md"),
        decisions([
            "1. ids are uids",
            "2. retry five times",
            "3. ping every 30 seconds",
        ]),
    )
    .unwrap();
    fs::write(
        repo.root().join("memory/team.md"),
        format!("{HEADER}reviews happen on Thursdays\n"),
    )
    .unwrap();
    repo.add_all().unwrap();
    repo.commit("turn 1").unwrap();
    repo.git(&["checkout", "main"]).unwrap();

    // Meanwhile a teammate's distill changes decision 3 on the Hub's main.
    let teammate = temp.path().join("teammate");
    git(
        temp.path(),
        &[
            "clone",
            "-q",
            &remote.to_string_lossy(),
            &teammate.to_string_lossy(),
        ],
    );
    fs::write(
        teammate.join("memory/decisions.md"),
        decisions([
            "1. ids are uids",
            "2. retry three times",
            "3. ping every 10 seconds",
        ]),
    )
    .unwrap();
    git(
        &teammate,
        &[
            "-c",
            "user.name=Teammate",
            "-c",
            "user.email=teammate@example.invalid",
            "commit",
            "-qam",
            "Teammate's distill",
        ],
    );
    git(&teammate, &["push", "-q", "origin", "main"]);
    let before = git(repo.root(), &["rev-parse", "refs/heads/main"]);

    let distill = |name: &str| run(&["distill", name, "-y", "--into", "alice/app@talk"]);
    let refused = distill("decisions.md");
    assert!(!refused.status.success(), "{refused:?}");
    let said = String::from_utf8_lossy(&refused.stderr).into_owned();
    for expected in [
        "alice/app's main on the Hub has changes this clone doesn't have (local +",
        "so nothing was distilled",
        "→ bring them in: `agit pull alice/app@main`, then distill again",
    ] {
        assert!(said.contains(expected), "{expected}: {said}");
    }
    assert_eq!(git(repo.root(), &["rev-parse", "refs/heads/main"]), before);

    assert_success(&run(&["pull", "alice/app@main"]));
    // At a terminal, once its change is confirmed, distill offers to publish main; Enter is no.
    let published = git(&remote, &["rev-parse", "refs/heads/main"]);
    #[cfg(not(all(unix, feature = "rc")))]
    {
        let landed = distill("decisions.md");
        assert_success(&landed);
        let said = String::from_utf8_lossy(&landed.stdout).into_owned();
        assert!(
            said.contains(
                "memory/decisions.md: merged; the changes alice/app's main had made to it are kept"
            ),
            "{said}"
        );
    }
    #[cfg(all(unix, feature = "rc"))]
    {
        let (code, said) = at_terminal(
            temp.path(),
            &home,
            &base,
            &["distill", "decisions.md", "--into", "alice/app@talk"],
            &[
                "carry memory/decisions.md into alice/app's main",
                "publish alice/app's main on the Hub now (`agit push alice/app@main`)?",
            ],
        );
        assert_eq!(code, 0, "{said}");
        for expected in [
            "memory/decisions.md: merged; the changes alice/app's main had made to it are kept",
            "publish it: `agit push alice/app@main`",
        ] {
            assert!(said.contains(expected), "{expected}: {said}");
        }
    }
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), published);
    assert_eq!(
        git(
            repo.root(),
            &["show", "refs/heads/main:memory/decisions.md"]
        ),
        decisions([
            "1. ids are uids",
            "2. retry five times",
            "3. ping every 10 seconds"
        ])
        .trim_end()
    );

    // With the Hub gone, the distill says its main wasn't checked, and lands.
    drop(hub);
    let unchecked = distill("team.md");
    assert_success(&unchecked);
    let said = String::from_utf8_lossy(&unchecked.stderr).into_owned();
    assert!(
        said.contains("couldn't check alice/app's main on the Hub ("),
        "{said}"
    );
    assert!(said.contains("is not taken into account"), "{said}");
    assert_eq!(
        git(repo.root(), &["show", "refs/heads/main:memory/team.md"]),
        format!("{HEADER}reviews happen on Thursdays")
    );
}

/// A main push after a distill in a repository of many sessions sends only main: one session
/// branch published and fetched back, with a later turn never pushed, and one session branch
/// never pushed, each turn carrying a retained local version tag. Nothing of the unpushed turns,
/// and no tag the person did not push, reaches the Hub; every new commit belongs to main.
#[test]
fn a_main_push_in_a_repository_of_many_sessions_sends_only_main() {
    const PUBLISHED: &str = "published-turn-marker-1c2d";
    const LATER: &str = "unpushed-later-turn-marker-3e4f";
    const LOCAL: &str = "never-pushed-branch-marker-5a6b";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [29; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let said = |output: &Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    repo.git(&["config", "tag.gpgsign", "false"]).unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    let account =
        agit::domain::session_privacy::AccountIdentity::new(&hub.base, "account-1").unwrap();
    let turn = |branch: &str, id: char, texts: &[&str], memory: Option<&str>| {
        let mut session = meta::Meta::new(
            format!("agit-{}", id.to_string().repeat(40)),
            "claude-code".into(),
            String::new(),
        );
        session.committer_account = Some(account.clone());
        let lines: String = texts
            .iter()
            .map(|text| {
                format!(
                    "{}\n",
                    json!({"type":"user","message":{"role":"user","content":text}})
                )
            })
            .collect();
        let log = transcript::wrap_lines(&lines, "claude-code", &session.session);
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), &session).unwrap();
        if let Some(text) = memory {
            fs::create_dir_all(repo.root().join("memory")).unwrap();
            fs::write(repo.root().join("memory/decisions.md"), text).unwrap();
        }
        repo.add_all().unwrap();
        repo.commit(&format!("turn on {branch}")).unwrap();
        let oid = git(repo.root(), &["rev-parse", "HEAD"]);
        repo.git(&["tag", &format!("agit-{oid}"), &oid]).unwrap();
        oid
    };

    // The fetched session has a remote-tracking ref alongside its retained local version tags.
    repo.git(&["checkout", "-b", "pub1"]).unwrap();
    turn("pub1", 'e', &[PUBLISHED], None);
    repo.git(&["checkout", "main"]).unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@pub1"]));
    // Past Git's own maintenance threshold, run in the foreground so a repack would be done by the
    // time the fetch returns: a fetch agit runs leaves the checkout's packs to agit, which rolls up
    // only small ones, instead of letting Git rewrite the whole store.
    for config in [["gc.autoPackLimit", "1"], ["gc.autoDetach", "false"]] {
        repo.git(&["config", config[0], config[1]]).unwrap();
    }
    let packs = || {
        fs::read_dir(repo.root().join(".git/objects/pack"))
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
    };
    repo.git(&["repack", "-q"]).unwrap();
    // A repack without `-a` packs only reachable loose objects, so the second pack holds one a
    // ref reaches while it is written.
    let loose = repo.root().join(".git/agit-test-loose-object");
    fs::write(&loose, "a loose object\n").unwrap();
    let blob = repo
        .git(&["hash-object", "-w", loose.to_str().unwrap()])
        .unwrap();
    fs::remove_file(&loose).unwrap();
    repo.git(&["update-ref", "refs/test-packs/loose", blob.trim()])
        .unwrap();
    repo.git(&["repack", "-q"]).unwrap();
    repo.git(&["update-ref", "-d", "refs/test-packs/loose"])
        .unwrap();
    let before = packs();
    assert!(before > 1);
    assert_success(&run(&["fetch", "alice/app"]));
    assert!(
        packs() >= before,
        "Git repacked the checkout after agit's fetch"
    );
    git(repo.root(), &["rev-parse", "refs/remotes/origin/pub1"]);
    // A later turn on it, never pushed.
    repo.git(&["checkout", "pub1"]).unwrap();
    turn("pub1", 'e', &[PUBLISHED, LATER], None);
    repo.git(&["checkout", "main"]).unwrap();
    // A session branch never pushed, holding the memory file.
    repo.git(&["checkout", "-b", "local1"]).unwrap();
    turn(
        "local1",
        'f',
        &[LOCAL],
        Some("---\nname: decisions\n---\nuid, not user_id\n"),
    );
    repo.git(&["checkout", "main"]).unwrap();

    assert_success(&run(&[
        "privacy",
        "policy",
        "allow-memory",
        "--repo",
        "alice/app",
        "--",
        "decisions.md",
    ]));
    assert_success(&run(&[
        "distill",
        "decisions.md",
        "-y",
        "--into",
        "alice/app@local1",
    ]));
    let main = git(repo.root(), &["rev-parse", "refs/heads/main"]);

    let objects = || {
        git(
            &remote,
            &[
                "cat-file",
                "--batch-all-objects",
                "--batch-check=%(objectname) %(objecttype)",
            ],
        )
        .lines()
        .map(|line| {
            let (oid, kind) = line.split_once(' ').unwrap();
            (oid.to_owned(), kind.to_owned())
        })
        .collect::<std::collections::BTreeMap<_, _>>()
    };
    let refs = || {
        git(
            &remote,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        )
        .lines()
        .map(str::to_owned)
        .collect::<std::collections::BTreeSet<_>>()
    };
    let objects_before = objects();
    let refs_before = refs();
    let pushed = run(&["--yes", "push", "alice/app@main"]);
    let pushed_said = said(&pushed);
    let objects_after = objects();
    let refs_after = refs();
    let mut kinds = std::collections::BTreeMap::<&str, usize>::new();
    for (oid, kind) in &objects_after {
        if !objects_before.contains_key(oid) {
            *kinds.entry(kind.as_str()).or_default() += 1;
        }
    }
    let built: Vec<&str> = pushed_said
        .lines()
        .filter(|line| {
            line.contains("heads batch")
                || line.contains("snapshots")
                || line.contains("from commit")
        })
        .collect();
    eprintln!(
        "push succeeded: {}; new objects on the Hub by kind: {kinds:?}; publication lines: {built:#?}",
        pushed.status.success()
    );
    for (oid, kind) in &objects_after {
        if objects_before.contains_key(oid) {
            continue;
        }
        match kind.as_str() {
            "blob" => {
                let body = git(&remote, &["cat-file", "-p", oid]);
                assert!(
                    !body.contains(LATER) && !body.contains(LOCAL) && !body.contains(PUBLISHED),
                    "a session record reached the Hub through main: {oid}"
                );
            }
            "tree" => {
                for name in git(&remote, &["ls-tree", "--name-only", oid]).lines() {
                    assert!(
                        ![meta::EVENTS_DIR, meta::LOG_FILE, meta::VIEW_FILE].contains(&name),
                        "a session record's path reached the Hub through main: {name} in {oid}"
                    );
                }
            }
            "commit" => {
                git(repo.root(), &["merge-base", "--is-ancestor", oid, &main]);
            }
            _ => {}
        }
    }
    for line in refs_after.difference(&refs_before) {
        let (name, oid) = line.split_once(' ').unwrap();
        if name == "refs/heads/main" {
            assert_eq!(oid, main, "{pushed_said}");
            continue;
        }
        panic!("unexpected publication ref {line}: {pushed_said}");
    }
    for line in refs_before.difference(&refs_after) {
        let name = line.split_once(' ').unwrap().0;
        assert_eq!(name, "refs/heads/main", "{line} moved: {pushed_said}");
    }
    assert_success(&pushed);
}

/// Main goes up after a distill writes this computer's account into its `session/meta.json`, even
/// when today's check would replace that value. A file committed on main is published as it is, so
/// a flagged value written into that file by hand, or into a copy of it, goes up too.
#[test]
fn a_file_lines_record_is_published_as_it_is() {
    const ACCOUNT: &str = "acct-7f3a9c2e5b1d4a6f80c2";
    const FLAGGED: &str = "password=Sup3rS3cretValue42";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [29; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some(ACCOUNT.into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let command = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .args(args);
        command
    };
    let run = |args: &[&str]| command(args).stdin(Stdio::null()).output().unwrap();
    let said = |output: &Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    // Today's check replaces the account id: it was registered after showing up somewhere.
    let mut child = command(&["secrets", "add", "hub-account", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(ACCOUNT.as_bytes())
        .unwrap();
    let added = child.wait_with_output().unwrap();
    assert!(added.status.success(), "{added:?}");

    // A distill writes this computer's account into main's record, and main still goes up.
    repo.git(&["checkout", "-b", "talk"]).unwrap();
    let session = meta::Meta::new(
        format!("agit-{}", "e".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let log = transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":"note the decision"}})
        ),
        "claude-code",
        &session.session,
    );
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    fs::create_dir_all(repo.root().join("memory")).unwrap();
    fs::write(
        repo.root().join("memory/decisions.md"),
        "---\nname: decisions\n---\nuid, not user_id\n",
    )
    .unwrap();
    repo.add_all().unwrap();
    repo.commit("turn 1").unwrap();
    repo.git(&["checkout", "main"]).unwrap();
    assert_success(&run(&[
        "privacy",
        "policy",
        "allow-memory",
        "--repo",
        "alice/app",
        "--",
        "decisions.md",
    ]));
    assert_success(&run(&[
        "distill",
        "decisions.md",
        "-y",
        "--into",
        "alice/app@talk",
    ]));
    assert!(
        git(repo.root(), &["show", "refs/heads/main:session/meta.json"]).contains(ACCOUNT),
        "the distill records the committer"
    );
    let distilled = run(&["--yes", "push", "alice/app@main"]);
    assert_success(&distilled);
    let published = git(repo.root(), &["rev-parse", "refs/heads/main"]);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), published);

    let mut record = meta::Meta::new_file_line();
    record.milestone = Some(FLAGGED.into());
    meta::write(repo.root(), &record).unwrap();
    fs::copy(
        repo.root().join("session/meta.json"),
        repo.root().join("z-copy.json"),
    )
    .unwrap();
    repo.add_all().unwrap();
    repo.commit("Milestone and its copy").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    let head = git(repo.root(), &["rev-parse", "HEAD"]);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), head);
    for path in ["session/meta.json", "z-copy.json"] {
        assert!(
            git(&remote, &["show", &format!("refs/heads/main:{path}")]).contains(FLAGGED),
            "{path}"
        );
    }
}

/// `agit on --repo` moves a folder that is on to another repository: its terminal sessions go
/// there from then on, and so does the folder's destination record, which the conversations
/// started for it on the web follow. A web binding by the device's own account moves a folder the
/// same way, through this command.
#[test]
fn turning_a_folder_on_for_another_repository_moves_it() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let hub = Hub::start(&remote_root, [38; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    // A stand-in `claude`, so a folder turned on finds a runtime to capture.
    let bin = temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("claude"), "#!/bin/sh\nexit 0\n").unwrap();
    fs::write(bin.join("claude.cmd"), "@exit /b 0\r\n").unwrap();
    let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("PATH", &path)
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    // The destination exists on the Hub; this computer has no checkout of it.
    let checkout = home.join("repos/alice/app");
    let repo = Repo::init(&checkout).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));
    fs::remove_dir_all(&checkout).unwrap();
    let folder = temp.path().join("folder");
    fs::create_dir(&folder).unwrap();
    let folder = folder.canonicalize().unwrap();
    let folder_arg = folder.to_str().unwrap();
    // The folder is on for another repository, as `agit on` records it.
    {
        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(folder.to_string_lossy().as_bytes()));
        fs::create_dir_all(home.join("projects")).unwrap();
        fs::write(
            home.join("projects")
                .join(format!("{}.json", &digest[..24])),
            serde_json::to_vec_pretty(&json!({
                "root": folder, "repository": "alice/old",
                "identity": {"hub": hub.base, "agent_id": "11111111-0000-4000-8000-000000000001"},
                "account": "alice", "account_id": "account-1", "enabled": true,
                "auto_upload": true, "history": "none", "excluded": [], "last_result": null,
            }))
            .unwrap(),
        )
        .unwrap();
    }
    let moved = run(&["--yes", "on", "--repo", "alice/app", folder_arg]);
    assert_success(&moved);
    let status = run(&["project", "status", folder_arg]);
    assert_success(&status);
    let said = String::from_utf8_lossy(&status.stdout);
    assert!(said.contains("alice/app"), "{said}");
    let records: Vec<serde_json::Value> = fs::read_dir(home.join("folder-destinations"))
        .unwrap()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|e| e == "json"))
        .map(|entry| serde_json::from_str(&fs::read_to_string(entry.path()).unwrap()).unwrap())
        .collect();
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(
        records[0]["destination"]["repository"], "alice/app",
        "{records:?}"
    );
    assert_eq!(
        records[0]["destination"]["chosen_for"], "folder",
        "{records:?}"
    );
}

/// A Gemini CLI session publishes the conversation once and the person's words only. Gemini writes
/// a reply again, whole, at each tool step: the push publishes its text, reasoning and each call
/// once, and a later turn's copy adds only the result that is new. A prompt goes out as the person
/// typed it (`displayContent`), never the `content` it was expanded into with the referenced files'
/// bodies; an older prompt with no `displayContent` has its block of referenced files cut out and
/// marked, and one whose block can't be cut cleanly is replaced whole. Context Gemini records as a
/// prompt (the session's environment) never goes out, a hook's output appended after a prompt is
/// cut and marked, and a `displayContent` holding context, or a context tag left unclosed among the
/// words, replaces the prompt with a notice. Bookkeeping (metadata, `$set`, a legacy
/// `$set.messages`), notices, usage, display fields and inline data never go out. A rewind and a
/// patch's removals and order go out as the ids they name and nothing else, so the published copy
/// reads back as the conversation Gemini resumes; what a patch writes into a message, and a patch
/// whose ids carry words, do not. A rewind to a message publication leaves out names the first
/// published message after it, since a copy holding no such message would empty its conversation. A
/// message rewound before it was ever published goes out as stubs naming it; messages a previous
/// turn published and this turn rewound keep what they published. A token whose first copy of a
/// reply held only its beginning is judged on the last copy, whole, and replaced; publishing each
/// copy would send that beginning. Every published record is one the Hub's own judgement keeps
/// unchanged. A third turn writes the reply again, once exactly as published and once with a new
/// call: each part still goes out once, and every earlier turn's published LOG stays the start of
/// the next; a push that judged a published line by its text, not its place, sends a part again.
/// Exporting with `--redact`, which judges each record alone, refuses the session.
#[test]
fn a_gemini_session_publishes_each_part_once_and_only_the_persons_words() {
    const FILE_BODY: &str = "CANARY-GEMINI-EXPANDED-FILE-BODY-41c7";
    const OLD_BODY: &str = "CANARY-GEMINI-OLDER-EXPANDED-BODY-9d02";
    const UNCLEAN: &str = "CANARY-GEMINI-UNCLEAN-PROMPT-e6b3";
    const RESULT_DISPLAY: &str = "CANARY-GEMINI-RESULT-DISPLAY-07fa";
    const DISPLAY_NAME: &str = "CANARY-GEMINI-DISPLAY-NAME-3b81";
    const INFO: &str = "CANARY-GEMINI-INFO-NOTICE-c52e";
    const SCRATCH: &str = "CANARY-GEMINI-SCRATCHPAD-PATH-8a6d";
    const LEGACY: &str = "CANARY-GEMINI-LEGACY-SET-MESSAGES-2f19";
    const MODEL: &str = "CANARY-GEMINI-MODEL-NAME-77d0";
    const INLINE: &str = "Q0FOQVJZLUdFTUlOSS1JTkxJTkUtREFUQQ";
    const TOKEN: &str = "ghp_R7kQ2mXv9LpZ4tNc8WjF3bHy6sVd1aGe5uKr";
    const TOKEN_START: &str = "ghp_R7kQ2mXv9LpZ4tNc8";
    const SESSION_CONTEXT: &str = "CANARY-GEMINI-SESSION-CONTEXT-MEMORY-5a90";
    const HOOK_CONTEXT: &str = "CANARY-GEMINI-HOOK-CONTEXT-e13d";
    const DISPLAYED_CONTEXT: &str = "CANARY-GEMINI-DISPLAYED-CONTEXT-4c7b";
    const UNCLOSED_CONTEXT: &str = "CANARY-GEMINI-UNCLOSED-CONTEXT-91fe";
    const TAKEN_BACK: &str = "CANARY-GEMINI-REWOUND-BEFORE-PUBLISHED-6e2a";
    const TAKEN_BACK_REPLY: &str = "CANARY-GEMINI-REWOUND-REPLY-b04d";
    const PATCHED: &str = "CANARY-GEMINI-PATCH-CONTENT-3f8c";
    const SMUGGLED: &str = "CANARY-GEMINI-SMUGGLED-IN-AN-ID-d71e";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [31; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    let session = meta::Meta::new(
        format!("agit-{}", "e".repeat(40)),
        "gemini-cli".into(),
        String::new(),
    );
    repo.git(&["checkout", "-b", "gemini"]).unwrap();
    let mut records: Vec<serde_json::Value> = Vec::new();
    let mut turn = |added: Vec<serde_json::Value>| {
        records.extend(added);
        let text: String = records.iter().map(|record| format!("{record}\n")).collect();
        let log = transcript::wrap_lines(&text, "gemini-cli", &session.session);
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), &session).unwrap();
        repo.add_all().unwrap();
        repo.commit(&format!("turn {}", records.len())).unwrap();
        assert_success(&run(&["--yes", "push", "alice/app@gemini"]));
        // The Hub holds each turn's published form, not the local snapshot.
        let public = git(&remote, &["rev-parse", "refs/heads/gemini"]);
        assert_ne!(public, git(repo.root(), &["rev-parse", "HEAD"]));
        let (log, _) = storage::materialize_pair_at(&remote, &public).unwrap();
        (public, log)
    };
    let call = |id: &str, status: &str, result: serde_json::Value| {
        json!({"id":id,"name":"read_file","args":{"file_path":format!("{id}.md")},"status":status,"result":result,
            "displayName":DISPLAY_NAME,"description":"Reading","resultDisplay":RESULT_DISPLAY,"renderOutputAsMarkdown":true})
    };
    let output =
        |text: &str| json!([{"functionResponse":{"name":"read_file","response":{"output":text}}}]);
    let reply = |content: &str, calls: serde_json::Value, tokens: serde_json::Value| {
        json!({"id":"m2","timestamp":"2026-11-14T01:00:01Z","type":"gemini","content":[{"text":content}],
            "thoughts":[{"subject":"Plan","description":"read the notes first","timestamp":"t"}],
            "toolCalls":calls,"tokens":tokens,"model":MODEL})
    };
    let token = |text: &str| json!({"id":"m4","timestamp":"2026-11-14T01:00:03Z","type":"gemini","content":[{"text":text}]});
    let answered = reply(
        "Reading the notes",
        json!([call("c1", "success", output("OUT-C1"))]),
        json!({"input":1,"output":2,"cached":0,"total":3}),
    );
    let (first, first_log) = turn(vec![
        json!({"sessionId":"0b4c7f7e-3f43-4d8e-9a59-1f0c2b8f4a10","projectHash":"p","startTime":"t","lastUpdated":"t","kind":"main"}),
        // The session's environment, which Gemini records as a prompt of its own.
        json!({"id":"m0","timestamp":"t","type":"user",
            "displayContent":format!("<session_context>\nMy memory: {SESSION_CONTEXT}\n</session_context>"),
            "content":[{"text":format!("<session_context>\nThis is the Gemini CLI.\nMy memory: {SESSION_CONTEXT}\n</session_context>")}]}),
        json!({"id":"m1","timestamp":"2026-11-14T01:00:00Z","type":"user",
            "displayContent":[{"text":"Summarize @notes.md"}],
            "content":[{"text":"Summarize @notes.md"},{"text":"\n--- Content from referenced files ---"},{"text":"\nContent from @notes.md:\n"},{"text":FILE_BODY},{"text":"\n--- End of content ---"}]}),
        json!({"$set":{"lastUpdated":"t"}}),
        reply(
            "Reading the notes",
            json!([call("c1", "scheduled", serde_json::Value::Null)]),
            serde_json::Value::Null,
        ),
        answered.clone(),
        json!({"id":"m3","timestamp":"t","type":"info","content":INFO}),
        token(&format!("the key starts {TOKEN_START}")),
        token(&format!("the key is {TOKEN}")),
        json!({"$set":{"memoryScratchpad":{"version":1,"touchedPaths":[SCRATCH],"toolSequence":["read_file"]}}}),
        json!({"$set":{"messages":[{"id":"x","type":"user","content":LEGACY}]}}),
    ]);
    let (second, second_log) = turn(vec![
        reply(
            "Reading the notes, edited",
            json!([
                call("c1", "success", output("OUT-C1")),
                call("c2", "executing", serde_json::Value::Null)
            ]),
            serde_json::Value::Null,
        ),
        json!({"$patch":{"updates":[{"id":"m2","toolCalls":[{"id":"c2","result":output("OUT-C2")}]}]}}),
        json!({"id":"m5","timestamp":"t","type":"user",
            "content":[{"text":"Explain @old.md"},{"text":"\n--- Content from referenced files ---"},{"text":"\nContent from @old.md:\n"},{"text":OLD_BODY},{"text":"\n--- End of content ---"}]}),
        json!({"id":"m6","timestamp":"t","type":"user","content":format!("look --- Content from referenced files --- {UNCLEAN}")}),
        json!({"id":"m7","timestamp":"t","type":"user","content":[{"text":"what is in this picture"},{"inlineData":{"mimeType":"image/png","data":INLINE}}]}),
        // A hook's output Gemini appended after the person's words.
        json!({"id":"m8","timestamp":"t","type":"user",
            "content":[{"text":"Run the tests"},{"text":format!("<hook_context>{HOOK_CONTEXT}</hook_context>")}]}),
        json!({"id":"m9","timestamp":"t","type":"user",
            "displayContent":format!("go <hook_context>{DISPLAYED_CONTEXT}</hook_context>"),
            "content":[{"text":"go"}]}),
        json!({"id":"m10","timestamp":"t","type":"user",
            "content":[{"text":format!("see <hook_context>{UNCLOSED_CONTEXT}")}]}),
    ]);
    // A later turn writes the reply again: once exactly as an earlier turn published it, once with
    // a third call. Only the third call is new.
    let (third, public_log) = turn(vec![
        answered.clone(),
        reply(
            "Reading the notes",
            json!([
                call("c1", "success", output("OUT-C1")),
                call("c2", "success", output("OUT-C2")),
                call("c3", "success", output("OUT-C3"))
            ]),
            serde_json::Value::Null,
        ),
        // The person asks, takes it back before anything is published, and goes back further,
        // to messages the previous turn published.
        json!({"id":"m11","timestamp":"t","type":"user","content":[{"text":TAKEN_BACK}]}),
        json!({"id":"m12","timestamp":"t","type":"gemini","content":[{"text":TAKEN_BACK_REPLY}]}),
        json!({"$rewindTo":"m11"}),
        json!({"$rewindTo":"m7"}),
        json!({"$patch":{"removeIds":["m6"],"orderIds":["m1","m2","m5"],
            "updates":[{"id":"m5","content":[{"text":PATCHED}]}]}}),
        json!({"$patch":{"removeIds":[format!("m5 {SMUGGLED}")]}}),
        // A rollback whose first message is a notice publication leaves out.
        json!({"id":"m13","timestamp":"t","type":"info","content":INFO}),
        json!({"id":"m14","timestamp":"t","type":"user","content":[{"text":"AFTER THE NOTICE"}]}),
        json!({"$rewindTo":"m13"}),
    ]);
    // Each turn's published commit stays as it was: the next one's LOG extends it.
    assert!(second_log.starts_with(&first_log) && public_log.starts_with(&second_log));
    for (earlier, later) in [(&first, &second), (&second, &third)] {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&remote)
                .args(["merge-base", "--is-ancestor", earlier, later])
                .status()
                .unwrap()
                .success()
        );
    }
    for canary in [
        FILE_BODY,
        OLD_BODY,
        UNCLEAN,
        RESULT_DISPLAY,
        DISPLAY_NAME,
        INFO,
        SCRATCH,
        LEGACY,
        MODEL,
        INLINE,
        TOKEN,
        TOKEN_START,
        SESSION_CONTEXT,
        HOOK_CONTEXT,
        DISPLAYED_CONTEXT,
        UNCLOSED_CONTEXT,
        "context>",
        "\"tokens\"",
        "displayContent",
        "renderOutputAsMarkdown",
        TAKEN_BACK,
        TAKEN_BACK_REPLY,
        PATCHED,
        SMUGGLED,
        "projectHash",
    ] {
        assert!(
            !public_log.contains(canary),
            "{canary} went out: {public_log}"
        );
    }
    // Every part goes out exactly once, whichever copy and turn carried it.
    for part in [
        "Summarize @notes.md",
        "Reading the notes",
        "read the notes first",
        "c1.md",
        "c2.md",
        "c3.md",
        "OUT-C1",
        "OUT-C2",
        "OUT-C3",
        "the key",
    ] {
        assert_eq!(public_log.matches(part).count(), 1, "{part}: {public_log}");
    }
    let published: Vec<serde_json::Value> = storage::parse_envelopes(&public_log)
        .unwrap()
        .into_iter()
        .map(|record| {
            assert_eq!(record.source, "gemini-cli");
            assert_eq!(
                agit::domain::publication_records::published("gemini-cli", &record.content),
                Some(record.content.clone()),
                "the Hub's judgement changes a published record"
            );
            record.content
        })
        .collect();
    let content_of = |id: &str| -> Vec<&serde_json::Value> {
        published
            .iter()
            .filter(|record| record["id"] == id)
            .filter_map(|record| record.get("content"))
            .collect()
    };
    assert_eq!(content_of("m1"), [&json!([{"text":"Summarize @notes.md"}])]);
    assert!(
        content_of("m4")[0][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("the key is ")
    );
    assert_eq!(
        content_of("m5"),
        [&json!([{"text":"Explain @old.md"},{"text":"[File content excluded by policy]"}])]
    );
    assert_eq!(
        content_of("m6"),
        [&json!([{"text":"[Content unavailable: unsupported message format]"}])]
    );
    assert!(published.iter().all(|record| record["id"] != "m0"));
    assert_eq!(
        content_of("m8"),
        [
            &json!([{"text":"Run the tests"},{"text":"[Content unavailable: unsupported content block]"}])
        ]
    );
    for unclean in ["m9", "m10"] {
        assert_eq!(
            content_of(unclean),
            [&json!([{"text":"[Content unavailable: unsupported message format]"}])]
        );
    }
    assert_eq!(
        content_of("m7"),
        [&json!([{"text":"what is in this picture"},{"text":"[Attachment omitted by policy]"}])]
    );
    // Rewound before it was published: stubs naming the messages, and the rewinds that name them.
    for taken_back in ["m11", "m12"] {
        assert!(content_of(taken_back).is_empty(), "{taken_back}");
        assert!(published.iter().any(|record| record["id"] == taken_back));
    }
    for rewind in [
        json!({"$rewindTo":"m11"}),
        json!({"$rewindTo":"m7"}),
        // The notice is not published, so the rewind names the first published message after it.
        json!({"$rewindTo":"m14"}),
    ] {
        assert!(published.contains(&rewind), "{rewind}");
    }
    assert!(!published.contains(&json!({"$rewindTo":"m13"})));
    assert!(content_of("m14").is_empty());
    assert!(
        published.contains(
            &json!({"$patch":{"updates":[],"removeIds":["m6"],"orderIds":["m1","m2","m5"]}})
        ),
        "{public_log}"
    );
    // Read back, the copy is the conversation Gemini resumes: the rewound and removed prompts
    // are gone, the ones before them stay.
    let copy: String = published
        .iter()
        .map(|record| format!("{record}\n"))
        .collect();
    let said: Vec<String> = agit::adapter::get("gemini-cli")
        .unwrap()
        .parse(&copy)
        .unwrap()
        .events
        .into_iter()
        .filter_map(|event| event.text)
        .collect();
    for kept in ["Summarize @notes.md", "Explain @old.md"] {
        assert!(
            said.iter().any(|text| text.contains(kept)),
            "{kept}: {said:?}"
        );
    }
    for gone in ["what is in this picture", "Run the tests"] {
        assert!(
            !said.iter().any(|text| text.contains(gone)),
            "{gone}: {said:?}"
        );
    }

    // Redacting and sharing judge each record alone, so they refuse this session for now.
    let refused = run(&["export", "alice/app@gemini", "--redact"]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("isn't supported yet"),
        "{refused:?}"
    );
}

/// A Pi session publishes the person's words, the replies and the tool calls with their results,
/// and nothing Pi or its extensions put into the context. A skill the person invoked goes out as
/// the words typed after it, files named on the command line as one notice, and the system prompt,
/// a `!` command and its output, an extension's message, a compaction summary, a tool result's
/// interface-only details and bookkeeping never go out. A path Pi left with `/tree` is published
/// too, in file order. Every published entry links to a published one or to none, and is one the
/// Hub's own judgement keeps unchanged. A push that sent the session as captured would carry the
/// skill's file, the inlined file and the system prompt.
///
/// The published copy, which has no session header, is what another computer shows and resumes:
/// a reader that required the header would refuse it. A privacy export projects the same words,
/// replies and tool results; a projection that did not know Pi's messages would replace each one
/// with a notice. Another computer, with an agit home and a Pi folder of its own, clones the
/// repository and resumes the conversation: the session it installs carries a uuid as Pi mints
/// one and the moment it was created, and resume reads it back by that id. A resume that took the
/// id from the file name, whose time comes first, looks for a session that doesn't exist.
#[test]
fn a_pi_session_publishes_only_the_persons_words_and_the_agents_work() {
    const SYSTEM: &str = "CANARY-PI-SYSTEM-PROMPT-AGENTS-MD-5d21";
    const SKILL_BODY: &str = "CANARY-PI-SKILL-BODY-7c40";
    const FILE_BODY: &str = "CANARY-PI-INLINED-FILE-BODY-e9a3";
    const BASH: &str = "CANARY-PI-BASH-OUTPUT-31f6";
    const EXTENSION: &str = "CANARY-PI-EXTENSION-MESSAGE-0b8d";
    const COMPACTION: &str = "CANARY-PI-COMPACTION-SUMMARY-42ce";
    const DETAILS: &str = "CANARY-PI-TOOL-DETAILS-9f17";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [31; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    let entry = |id: &str, parent: Option<&str>, body: serde_json::Value| {
        let mut entry = json!({"type":"message","id":id,"parentId":parent,"timestamp":"2026-11-14T08:00:00.000Z"});
        entry["message"] = body;
        entry
    };
    let text = |text: &str| json!([{"type":"text","text":text}]);
    let records = [
        json!({"type":"session","version":3,"id":"019a0000-0000-7000-8000-0000000000a1","timestamp":"2026-11-14T08:00:00.000Z","cwd":"/work"}),
        entry("e0000001", None, json!({"role":"system","content":SYSTEM})),
        entry(
            "e0000002",
            Some("e0000001"),
            json!({"role":"user","content":text(&format!(
                "<skill name=\"review\" location=\"/home/p/.pi/agent/skills/review/SKILL.md\">\nReferences are relative to /home/p/.pi/agent/skills/review.\n\n{SKILL_BODY}\n</skill>\n\nreview the parser"
            ))}),
        ),
        entry(
            "e0000003",
            Some("e0000002"),
            json!({"role":"assistant","content":[{"type":"text","text":"Reading it."},{"type":"toolCall","id":"call-1","name":"read","arguments":{"path":"src/parser.rs"}}],"stopReason":"toolUse"}),
        ),
        entry(
            "e0000004",
            Some("e0000003"),
            json!({"role":"toolResult","toolCallId":"call-1","toolName":"read","content":text("fn parse() {}"),"isError":false,"details":{"fullOutputPath":DETAILS}}),
        ),
        entry(
            "e0000005",
            Some("e0000004"),
            json!({"role":"bashExecution","command":"cat .env","output":BASH,"exitCode":0,"cancelled":false,"truncated":false}),
        ),
        json!({"type":"custom_message","id":"e0000006","parentId":"e0000005","timestamp":"2026-11-14T08:00:00.000Z","customType":"ext","content":EXTENSION,"display":true}),
        json!({"type":"compaction","id":"e0000007","parentId":"e0000006","timestamp":"2026-11-14T08:00:00.000Z","summary":COMPACTION,"firstKeptEntryId":"e0000002","tokensBefore":1000}),
        entry(
            "e0000008",
            Some("e0000007"),
            json!({"role":"assistant","content":text("The parser is fine."),"stopReason":"stop"}),
        ),
        // The person went back with `/tree` to the first prompt and asked again.
        entry(
            "e0000009",
            Some("e0000002"),
            json!({"role":"user","content":text(&format!(
                "<file name=\"/work/notes.txt\">\n{FILE_BODY}\n</file>\nuse these notes"
            ))}),
        ),
        entry(
            "e000000a",
            Some("e0000009"),
            json!({"role":"assistant","content":text("Using them."),"stopReason":"stop"}),
        ),
    ];
    let session = meta::Meta::new(
        format!("agit-{}", "a".repeat(40)),
        "pi".into(),
        String::new(),
    );
    repo.git(&["checkout", "-b", "pi"]).unwrap();
    let lines: String = records.iter().map(|record| format!("{record}\n")).collect();
    let log = transcript::wrap_lines(&lines, "pi", &session.session);
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    repo.add_all().unwrap();
    repo.commit("turn").unwrap();
    repo.git(&["checkout", "main"]).unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@pi"]));

    let public = git(&remote, &["rev-parse", "refs/heads/pi"]);
    let (public_log, _) = storage::materialize_pair_at(&remote, &public).unwrap();
    for canary in [
        SYSTEM, SKILL_BODY, FILE_BODY, BASH, EXTENSION, COMPACTION, DETAILS,
    ] {
        assert!(!public_log.contains(canary), "{canary}: {public_log}");
    }
    let published: Vec<serde_json::Value> = storage::parse_envelopes(&public_log)
        .unwrap()
        .into_iter()
        .map(|record| {
            assert_eq!(record.source, "pi");
            assert_eq!(
                agit::domain::publication_records::published("pi", &record.content),
                Some(record.content.clone()),
                "the Hub's judgement changes a published record"
            );
            record.content
        })
        .collect();
    let ids: Vec<&str> = published
        .iter()
        .map(|record| record["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "e0000002", "e0000003", "e0000004", "e0000008", "e0000009", "e000000a"
        ]
    );
    for record in &published {
        let parent = &record["parentId"];
        assert!(
            parent.is_null() || ids.contains(&parent.as_str().unwrap()),
            "{record}"
        );
    }
    assert_eq!(published[0]["parentId"], serde_json::Value::Null);
    assert_eq!(published[3]["parentId"], "e0000004");
    let words = |index: usize| published[index]["message"]["content"].clone();
    assert_eq!(words(0), text("review the parser"));
    assert_eq!(
        words(4),
        json!([{"type":"text","text":"[File content excluded by policy]"},{"type":"text","text":"use these notes"}])
    );

    let pi = agit::adapter::get("pi").unwrap();
    let copy: String = published
        .iter()
        .map(|record| format!("{record}\n"))
        .collect();
    let shown = pi.parse(&copy).unwrap();
    for said in ["review the parser", "Using them."] {
        assert!(
            shown
                .events
                .iter()
                .any(|event| event.text.as_deref() == Some(said)),
            "{said}"
        );
    }
    let restored = "019a0000-0000-7000-8000-0000000000b2";
    let resumed = pi.localize(&copy, restored, Path::new("/work")).unwrap();
    assert_eq!(pi.parse(&resumed).unwrap().id, restored);

    let exported = run(&["export", "alice/app@pi", "--privacy"]);
    assert_success(&exported);
    let exported = String::from_utf8_lossy(&exported.stdout);
    for kept in [
        "review the parser",
        "Reading it.",
        "fn parse() {}",
        "The parser is fine.",
        "Using them.",
    ] {
        assert!(exported.contains(kept), "{kept}: {exported}");
    }
    for canary in [
        SYSTEM, SKILL_BODY, FILE_BODY, BASH, EXTENSION, COMPACTION, DETAILS,
    ] {
        assert!(!exported.contains(canary), "{canary}: {exported}");
    }

    // The same person on another computer, with an agit home and a Pi folder of its own, resumes
    // the published conversation.
    let laptop = temp.path().join("laptop");
    let laptop_pi = temp.path().join("laptop-pi");
    startup_cache::seed(&laptop);
    save_at(
        &laptop
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let on_laptop = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &laptop)
            .env("PI_CODING_AGENT_DIR", &laptop_pi)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    assert_success(&on_laptop(&["clone", "alice/app", "--no-bind"]));
    let resumed = on_laptop(&["resume", "alice/app@pi", "--no-launch"]);
    assert_success(&resumed);
    let installed: Vec<PathBuf> = walkdir::WalkDir::new(laptop_pi.join("sessions"))
        .into_iter()
        .filter_map(Result::ok)
        .map(walkdir::DirEntry::into_path)
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .collect();
    assert_eq!(installed.len(), 1, "{installed:?}");
    let name = installed[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let header: serde_json::Value = serde_json::from_str(
        fs::read_to_string(&installed[0])
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    let id = header["id"].as_str().unwrap();
    // Named and stamped as Pi names a session it creates: the install's time, then its uuid.
    assert!(
        uuid::Uuid::try_parse(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id),
        "{header}"
    );
    assert!(name.ends_with(&format!("_{id}.jsonl")), "{name}");
    assert_ne!(header["timestamp"], "2026-01-01T00:00:00.000Z", "{header}");
    let said = String::from_utf8_lossy(&resumed.stdout);
    assert!(said.contains("pi --session"), "{said}");
}

/// A push names what it published. A push of main's files says that no session was
/// published. Asked at a terminal, the publication question is preceded by why a push that named
/// its repository and branch still asks, and the `--yes` that answers it ahead of time; Enter
/// declines and nothing goes up. With `--yes`, the push ends with the session it published and its
/// page on the Hub, by the session id of the commit the Hub received.
#[test]
fn a_push_names_each_session_it_published_with_its_page() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [33; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let said = |out: &Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    let files = run(&["--yes", "push", "alice/app@main"]);
    assert_success(&files);
    let text = said(&files);
    assert!(
        text.contains("Published the file changes on main to alice/app; no session was published."),
        "{text}"
    );
    assert!(
        !text.contains("sessions to") && !text.contains("session to"),
        "{text}"
    );

    let session = meta::Meta::new(
        format!("agit-{}", "c".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let records = [
        json!({"type":"user","uuid":"u1","parentUuid":null,"sessionId":"s","message":{"role":"user","content":"rename the flag"}}),
        json!({"type":"assistant","uuid":"u2","parentUuid":"u1","sessionId":"s","message":{"role":"assistant","content":[{"type":"text","text":"Renamed."}]}}),
    ];
    let text: String = records.iter().map(|record| format!("{record}\n")).collect();
    let log = transcript::wrap_lines(&text, "claude-code", &session.session);
    repo.git(&["checkout", "-B", "talk"]).unwrap();
    write_snapshot(repo.root(), &log, &log).unwrap();
    meta::write(repo.root(), &session).unwrap();
    repo.add_all().unwrap();
    repo.commit("talk 2").unwrap();
    repo.git(&["checkout", "main"]).unwrap();

    #[cfg(all(unix, feature = "rc"))]
    {
        const QUESTION: &str = "Publish the reviewed sessions to alice/app on";
        let (code, screen) = at_terminal(
            temp.path(),
            &home,
            &hub.base,
            &["push", "alice/app@talk"],
            &[QUESTION],
        );
        assert_eq!(code, 0, "{screen}");
        let why = screen
            .find("asked although the repository and branch are named: it confirms the preview above before anything is published; `agit push alice/app --branch=talk --yes` answers it ahead of time")
            .unwrap_or_else(|| panic!("{screen}"));
        assert!(
            screen.find(QUESTION).is_some_and(|asked| why < asked),
            "{screen}"
        );
        assert!(screen.contains("Publication cancelled."), "{screen}");
        assert!(
            git(&remote, &["for-each-ref", "refs/heads/talk"]).is_empty(),
            "{screen}"
        );
    }

    let pushed = run(&["--yes", "push", "alice/app@talk"]);
    assert_success(&pushed);
    let text = said(&pushed);
    let received: meta::Meta = serde_json::from_str(&git(
        &remote,
        &["show", &format!("refs/heads/talk:{}", meta::FILE)],
    ))
    .unwrap();
    assert!(meta::is_bare_id(&received.session), "{received:?}");
    assert!(
        text.contains(&format!(
            "Published 1 session to alice/app:\n  alice/app@talk: {}/@alice/app/s/{}\n",
            hub.base, received.session
        )),
        "{text}"
    );
    assert!(!text.contains("Published reviewed sessions"), "{text}");
    // The file line that went up before is not published again, so it isn't named.
    assert!(!text.contains("file changes on main"), "{text}");
}

/// The folder's first answer counts the saved turns the Hub hasn't received, from local evidence:
/// every saved turn before anything was published; after a hand push and one more turn, one, from
/// the accepted publication record, though a push fetches no tracking ref; with a tracking ref,
/// one, from the Hub head's mapped source. The row and the answer agree that the Hub holds an older
/// copy. A count taken from the tracking ref alone calls every turn missing after the hand push.
#[test]
fn the_folder_answer_counts_the_turns_the_hub_has_not_received() {
    use sha2::{Digest, Sha256};
    const NATIVE: &str = "eeeeeeee-0000-4000-8000-000000000503";
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [35; 32]);
    save_at(
        &home
            .join("credentials")
            .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
        &HubCredential {
            account_id: Some("account-1".into()),
            username: "alice".into(),
            email: None,
            hub: Some(hub.base.clone()),
            access_token: "synthetic-access".into(),
            refresh_token: "synthetic-refresh".into(),
            access_expires_at: "2099-01-01T00:00:00Z".into(),
            refresh_expires_at: "2099-01-01T00:00:00Z".into(),
        },
    )
    .unwrap();
    let work = temp.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let work = work.canonicalize().unwrap();
    let run = |args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(&work)
            .env("AGIT_HOME", &home)
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Source Writer"]).unwrap();
    repo.git(&["config", "user.email", "source@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&["--yes", "push", "alice/app@main"]));

    // The folder is bound to alice/app and its conversation records into alice/app@talk.
    let bindings = home.join("workspaces");
    fs::create_dir_all(&bindings).unwrap();
    let id = &hex::encode(Sha256::digest(work.to_string_lossy().as_bytes()))[..16];
    fs::write(
        bindings.join(format!("{id}.json")),
        serde_json::to_vec(&json!({"dir": work, "repo": "alice/app"})).unwrap(),
    )
    .unwrap();
    let store = agit::domain::store::Store::at(home.join("store"));
    let mut claim = agit::domain::link::Link::new("claude-code", NATIVE, Some(&work));
    claim.owner = Some("alice".into());
    claim.agent = Some("app".into());
    claim.branch = Some("talk".into());
    agit::domain::link::write(&store, &claim).unwrap();

    let session_id = format!("agit-{}", "5".repeat(40));
    let mut records = String::new();
    let mut settle = |turn: u32| {
        records.push_str(&format!(
            "{}\n{}\n",
            json!({"type":"user","sessionId":NATIVE,"cwd":work,"uuid":format!("u{turn}"),
                "parentUuid":null,"message":{"role":"user","content":format!("Step {turn}.")}}),
            json!({"type":"assistant","sessionId":NATIVE,"cwd":work,"uuid":format!("a{turn}"),
                "parentUuid":format!("u{turn}"),
                "message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}})
        ));
        let log = transcript::wrap_lines(&records, "claude-code", &session_id);
        write_snapshot(repo.root(), &log, &log).unwrap();
        let mut session = meta::Meta::new(
            session_id.clone(),
            "claude-code".into(),
            work.to_string_lossy().into_owned(),
        );
        session.turn = Some(turn);
        meta::write(repo.root(), &session).unwrap();
        repo.add_all().unwrap();
        repo.commit(&format!("Turn {turn}")).unwrap();
    };
    let folder = |expected_upload: &str, expected_turns: u32, line: &str| {
        let out = run(&["--json", "status"]);
        assert_success(&out);
        let document: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let answer = &document["result"]["value"]["folder"]["conversations"][0];
        assert_eq!(answer["target"], "alice/app@talk", "{document:#}");
        assert_eq!(answer["upload"], expected_upload, "{document:#}");
        assert_eq!(answer["unreceived_turns"], expected_turns, "{document:#}");
        let row = document["result"]["value"]["sessions"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["session_id"] == NATIVE)
            .cloned()
            .unwrap_or_else(|| panic!("{document:#}"));
        assert_eq!(row["upload"], answer["upload"], "{row:#}");
        let text = run(&["status"]);
        assert_success(&text);
        let text = String::from_utf8_lossy(&text.stdout).into_owned();
        assert!(text.contains(line), "{line}\n---\n{text}");
    };

    repo.git(&["checkout", "--quiet", "-B", "talk", "main"])
        .unwrap();
    settle(1);
    settle(2);
    folder(
        "not_uploaded",
        2,
        "alice/app@talk: 2 saved turns not yet uploaded; the Hub has no copy of it yet",
    );

    // A hand push fetches no tracking ref; the accepted record says what the Hub took.
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    assert!(
        repo.git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/remotes/origin/talk"
        ])
        .is_err()
    );
    folder(
        "uploaded",
        0,
        "This folder's conversation is uploaded to alice/app.",
    );
    settle(3);
    folder(
        "waiting",
        1,
        "alice/app@talk: 1 saved turn not yet uploaded; the Hub has an older copy of it",
    );

    // With a tracking ref, its mapped source counts too.
    assert_success(&run(&["--yes", "push", "alice/app@talk"]));
    git(
        repo.root(),
        &[
            "fetch",
            "--quiet",
            remote.to_str().unwrap(),
            "+refs/heads/talk:refs/remotes/origin/talk",
        ],
    );
    settle(4);
    folder(
        "waiting",
        1,
        "alice/app@talk: 1 saved turn not yet uploaded; the Hub has an older copy of it",
    );

    // Unknowns stay unknown. The branch now holds another session, so what the record accepted of
    // its name, and the Hub head its tracking ref names, are on no history of this one: no older
    // copy is claimed, and nothing is counted, with the tracking ref or without it.
    let mut other = meta::Meta::new(
        format!("agit-{}", "6".repeat(40)),
        "claude-code".into(),
        work.to_string_lossy().into_owned(),
    );
    other.turn = Some(1);
    meta::write(repo.root(), &other).unwrap();
    repo.add_all().unwrap();
    let tree = git(repo.root(), &["write-tree"]);
    let orphan = git(
        repo.root(),
        &["commit-tree", &tree, "-m", "another session"],
    );
    git(repo.root(), &["update-ref", "refs/heads/talk", &orphan]);
    let unknown = |line: &str| {
        let out = run(&["--json", "status"]);
        assert_success(&out);
        let document: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let answer = &document["result"]["value"]["folder"]["conversations"][0];
        assert!(answer["unreceived_turns"].is_null(), "{document:#}");
        // The session row reads the same evidence as the answer.
        let row = document["result"]["value"]["sessions"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["session_id"] == NATIVE)
            .cloned()
            .unwrap_or_else(|| panic!("{document:#}"));
        assert_eq!(row["upload"], answer["upload"], "{row:#}");
        let text = String::from_utf8_lossy(&run(&["status"]).stdout).into_owned();
        assert!(text.contains(line), "{line}\n---\n{text}");
        answer["upload"].clone()
    };
    assert!(
        unknown("alice/app@talk: whether the Hub has it can't be read here").is_null(),
        "a tracking ref of another session's history is unknown, not waiting"
    );
    repo.git(&["update-ref", "-d", "refs/remotes/origin/talk"])
        .unwrap();
    assert!(
        unknown("alice/app@talk: whether the Hub has it can't be read here").is_null(),
        "an unproven older copy is unknown, not waiting"
    );
    // Without its Hub identity pin the checkout's record can't be read, and that proves nothing
    // about what was published: no count.
    repo.git(&["config", "--unset", "agit.remoteIdentity"])
        .unwrap();
    unknown("alice/app@talk:");
}

/// A rule imported from another device changes newly captured events, while accepted plain
/// history stays byte-identical. A failed rule stream cannot turn ordinary publication into a gate.
#[test]
fn synchronized_blocks_protect_new_capture_without_rewriting_or_gating_plain_publication() {
    let temp = tempfile::tempdir().unwrap();
    let remote_root = temp.path().join("remote");
    let remote = remote_root.join("alice/app.git");
    let hub = Hub::start(&remote_root, [25; 32]);
    let (source, home) = (temp.path().join("source"), temp.path().join("destination"));
    for directory in [&source, &home] {
        startup_cache::seed(directory);
        save_at(
            &directory
                .join("credentials")
                .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
            &HubCredential {
                account_id: Some("account-1".into()),
                username: "alice".into(),
                email: None,
                hub: Some(hub.base.clone()),
                access_token: "synthetic-access".into(),
                refresh_token: "synthetic-refresh".into(),
                access_expires_at: "2099-01-01T00:00:00Z".into(),
                refresh_expires_at: "2099-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
    }
    let command = |directory: &Path| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", directory)
            .env("AGIT_HUB_URL", &hub.base)
            .env("AGIT_SKIP_SETUP", "1")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env("CI", "1")
            .env("AGIT_TUI", "0");
        command
    };
    let run = |directory: &Path, args: &[&str]| {
        command(directory)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let value = "ordinary violet harbor phrase";
    let mut registration = command(&source)
        .args(["secrets", "add", "harbor", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    registration
        .stdin
        .take()
        .unwrap()
        .write_all(value.as_bytes())
        .unwrap();
    assert_success(&registration.wait_with_output().unwrap());
    assert_success(&run(&source, &["__privacy-sync-v1", &hub.base]));
    hub.rules.lock().unwrap().unavailable = true;
    assert_success(&run(&home, &["__privacy-sync-v1", &hub.base]));
    let capture = |id: &str| {
        let mut worker = command(&home)
            .arg("__privacy-worker-v1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = json!({"type":"user","uuid":id,"message":{"role":"user","content":value}})
            .to_string()
            + "\n";
        let request =
            json!({"repo":null,"mode":"protect_jsonl","text":input,"context":""}).to_string();
        let stdin = worker.stdin.as_mut().unwrap();
        stdin
            .write_all(&(request.len() as u32).to_be_bytes())
            .unwrap();
        stdin.write_all(request.as_bytes()).unwrap();
        stdin.flush().unwrap();
        let stdout = worker.stdout.as_mut().unwrap();
        let mut size = [0; 4];
        stdout.read_exact(&mut size).unwrap();
        let length = u32::from_be_bytes(size) as usize;
        assert!(length < 1024 * 1024);
        let mut bytes = vec![0; length];
        stdout.read_exact(&mut bytes).unwrap();
        let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let _ = worker.kill();
        let _ = worker.wait();
        assert_eq!(result["status"], "complete");
        result["content"].as_str().unwrap().to_owned()
    };
    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    repo.git(&["config", "http.userAgent", TRANSPORT_USER_AGENT])
        .unwrap();
    repo.git(&["config", "user.name", "Fixture Writer"])
        .unwrap();
    repo.git(&["config", "user.email", "fixture@example.invalid"])
        .unwrap();
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    fs::write(repo.root().join("README.md"), "Shared file\n").unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    assert_success(&run(&home, &["--yes", "push", "alice/app@main"]));
    repo.git(&["checkout", "-b", "work"]).unwrap();
    let metadata = meta::Meta::new(
        format!("agit-{}", "c".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let save = |input: &str| {
        let log = transcript::wrap_lines(input, "claude-code", &metadata.session);
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), &metadata).unwrap();
        repo.add_all().unwrap();
        repo.commit("Captured turn").unwrap();
        git(repo.root(), &["rev-parse", "HEAD"])
    };
    let first = capture("first-capture");
    assert!(first.contains(value));
    let before = save(&first);
    let tree_before = git(repo.root(), &["rev-parse", &format!("{before}^{{tree}}")]);
    assert_success(&run(&home, &["--yes", "push", "alice/app@work"]));
    let accepted = git(&remote, &["rev-parse", "refs/heads/work"]);
    let accepted_tree = git(&remote, &["rev-parse", &format!("{accepted}^{{tree}}")]);
    let accepted_events = git(
        &remote,
        &["ls-tree", "-r", "--name-only", &accepted, meta::EVENTS_DIR],
    );
    hub.rules.lock().unwrap().unavailable = false;
    assert_success(&run(&home, &["__privacy-sync-v1", &hub.base]));
    let next = capture("second-capture");
    assert!(!next.contains(value));
    let after = save(&(first.clone() + &next));
    hub.rules.lock().unwrap().unavailable = true;
    assert_success(&run(&home, &["__privacy-sync-v1", &hub.base]));
    assert_success(&run(&home, &["--yes", "push", "alice/app@work"]));
    assert_eq!(
        git(repo.root(), &["rev-parse", &format!("{before}^{{tree}}")]),
        tree_before
    );
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{accepted}^{{tree}}")]),
        accepted_tree
    );
    assert_ne!(git(&remote, &["rev-parse", "refs/heads/work"]), accepted);
    assert_eq!(git(repo.root(), &["rev-parse", "HEAD"]), after);
    assert_eq!(
        git(repo.root(), &["rev-parse", &format!("{after}^")]),
        before
    );
    for path in accepted_events.lines() {
        assert_eq!(
            git(&remote, &["rev-parse", &format!("{accepted}:{path}")]),
            git(&remote, &["rev-parse", &format!("refs/heads/work:{path}")]),
            "accepted event bytes must be carried unchanged"
        );
    }
}

/// A folder bound to alice/app with automatic upload on, whose Claude Code conversations each
/// settle onto a branch of their own and upload at their turn ends, for `agit project undrop`.
/// A turn's capture and upload run detached and may still be talking to the Hub when a test ends,
/// so the Hub is declared first and stops before the home and its sign-in are removed: a request
/// that late is refused, never sent without a token.
struct UndropLab {
    hub: Hub,
    temp: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
    repo: Repo,
    remote: PathBuf,
}

impl UndropLab {
    fn new(seed: u8) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("agit");
        startup_cache::seed(&home);
        let remote_root = temp.path().join("remote");
        let remote = remote_root.join("alice/app.git");
        let hub = Hub::start(&remote_root, [seed; 32]);
        save_at(
            &home
                .join("credentials")
                .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
            &HubCredential {
                account_id: Some("account-1".into()),
                username: "alice".into(),
                email: None,
                hub: Some(hub.base.clone()),
                access_token: "synthetic-access".into(),
                refresh_token: "synthetic-refresh".into(),
                access_expires_at: "2099-01-01T00:00:00Z".into(),
                refresh_expires_at: "2099-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
        let work = temp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let work = work.canonicalize().unwrap();
        let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
        for (key, value) in [
            ("http.userAgent", TRANSPORT_USER_AGENT),
            ("user.name", "Source Writer"),
            ("user.email", "source@example.invalid"),
            ("agit.autoPush", "true"),
        ] {
            repo.git(&["config", key, value]).unwrap();
        }
        meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
        fs::write(repo.root().join("README.md"), "Shared file").unwrap();
        repo.add_all().unwrap();
        repo.commit("File line").unwrap();
        let lab = Self {
            temp,
            home,
            work,
            repo,
            remote,
            hub,
        };
        assert_success(&lab.run(&["--yes", "push", "alice/app@main"], None));
        assert_success(&lab.run(
            &[
                "--yes",
                "project",
                "bind",
                lab.work.to_str().unwrap(),
                "--repo",
                "alice/app",
                "--history",
                "none",
            ],
            None,
        ));
        lab.change_policy(&|policy| policy["auto_upload"] = json!(true));
        lab
    }

    fn run(&self, args: &[&str], input: Option<String>) -> Output {
        let mut child = self.spawn(args);
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(input.unwrap_or_default().as_bytes())
            .unwrap();
        drop(stdin);
        child.wait_with_output().unwrap()
    }

    /// `agit args` started in the folder, its stdin, stdout and stderr piped.
    fn spawn(&self, args: &[&str]) -> std::process::Child {
        self.spawn_with(args, &[])
    }

    /// `agit args` as a folder's worker starts a background child: marked so.
    fn run_background(&self, args: &[&str]) -> Output {
        self.spawn_with(args, &[("AGIT_AUTO_PUSH", "1")])
            .wait_with_output()
            .unwrap()
    }

    /// [`Self::spawn`] with `env` added.
    fn spawn_with(&self, args: &[&str], env: &[(&str, &str)]) -> std::process::Child {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in git_command(self.temp.path()).get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        if args.starts_with(&["hooks", "settle"]) || args.contains(&"save") {
            desktop_settings(&mut command, &self.hub.base);
        }
        command
            .current_dir(&self.work)
            .env("AGIT_HOME", &self.home)
            .env("AGIT_HUB_URL", &self.hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env("AGIT_SECRETS_KEYSTORE", "file")
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(args)
            .spawn()
            .unwrap()
    }

    fn said(output: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    fn change_policy(&self, change: &dyn Fn(&mut serde_json::Value)) {
        for entry in fs::read_dir(self.home.join("projects")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "json")
                && path.file_stem().is_some_and(|stem| stem.len() == 24)
            {
                let mut policy: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                change(&mut policy);
                fs::write(&path, serde_json::to_vec(&policy).unwrap()).unwrap();
            }
        }
    }

    /// The folder's policy lock file, as a capture of the folder holds it.
    fn folder_lock(&self) -> PathBuf {
        fs::read_dir(self.home.join("projects"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension().is_some_and(|e| e == "json")
                    && path.file_stem().is_some_and(|stem| stem.len() == 24)
            })
            .unwrap()
            .with_extension("lock")
    }

    fn excluded(&self) -> Vec<String> {
        let mut excluded = Vec::new();
        self.change_policy(&|_| {});
        for entry in fs::read_dir(self.home.join("projects")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "json")
                && path.file_stem().is_some_and(|stem| stem.len() == 24)
            {
                let policy: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                for key in policy["excluded"].as_array().unwrap() {
                    excluded.push(key.as_str().unwrap().to_owned());
                }
            }
        }
        excluded
    }

    fn withheld(&self) -> Vec<serde_json::Value> {
        fs::read(self.home.join("projects/withheld"))
            .ok()
            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
            .unwrap_or_default()
    }

    fn drop_record(&self, branch: &str) -> Option<Vec<u8>> {
        use sha2::Digest as _;
        let name = &hex::encode(sha2::Sha256::digest(format!("alice/app@{branch}")))[..24];
        fs::read(self.home.join(format!("projects/dropped/{name}.json"))).ok()
    }

    fn link(&self, session: &str) -> PathBuf {
        self.home
            .join("store/claude-code")
            .join(format!("{session}.json"))
    }

    fn branches(&self) -> std::collections::BTreeSet<String> {
        git(
            self.repo.root(),
            &["for-each-ref", "--format=%(refname:short)", "refs/heads/"],
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }

    fn tip(&self, branch: &str) -> String {
        git(
            self.repo.root(),
            &["rev-parse", &format!("refs/heads/{branch}")],
        )
    }

    fn on_hub(&self, branch: &str) -> String {
        git(
            &self.remote,
            &[
                "for-each-ref",
                "--format=%(objectname)",
                &format!("refs/heads/{branch}"),
            ],
        )
    }

    /// Ends a turn of `session`'s transcript (one more prompt and answer) through its Stop hook,
    /// and waits for `done`: the folder's worker runs detached from the hook.
    fn turn(&self, session: &str, turn: u32, done: &dyn Fn() -> bool) {
        let transcript = self
            .temp
            .path()
            .join(".claude/projects")
            .join(agit::domain::store::slug_for(&self.work))
            .join(format!("{session}.jsonl"));
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let cwd = self.work.to_string_lossy();
        let mut records = fs::read_to_string(&transcript).unwrap_or_default();
        records.push_str(&format!(
            "{}\n{}\n",
            json!({"type":"user","sessionId":session,"cwd":cwd,"uuid":format!("u{turn}"),
                "parentUuid":(turn > 1).then(|| format!("a{}", turn - 1)),
                "timestamp":format!("2026-11-02T00:00:0{turn}.000Z"),
                "message":{"role":"user","content":format!("step {turn}")}}),
            json!({"type":"assistant","sessionId":session,"cwd":cwd,"uuid":format!("a{turn}"),
                "parentUuid":format!("u{turn}"),
                "timestamp":format!("2026-11-02T00:00:0{turn}.500Z"),
                "message":{"role":"assistant","stop_reason":"end_turn",
                    "content":[{"type":"text","text":"done"}]}}),
        ));
        fs::write(&transcript, records).unwrap();
        assert_success(
            &self.run(
                &["hooks", "settle", "--runtime", "claude-code"],
                Some(
                    json!({"session_id":session,"cwd":self.work,"transcript_path":transcript,
                    "hook_event_name":"Stop"})
                    .to_string(),
                ),
            ),
        );
        let deadline = Instant::now() + Duration::from_secs(90);
        while !done() {
            assert!(Instant::now() < deadline, "the turn's outcome never came");
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// The first turn of `session`: the folder captures it on a new branch and uploads it.
    fn first_turn(&self, session: &str) -> String {
        let before = self.branches();
        let found = std::cell::RefCell::new(None);
        self.turn(session, 1, &|| {
            let new = self.branches().difference(&before).next().cloned();
            let uploaded = new
                .as_ref()
                .is_some_and(|branch| !self.on_hub(branch).is_empty());
            *found.borrow_mut() = new;
            uploaded
        });
        found.into_inner().unwrap()
    }
}

/// `agit project undrop` puts back exactly what `agit project drop` of a branch took: the same
/// claim, byte for byte, on the same branch, and the folder's exclusion. A second drop keeps the
/// record the first wrote, so after a whole drop, with no claim left, the undo still has it. The
/// conversation's next turn settles onto its old branch and uploads by itself. An undo that wrote
/// a fresh claim, a second drop that recorded what was left (nothing), or an undo that left the
/// exclusion would each fail here.
#[test]
fn an_undropped_branch_records_and_uploads_its_conversation_again() {
    const SESSION: &str = "a1a1a1a1-0000-4000-8000-000000000491";
    let lab = UndropLab::new(37);
    let branch = lab.first_turn(SESSION);
    let target = format!("alice/app@{branch}");
    let claim = fs::read(lab.link(SESSION)).unwrap();

    assert_success(&lab.run(&["project", "drop", &target], None));
    assert!(!lab.link(SESSION).exists());
    assert!(lab.excluded().contains(&format!("claude-code:{SESSION}")));
    let record = lab.drop_record(&branch).expect("the drop is recorded");
    assert_success(&lab.run(&["project", "drop", &target], None));
    assert_eq!(
        lab.drop_record(&branch),
        Some(record),
        "a second drop keeps the record"
    );

    let undone = lab.run(&["project", "undrop", &target], None);
    assert_success(&undone);
    let said = UndropLab::said(&undone);
    for expected in [
        format!("{target} is back: the claude-code conversation {SESSION} records into it again."),
        "Its turns upload by themselves again.".to_owned(),
    ] {
        assert!(said.contains(&expected), "{expected}\n---\n{said}");
    }
    assert_eq!(fs::read(lab.link(SESSION)).unwrap(), claim);
    assert!(!lab.excluded().contains(&format!("claude-code:{SESSION}")));
    assert!(lab.withheld().is_empty(), "{:?}", lab.withheld());
    assert_eq!(lab.drop_record(&branch), None);

    let before = (lab.branches(), lab.tip(&branch), lab.on_hub(&branch));
    lab.turn(SESSION, 2, &|| lab.on_hub(&branch) != before.2);
    assert_eq!(lab.branches(), before.0, "no new branch");
    assert_ne!(lab.tip(&branch), before.1);
}

/// A background refresh updates only the published branch, even when local fetch settings request
/// tags and pruning. It preserves other refs and asks nothing after the account signs out.
#[test]
fn a_background_fetch_refreshes_only_its_branch_and_requires_sign_in() {
    let lab = UndropLab::new(53);
    let local_main = git(lab.repo.root(), &["rev-parse", "refs/heads/main"]);
    for (key, value) in [
        ("user.name", "Synthetic"),
        ("user.email", "synthetic@example.invalid"),
    ] {
        git(&lab.remote, &["config", key, value]);
    }
    let remote_main = git(&lab.remote, &["rev-parse", "refs/heads/main"]);
    let tree = git(&lab.remote, &["rev-parse", "refs/heads/main^{tree}"]);
    let advanced = git(
        &lab.remote,
        &[
            "commit-tree",
            &tree,
            "-p",
            &remote_main,
            "-m",
            "Published branch advances",
        ],
    );
    let unrelated = git(
        &lab.remote,
        &["commit-tree", &tree, "-m", "Unrelated remote history"],
    );
    git(
        &lab.remote,
        &["update-ref", "refs/heads/unrelated", &unrelated],
    );
    git(
        &lab.remote,
        &["update-ref", "refs/tags/unrelated", &unrelated],
    );
    for reference in ["refs/remotes/origin/retained", "refs/tags/retained"] {
        git(lab.repo.root(), &["update-ref", reference, &local_main]);
    }
    for (key, value) in [
        ("remote.origin.tagopt", "--tags"),
        ("fetch.prune", "true"),
        ("fetch.pruneTags", "true"),
    ] {
        git(lab.repo.root(), &["config", key, value]);
    }
    let before = lab.branches();
    lab.turn("e3e3e3e3-0000-4000-8000-000000000360", 1, &|| {
        lab.branches().difference(&before).any(|branch| {
            let published = lab.on_hub(branch);
            !published.is_empty()
                && lab
                    .repo
                    .git_opt(&["rev-parse", &format!("refs/remotes/origin/{branch}")])
                    == Some(published)
        })
    });
    assert!(!lab.repo.has_ref("refs/tags/unrelated"));
    assert!(lab.repo.git_opt(&["cat-file", "-e", &unrelated]).is_none());

    git(&lab.remote, &["update-ref", "refs/heads/main", &advanced]);
    let args = ["fetch", "alice/app", "--branch", "main"];
    let fetched = lab.run_background(&args);
    assert_success(&fetched);
    assert_eq!(
        git(lab.repo.root(), &["rev-parse", "refs/remotes/origin/main"]),
        advanced
    );
    assert_eq!(
        git(lab.repo.root(), &["rev-parse", "refs/heads/main"]),
        local_main
    );
    for reference in ["refs/remotes/origin/retained", "refs/tags/retained"] {
        assert_eq!(git(lab.repo.root(), &["rev-parse", reference]), local_main);
    }
    assert!(!lab.repo.has_ref("refs/remotes/origin/unrelated"));
    assert!(!lab.repo.has_ref("refs/tags/unrelated"));
    assert!(lab.repo.git_opt(&["cat-file", "-e", &unrelated]).is_none());
    assert!(UndropLab::said(&fetched).contains("alice/app fetched"));

    let invalid = lab.run_background(&["fetch", "alice/app", "--branch", "*"]);
    assert_eq!(invalid.status.code(), Some(2));
    assert!(!lab.repo.has_ref("refs/remotes/origin/unrelated"));

    fs::remove_dir_all(lab.home.join("credentials")).unwrap();
    let skipped = lab.run_background(&args);
    assert_success(&skipped);
    assert!(
        UndropLab::said(&skipped).contains("nothing fetched, nothing asked"),
        "{}",
        UndropLab::said(&skipped)
    );
}

/// An undo changes nothing when something took the branch's place or still holds it, and finishes
/// what an interrupted undo began:
/// - its claims already written back, and a turn settled onto the branch since, a rerun finishes;
/// - the conversation saved into a new branch since the drop: refused, the new claim untouched;
/// - a branch held back because its conversation started outside the folder before the drop: the
///   claim comes back, the hold stays and the output names it;
/// - a drop made before agit kept a record: with a conversation, nothing changes; without one, only
///   the drop is lifted.
/// - signed out: the undo says the turns upload again after `agit login`, not that they do now;
/// - the folder bound to another repository since the drop: a drop run again and the undo leave
///   that repository's settings as they are, and say so.
/// An undo that overwrote a newer claim, cleared another hold, or guessed at an old drop would
/// fail here.
#[test]
fn undrop_finishes_its_own_work_and_changes_nothing_that_moved() {
    const RESUMED: &str = "b2b2b2b2-0000-4000-8000-000000000491";
    const MOVED: &str = "c3c3c3c3-0000-4000-8000-000000000491";
    const OUTSIDE: &str = "d4d4d4d4-0000-4000-8000-000000000491";
    let lab = UndropLab::new(39);

    // Interrupted after writing the claim back; a turn settled before the rerun.
    let branch = lab.first_turn(RESUMED);
    let target = format!("alice/app@{branch}");
    let claim = fs::read(lab.link(RESUMED)).unwrap();
    assert_success(&lab.run(&["project", "drop", &target], None));
    fs::write(lab.link(RESUMED), &claim).unwrap();
    let tip = lab.tip(&branch);
    lab.turn(RESUMED, 2, &|| lab.tip(&branch) != tip);
    assert_success(&lab.run(&["project", "undrop", &target], None));
    assert!(!lab.excluded().contains(&format!("claude-code:{RESUMED}")));
    assert!(lab.withheld().is_empty(), "{:?}", lab.withheld());
    assert_eq!(lab.drop_record(&branch), None);

    // Saved into another branch since the drop.
    let branch = lab.first_turn(MOVED);
    let target = format!("alice/app@{branch}");
    assert_success(&lab.run(&["project", "drop", &target], None));
    assert_success(&lab.run(&["--json", "save", MOVED], None));
    let newer = fs::read(lab.link(MOVED)).unwrap();
    let held = lab.withheld();
    let refused = lab.run(&["project", "undrop", &target], None);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        UndropLab::said(&refused).contains(&format!(
            "can't bring {target} back: the claude-code conversation {MOVED} records somewhere else now; nothing changed"
        )),
        "{}",
        UndropLab::said(&refused)
    );
    assert_eq!(fs::read(lab.link(MOVED)).unwrap(), newer);
    assert_eq!(lab.withheld(), held);
    assert!(lab.drop_record(&branch).is_some());

    // Held back for another reason before the drop.
    let branch = lab.first_turn(OUTSIDE);
    let target = format!("alice/app@{branch}");
    let mut held = lab.withheld();
    held.push(json!({"repository":"alice/app","branch":branch,
        "session":format!("claude-code:{OUTSIDE}"),"reason":"started_outside","announced":true}));
    fs::write(
        lab.home.join("projects/withheld"),
        serde_json::to_vec(&held).unwrap(),
    )
    .unwrap();
    assert_success(&lab.run(&["project", "drop", &target], None));
    let undone = lab.run(&["project", "undrop", &target], None);
    assert_success(&undone);
    assert!(
        UndropLab::said(&undone)
            .contains("It is still held back from upload because the conversation started outside the project folder."),
        "{}",
        UndropLab::said(&undone)
    );
    assert!(lab.link(OUTSIDE).exists());
    assert!(
        lab.withheld()
            .iter()
            .any(|r| r["branch"] == branch && r["reason"] == "started_outside")
    );

    // Dropped before agit kept a record.
    let mut held = lab.withheld();
    held.push(json!({"repository":"alice/app","branch":"old-with",
        "session":"claude-code:e5e5e5e5-0000-4000-8000-000000000491","reason":"dropped","announced":true}));
    held.push(json!({"repository":"alice/app","branch":"old-without",
        "session":null,"reason":"dropped","announced":true}));
    fs::write(
        lab.home.join("projects/withheld"),
        serde_json::to_vec(&held).unwrap(),
    )
    .unwrap();
    let kept = lab.run(&["project", "undrop", "alice/app@old-with"], None);
    assert!(!kept.status.success(), "{kept:?}");
    assert!(
        UndropLab::said(&kept).contains("was dropped before agit kept what it needs to bring the conversation back; nothing changed"),
        "{}",
        UndropLab::said(&kept)
    );
    assert_success(&lab.run(&["project", "undrop", "alice/app@old-without"], None));
    let left: Vec<_> = lab
        .withheld()
        .iter()
        .filter_map(|r| r["branch"].as_str().map(str::to_owned))
        .collect();
    assert!(
        left.contains(&"old-with".to_owned()) && !left.contains(&"old-without".to_owned()),
        "{left:?}"
    );

    // Signed out: the undo says the turns upload again only after `agit login`, as the start
    // notice does.
    const SIGNED_OUT: &str = "f6f6f6f6-0000-4000-8000-000000000491";
    let branch = lab.first_turn(SIGNED_OUT);
    let target = format!("alice/app@{branch}");
    assert_success(&lab.run(&["project", "drop", &target], None));
    let credential = lab.home.join("credentials").join(format!(
        "{}.json",
        config::hub_host_key(&lab.hub.base).unwrap()
    ));
    let saved = fs::read(&credential).unwrap();
    fs::remove_file(&credential).unwrap();
    let undone = lab.run(&["project", "undrop", &target], None);
    assert_success(&undone);
    let said = UndropLab::said(&undone);
    assert!(
        said.contains("agit isn't signed in: after `agit login` its turns are saved and upload to alice/app by themselves again.")
            && !said.contains("Its turns upload by themselves again."),
        "{said}"
    );
    fs::write(&credential, saved).unwrap();

    // The folder bound to another repository after the drop: a drop run again after an
    // interruption, and the undo, leave that repository's settings as they are, and say so.
    const REBOUND: &str = "a7a7a7a7-0000-4000-8000-000000000491";
    let branch = lab.first_turn(REBOUND);
    let target = format!("alice/app@{branch}");
    let claim = fs::read(lab.link(REBOUND)).unwrap();
    let left_out = format!("claude-code:{REBOUND}");
    assert_success(&lab.run(&["project", "drop", &target], None));
    lab.change_policy(&|policy| {
        policy["repository"] = json!("alice/other");
        policy["excluded"] = json!([]);
    });
    let moved = "isn't bound to alice/app any more, so its settings were left as they are.";
    fs::write(lab.link(REBOUND), &claim).unwrap();
    let again = lab.run(&["project", "drop", &target], None);
    assert_success(&again);
    assert!(
        UndropLab::said(&again).contains(moved),
        "{}",
        UndropLab::said(&again)
    );
    assert!(
        !lab.excluded().contains(&left_out),
        "a drop run again changed the other repository's folder"
    );
    lab.change_policy(&|policy| policy["excluded"] = json!([left_out.clone()]));
    let undone = lab.run(&["project", "undrop", &target], None);
    assert_success(&undone);
    let said = UndropLab::said(&undone);
    assert!(
        said.contains(moved)
            && said.contains(&format!(
                "{target} is back: the claude-code conversation {REBOUND} records into it again."
            )),
        "{said}"
    );
    assert!(
        lab.excluded().contains(&left_out),
        "the undo changed the other repository's folder"
    );
    assert_eq!(fs::read(lab.link(REBOUND)).unwrap(), claim);
}

/// A drop takes its locks in the order every other path takes them: the folders' first, then the
/// branch's, then each claim's. A capture holds its folder's lock while the import it waits on
/// takes the branch's. So while a capture holds the folder, a drop waiting for it holds nothing
/// that import needs, and both finish. A drop that took the branch's lock first and then waited
/// for the folder's would leave the import, the capture and itself waiting for ever.
#[test]
fn a_drop_waiting_for_a_folder_holds_no_branch_lock() {
    use std::io::BufRead as _;
    const SESSION: &str = "f8f8f8f8-0000-4000-8000-000000000491";
    let lab = UndropLab::new(43);
    let branch = lab.first_turn(SESSION);
    let target = format!("alice/app@{branch}");

    // The capture: the folder's lock held.
    let folder = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lab.folder_lock())
        .unwrap();
    fs2::FileExt::lock_exclusive(&folder).unwrap();

    // The drop starts, and says when it is waiting for the folder.
    let mut dropping = lab.spawn(&["project", "drop", &target]);
    std::mem::drop(dropping.stdin.take().unwrap());
    let stderr = dropping.stderr.take().unwrap();
    let (waiting, waits) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut said = String::new();
        for line in std::io::BufReader::new(stderr).lines() {
            let line = line.unwrap();
            if line
                .contains("waiting for another agit process to release the project operation lock")
            {
                let _ = waiting.send(());
            }
            said.push_str(&line);
            said.push('\n');
        }
        said
    });
    waits
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("the drop waits for the folder's lock");

    // The import the capture waits on takes the branch's lock.
    let (store, repository, wanted) = (
        agit::domain::store::Store::at(lab.home.join("store")),
        "alice/app".to_owned(),
        branch.clone(),
    );
    let (taken, takes) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let guard = agit::domain::link::lock_branch(&store, &repository, &wanted);
        let _ = taken.send(guard.is_ok());
    });
    let took = takes.recv_timeout(std::time::Duration::from_secs(20));
    fs2::FileExt::unlock(&folder).unwrap();
    assert_eq!(
        took,
        Ok(true),
        "the drop held the branch's lock while it waited for the folder's"
    );
    let status = dropping.wait().unwrap();
    let said = reader.join().unwrap();
    assert!(status.success(), "{said}");
    assert!(!lab.link(SESSION).exists(), "{said}");
}

#[test]
fn cross_hub_delivery_keeps_unheld_foreign_placeholders_while_reprojecting_held_secrets() {
    use agit::domain::privacy::{
        detector::placeholder,
        dictionary::{Label, Origin, Record},
        keys,
        storage::Store,
    };
    use agit::domain::session_privacy::AccountIdentity;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agit");
    startup_cache::seed(&home);
    let source_root = temp.path().join("source");
    let target_root = temp.path().join("target");
    let source = Hub::start(&source_root, [35; 32]);
    let target = Hub::start(&target_root, [36; 32]);
    for hub in [&source, &target] {
        save_at(
            &home
                .join("credentials")
                .join(format!("{}.json", config::hub_host_key(&hub.base).unwrap())),
            &HubCredential {
                account_id: Some("account-1".into()),
                username: "alice".into(),
                email: None,
                hub: Some(hub.base.clone()),
                access_token: "synthetic-access".into(),
                refresh_token: "synthetic-refresh".into(),
                access_expires_at: "2099-01-01T00:00:00Z".into(),
                refresh_expires_at: "2099-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
    }
    let run = |hub: &Hub, args: &[&str]| {
        let environment = git_command(temp.path());
        let mut command = Command::new(env!("CARGO_BIN_EXE_agit"));
        command.env_clear_local();
        for (name, value) in environment.get_envs() {
            if let Some(value) = value {
                command.env(name, value);
            }
        }
        command
            .current_dir(temp.path())
            .env("AGIT_HOME", &home)
            .env("CODEX_HOME", home.join("codex"))
            .env("CLAUDE_CONFIG_DIR", home.join("claude"))
            .env("AGIT_HUB_URL", &hub.base)
            .env("CI", "1")
            .env("AGIT_TUI", "0")
            .env("AGIT_USE_SYSTEM_GIT", "1")
            .env(
                "AGIT_SECRETS_KEYSTORE",
                if cfg!(unix) { "file" } else { "os" },
            )
            .stdin(Stdio::null())
            .args(args)
            .output()
            .unwrap()
    };

    let repo = Repo::init(&home.join("repos/alice/app")).unwrap();
    for (key, value) in [
        ("http.userAgent", TRANSPORT_USER_AGENT),
        ("user.name", "Source Writer"),
        ("user.email", "source@example.invalid"),
        ("commit.gpgsign", "false"),
    ] {
        repo.git(&["config", key, value]).unwrap();
    }
    meta::write(repo.root(), &meta::Meta::new_file_line()).unwrap();
    repo.add_all().unwrap();
    repo.commit("File line").unwrap();
    repo.git(&["checkout", "-b", "work"]).unwrap();

    // Seed a locally held secret in the target account's dictionary AND in the source account's
    // dictionary, plus create an unheld foreign placeholder literal that neither dictionary holds.
    let secret = "AKIA2E7YQXK4NMZ5VJ3T";
    let mut held_token = String::new();
    for hub in [&source, &target] {
        let owner = keys::owner(&hub.base, "account-1").unwrap();
        let mut dictionary = Store::open(
            &keys::owner_directory(&home.join("privacy"), &owner).join("dictionary"),
            Some(owner),
        )
        .unwrap();
        let record = if held_token.is_empty() {
            let record = Record::new(
                &dictionary.dictionary_id,
                secret,
                Origin::RepositoryUser,
                Label::secret("explicit-block"),
            )
            .unwrap();
            held_token = record.token.clone();
            record
        } else {
            Record {
                token: held_token.clone(),
                original: secret.into(),
                origins: std::collections::BTreeSet::from([Origin::RepositoryUser]),
            }
        };
        dictionary
            .append(std::slice::from_ref(&record), None)
            .unwrap();
    }
    let foreign = placeholder::typed_token("secret", "credential").unwrap();

    let mut metadata = meta::Meta::new(
        format!("agit-{}", "d".repeat(40)),
        "claude-code".into(),
        "/work".into(),
    );
    metadata.session_privacy = None;
    metadata.committer_account = Some(AccountIdentity::new(&source.base, "account-1").unwrap());
    let save = |metadata: &meta::Meta, contents: &[&str], message: &str| {
        let log = transcript::wrap_lines(
            &contents
                .iter()
                .map(|content| {
                    format!(
                        "{}\n",
                        json!({"type":"user","message":{"role":"user","content":content}})
                    )
                })
                .collect::<String>(),
            "claude-code",
            &metadata.session,
        );
        write_snapshot(repo.root(), &log, &log).unwrap();
        meta::write(repo.root(), metadata).unwrap();
        repo.add_all().unwrap();
        assert!(repo.commit(message).unwrap());
    };

    // Initial cross-Hub delivery succeeds with a locally held secret.
    save(&metadata, &[&format!("token {held_token}")], "Turn 1");
    assert_success(&run(
        &source,
        &["--yes", "push", "alice/app@work", "--to-hub", &target.base],
    ));

    // Subsequent ordinary push on the delivered checkout quotes an unheld foreign placeholder
    // alongside the locally held secret (and also in metadata title).
    metadata.committer_account = Some(AccountIdentity::new(&target.base, "account-1").unwrap());
    metadata.turn = Some(2);
    metadata.title = Some(format!("Investigating {foreign}"));
    save(
        &metadata,
        &[
            &format!("token {held_token}"),
            &format!("quoted foreign placeholder {foreign} alongside {held_token}"),
        ],
        "Turn 2",
    );
    assert_success(&run(&target, &["--yes", "push", "alice/app@work"]));

    let remote = target_root.join("alice/app.git");
    let published = git(&remote, &["rev-parse", "refs/heads/work"]);
    let public_log = storage::materialize_at(&remote, &published, meta::LOG_FILE).unwrap();
    assert!(
        public_log.contains(&foreign),
        "unheld foreign placeholder literal should stay verbatim: {public_log}"
    );
    assert!(
        !public_log.contains(secret),
        "locally held secret must stay protected after delivery re-projection: {public_log}"
    );
    let published_meta: serde_json::Value = serde_json::from_str(&git(
        &remote,
        &["show", &format!("{published}:session/meta.json")],
    ))
    .unwrap();
    assert_eq!(
        published_meta["title"].as_str(),
        Some(format!("Investigating {foreign}").as_str())
    );
}
