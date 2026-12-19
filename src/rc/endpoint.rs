//! Shared executor endpoint routing keeps transport admission outside the executor.

mod cloud;
mod enqueue_receipt;
mod input_receipt;
mod output;
pub(crate) mod receipts;

use output::ClientOutput;

use super::admission::{Admission, Work};
use super::local::{Listener, Stream};
use crate::protocol::{CallerClaim, ErrorCode, Frame, RequestId, RpcError};
use anyhow::{Context, ensure};
use std::{collections::HashMap, path::PathBuf};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
};

pub const WORKSPACE: &str = "local-owner";
pub const MAX_FRAME: usize = 8 * 1024 * 1024;
const MAX_CLIENTS: usize = 16;
const MAX_CLOUD_CLIENTS: usize = 32;
const CLIENT_QUEUE: usize = 256;
const MAX_PENDING: usize = 64;
/// A live controller probes its route more often than this, so a cloud client silent for this
/// long has lost its controller and may give its slot to a new one. Evicting a live route would
/// only make it redial into the slot it was evicted for.
const EVICTION_IDLE: std::time::Duration = std::time::Duration::from_secs(60);

/// Read a bounded record without allocating an attacker-selected line length.
async fn read_record<R: AsyncBufRead + Unpin>(reader: &mut R) -> crate::Result<Option<Vec<u8>>> {
    let mut record = Vec::new();
    loop {
        let bytes = reader.fill_buf().await?;
        if bytes.is_empty() {
            ensure!(record.is_empty(), "incomplete RPC record");
            return Ok(None);
        }
        let end = bytes.iter().position(|b| *b == b'\n').map(|n| n + 1);
        let take = end.unwrap_or(bytes.len());
        ensure!(
            record.len() + take <= MAX_FRAME,
            "RPC record exceeds size limit"
        );
        record.extend_from_slice(&bytes[..take]);
        reader.consume(take);
        if end.is_some() {
            return Ok(Some(record));
        }
    }
}

pub(super) fn validate_request(frame: &Frame) -> Result<(), RpcError> {
    if frame.id.is_none()
        || frame.method.is_none()
        || frame.result.is_some()
        || frame.error.is_some()
        || frame.caller.is_some()
        || frame.stream.is_some()
        || frame.seq.is_some()
    {
        return Err(RpcError::new(
            ErrorCode::MalformedFrame,
            "executor RPC accepts requests without caller metadata",
        ));
    }
    if frame
        .params_workspace_id()
        .is_some_and(|id| id != WORKSPACE)
    {
        return Err(RpcError::new(
            ErrorCode::WorkspaceNotFound,
            "executor RPC cannot address another workspace",
        ));
    }
    Ok(())
}

fn authorize(mut frame: Frame, client: u64) -> Result<Frame, RpcError> {
    validate_request(&frame)?;
    frame.caller = Some(CallerClaim {
        account_id: Some(format!("local:{client}")),
        username: None,
        role: "owner".into(),
        workspace_id: WORKSPACE.into(),
    });
    Ok(frame)
}

enum Incoming {
    Request(u64, Box<Frame>),
    Closed(u64),
}
struct Client {
    output: ClientOutput,
    task: tokio::task::JoinHandle<()>,
    peers: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    peer_slots: std::sync::Arc<tokio::sync::Semaphore>,
    cloud: Option<super::cloud::ingress::Client>,
    /// The last request received or event delivered.
    active: std::time::Instant,
    /// Dropped with the client, which tells its accepted reads that nobody awaits them.
    requester: tokio::sync::watch::Sender<()>,
}

/// The least recently active cloud client with no request in flight and nothing heard or sent
/// within [`EVICTION_IDLE`].
fn idle_cloud_client(clients: &HashMap<u64, Client>, pending: &PendingRequests) -> Option<u64> {
    clients
        .iter()
        .filter(|(id, client)| {
            client
                .cloud
                .as_ref()
                .is_some_and(|guard| !guard.in_flight())
                && client.active.elapsed() >= EVICTION_IDLE
                && !pending.values().any(|(owner, ..)| owner == *id)
        })
        .min_by_key(|(_, client)| client.active)
        .map(|(id, _)| *id)
}

struct MessageReceipt {
    digest: Vec<u8>,
    response: Option<Frame>,
    created: std::time::Instant,
}

type PendingRequests = HashMap<RequestId, (u64, RequestId, Option<String>, Work)>;

enum ReceiptEvent {
    Claimed {
        frame: Frame,
        key: String,
        result: Box<crate::Result<(receipts::Receipt, bool)>>,
    },
    Finished {
        frame: Frame,
        key: String,
        not_sent: bool,
        replay: Option<super::outbound::ReplayBatch>,
    },
}

/// A duplicate gets the original's result. While the original is still in flight it gets a
/// retryable pending status, so its sender asks again and receives that result; an original
/// without a result and not in flight was interrupted by a restart and stays uncertain.
fn receipt_response(
    entry: &MessageReceipt,
    digest: &[u8],
    id: RequestId,
    in_flight: bool,
) -> Frame {
    let mut response = if entry.digest != digest {
        Frame::error_response(
            id.clone(),
            RpcError::new(
                ErrorCode::SessionBusy,
                "message ID was already used with different content",
            ),
        )
    } else if let Some(response) = &entry.response {
        response.clone()
    } else if in_flight {
        let mut error = RpcError::new(
            ErrorCode::SessionBusy,
            "this message is still being delivered; its result follows shortly",
        );
        error.data =
            Some(serde_json::json!({"outcome":"pending","retryable":true,"retry_after_ms":1000}));
        Frame::error_response(id.clone(), error)
    } else {
        let mut error = RpcError::new(
            ErrorCode::SessionBusy,
            "message acceptance is unconfirmed; check the conversation before sending more input",
        );
        error.data = Some(serde_json::json!({"outcome":"unknown","retryable":false}));
        Frame::error_response(id.clone(), error)
    };
    response.id = Some(id);
    response
}

async fn deliver_response(
    mut frame: Frame,
    replay: Option<super::outbound::ReplayBatch>,
    pending: &mut PendingRequests,
    clients: &mut HashMap<u64, Client>,
    diagnostics: &Option<super::diagnostics::Log>,
) {
    let Some((client, original, _, work)) = frame.id.as_ref().and_then(|id| pending.remove(id))
    else {
        return;
    };
    frame.id = Some(original);
    if let Some(log) = diagnostics {
        log.response(client, &frame);
    }
    if let Some(peer) = clients.get(&client) {
        if let Some(cloud) = &peer.cloud {
            cloud.observe_response(&frame);
        }
        let result = if peer.output.is_recovery(&frame) {
            // Internal replay uses the same authority admission and projection as a client RPC.
            // Its receipt is consumed here; only recovered stream frames go to the transport.
            if peer
                .cloud
                .as_ref()
                .is_some_and(|cloud| !matches!(cloud.project(&frame.to_json()), Ok(Some(_))))
            {
                clients.remove(&client);
                return;
            }
            if let Some(log) = diagnostics {
                log.record("executor.event_recovery_response", serde_json::json!({"client_id":client,"frames":replay.as_ref().map(|batch|batch.frames.len()),"error_code":frame.error.as_ref().map(|error|error.code)}));
            }
            peer.output.recover(&frame, replay, work)
        } else if let Some(replay) = replay {
            let frames = replay.frames.len();
            let result = peer.output.send_replay(frame.to_json(), replay, work);
            if let Some(log) = diagnostics {
                log.record("executor.replay_queued", serde_json::json!({"client_id":client,"request_id":frame.id,"frames":frames,"succeeded":result.is_ok()}));
            }
            // A replay that cannot be queued is answered as busy; the reader subscribes again
            // from its cursor instead of losing its connection.
            result.or_else(|work| {
                let mut error = RpcError::new(
                    ErrorCode::SessionBusy,
                    "the viewer is catching up; subscribe again shortly",
                );
                error.data = Some(serde_json::json!({"retryable":true,"retry_after_ms":1000}));
                let id = frame.id.clone().unwrap_or(RequestId::Num(0));
                peer.output
                    .send_work(Frame::error_response(id, error).to_json(), work)
            })
        } else {
            peer.output.send_work(frame.to_json(), work)
        };
        if result.is_err() {
            if let Some(log) = diagnostics {
                log.record(
                    "executor.client_closed",
                    serde_json::json!({"client_id":client,"reason":"response_output_capacity"}),
                );
            }
            clients.remove(&client);
        }
    }
}

fn message_key(frame: &Frame) -> Option<String> {
    if !matches!(frame.method(), "turn.start" | "turn.steer") {
        return None;
    }
    let params = frame.params.as_ref()?;
    let id = params.get("client_msg_id")?.as_str()?;
    let session = params.get("session_id")?.as_str()?;
    Some(serde_json::json!([frame.method(), session, id]).to_string())
}

fn message_digest(frame: &Frame) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    Sha256::digest(serde_json::to_vec(&frame.params).unwrap_or_default()).to_vec()
}
impl Drop for Client {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn attach(
    socket: Stream,
    client: u64,
    input: mpsc::Sender<Incoming>,
    controller: &agit_controller::Controller,
) -> Client {
    let (reader, mut writer) = tokio::io::split(socket);
    let (stop, mut stopped) = tokio::sync::watch::channel(());
    let (output, mut messages) = ClientOutput::channel(stop);
    let peers = std::sync::Arc::new(std::sync::Mutex::new(
        std::collections::HashSet::<String>::new(),
    ));
    let interests = peers.clone();
    let event_output = output.clone();
    let mut events = controller.subscribe();
    let task = tokio::spawn(async move {
        let read = async {
            let mut reader = BufReader::new(reader);
            while let Some(record) = read_record(&mut reader).await? {
                let frame: Frame = serde_json::from_slice(&record)?;
                input
                    .send(Incoming::Request(client, Box::new(frame)))
                    .await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let write = async {
            while let Some(message) = messages.next().await? {
                let output::Next::Write(message) = message else {
                    if let output::Next::Recover(frame) = message {
                        input.send(Incoming::Request(client, frame)).await?;
                    }
                    continue;
                };
                writer.write_all(message.record.as_bytes()).await?;
                writer.write_all(b"\n").await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let forward = async {
            loop {
                // Lag terminates this client so its next attachment can replay.
                // Other clients retain independent cursors and output budgets.
                let event = events.recv().await.map_err(|_| ())?;
                let subscribed = interests
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .contains(event.peer_id());
                if subscribed {
                    event_output
                        .send_waiting(
                            super::peers::notification(&event).to_json(),
                            std::time::Duration::from_secs(2),
                        )
                        .await?;
                }
            }
            #[allow(unreachable_code)]
            Ok::<_, ()>(())
        };
        tokio::select! { _ = read => {}, _ = write => {}, _ = forward => {}, _ = stopped.changed() => {} }
        let _ = input.send(Incoming::Closed(client)).await;
    });
    Client {
        output,
        task,
        peers,
        peer_slots: std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_PENDING)),
        cloud: None,
        active: std::time::Instant::now(),
        requester: tokio::sync::watch::channel(()).0,
    }
}

/// Logs a refused controller and answers it over its authenticated tunnel. `detail` is the
/// admission failure; a refusal without one was answered from memory.
fn refuse(
    ingress: &cloud::Ingress,
    accepted: super::cloud::host::Authenticated,
    refusal: &super::cloud::refusal::Refusal,
    detail: Option<&str>,
    diagnostics: &Option<super::diagnostics::Log>,
) {
    let (grant_id, source_id) = (accepted.grant.id.clone(), accepted.grant.source.id.clone());
    let delivered = ingress.refuse(accepted, refusal);
    if let Some(log) = diagnostics {
        log.record(
            "cloud.controller_rejected",
            serde_json::json!({
                "grant_id":grant_id, "source_id":source_id, "reason":refusal.reason(),
                "retryable":refusal.retryable(), "error_code":refusal.code(),
                "detail":detail, "remembered":detail.is_none(), "delivered":delivered,
            }),
        );
    }
}

/// The most a machine's description may serialize to. A controller refuses a description over its
/// own cap and the machine shows offline, so the description stays well under the smallest cap a
/// controller in use has, whatever the machine holds.
const DESCRIPTION_BUDGET: usize = 48 * 1024;

/// `description` within [`DESCRIPTION_BUDGET`]: past it, every runtime's slash commands are left
/// out and counted in its `commands_omitted`, which is all that grows with what a person
/// installed.
fn bounded_description(mut description: serde_json::Value) -> serde_json::Value {
    if description.to_string().len() <= DESCRIPTION_BUDGET {
        return description;
    }
    if let Some(capabilities) = description
        .get_mut("capabilities")
        .and_then(serde_json::Value::as_object_mut)
    {
        for capability in capabilities.values_mut() {
            let dropped = capability
                .get("commands")
                .and_then(serde_json::Value::as_array)
                .map_or(0, Vec::len);
            if dropped == 0 {
                continue;
            }
            let omitted = capability
                .get("commands_omitted")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            capability["commands"] = serde_json::json!([]);
            capability["commands_omitted"] = serde_json::json!(omitted + dropped as u64);
        }
    }
    description
}

/// What this daemon tells a controller about itself on `machine.describe`. `agit_version` is the
/// release number the daemon was built from, the one a person quotes, so someone who has only the
/// browser can say which release their machine runs; `build_id` identifies the exact build for
/// negotiation and is not meant to be read.
fn machine_description(
    machine: super::identity::Identity,
    instance: &str,
    capabilities: std::collections::BTreeMap<String, crate::protocol::RuntimeCapability>,
    build_id: &str,
    rpc_features: &[String],
    diagnostic_log: Option<&std::path::Path>,
) -> serde_json::Value {
    let mut description = serde_json::json!({"protocol_version":1,"authority":"local-owner","machine":machine,"instance_id":instance,"epoch":1,"workspace_id":WORKSPACE,"capabilities":capabilities,"max_frame_bytes":MAX_FRAME,"history":{"version":2,"runtimes":["codex","claude-code","opencode","antigravity-cli"],"snapshot":true}});
    description["build_id"] = serde_json::json!(build_id);
    description["agit_version"] = serde_json::json!(env!("CARGO_PKG_VERSION"));
    description["rpc_features"] = serde_json::json!(rpc_features);
    description["diagnostic_log"] = serde_json::json!(diagnostic_log);
    description
}

pub async fn serve(
    listener: Listener,
    outbound: super::outbound::OutboundRx,
    events: mpsc::Sender<super::link::LinkEvent>,
    controller: std::sync::Arc<agit_controller::Controller>,
    daemon: super::build_identity::DaemonIdentity,
    admission: Admission,
) -> crate::Result<()> {
    let identity = super::identity::identity()?;
    let instance = daemon.instance_id;
    let diagnostics = match super::diagnostics::Log::open(&instance) {
        Ok(log) => {
            log.record(
                "daemon.started",
                serde_json::json!({"version":env!("CARGO_PKG_VERSION")}),
            );
            super::diagnostics::install(&log);
            Some(log)
        }
        Err(error) => {
            eprintln!("agitd: structured diagnostics unavailable: {error}");
            None
        }
    };
    let capabilities = tokio::task::spawn_blocking(|| {
        super::harness::drivable()
            .into_iter()
            .map(|capability| (capability.runtime.clone(), capability))
            .collect::<std::collections::BTreeMap<_, _>>()
    })
    .await?;
    let description = bounded_description(machine_description(
        identity,
        &instance,
        capabilities,
        &daemon.build_id,
        &daemon.rpc_features,
        diagnostics.as_ref().map(|log| log.path()),
    ));
    let cloud = cloud::Ingress::start(diagnostics.clone())?;
    serve_described(
        listener,
        outbound,
        events,
        description,
        controller,
        diagnostics,
        Some(cloud),
        admission,
        Some(receipts::Store::at(
            crate::infra::config::agit_home()?.join("desktop-rc/message-receipts"),
        )),
    )
    .await
}

#[cfg(all(test, unix))]
pub(in crate::rc) async fn serve_test_cloud(
    listener: Listener,
    outbound: super::outbound::OutboundRx,
    events: mpsc::Sender<super::link::LinkEvent>,
    incoming: mpsc::Receiver<super::cloud::host::Authenticated>,
    registry: super::cloud::ingress::Registry,
) -> crate::Result<()> {
    let identity = super::build_identity::DaemonIdentity::current()?;
    serve_described(
        listener,
        outbound,
        events,
        serde_json::json!({"workspace_id":WORKSPACE,"rpc_features":identity.rpc_features}),
        super::peers::controller()?,
        None,
        Some(cloud::Ingress::fixed(incoming, registry)),
        Admission::default(),
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_described(
    #[allow(unused_mut)] mut listener: Listener,
    mut outbound: super::outbound::OutboundRx,
    events: mpsc::Sender<super::link::LinkEvent>,
    description: serde_json::Value,
    controller: std::sync::Arc<agit_controller::Controller>,
    diagnostics: Option<super::diagnostics::Log>,
    mut cloud: Option<cloud::Ingress>,
    admission: Admission,
    receipt_store: Option<receipts::Store>,
) -> crate::Result<()> {
    let (input, mut incoming) = mpsc::channel::<Incoming>(256);
    let mut clients = HashMap::<u64, Client>::new();
    let history_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(4));
    let mut pending = PendingRequests::new();
    let mut receipt_tasks = tokio::task::JoinSet::new();
    let mut receipts = HashMap::<String, MessageReceipt>::new();
    let mut serial = 0_u64;
    let discovery_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
    let peer_slots = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_PENDING * MAX_CLIENTS));
    let mut peer_states = controller.subscribe();
    let cloud_clients = std::sync::Arc::new(super::cloud::Clients::default());
    let mut cloud_admissions = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            Some(completed) = receipt_tasks.join_next(), if !receipt_tasks.is_empty() => {
                match completed.context("message receipt task stopped")? {
                    ReceiptEvent::Claimed { frame, key, result } => {
                        let id = frame.id.clone().context("message claim has no request ID")?;
                        match *result {
                            Ok((_, true)) => {
                                events.send(super::link::LinkEvent::Frame { epoch:1, frame:Box::new(frame) }).await?;
                            }
                            result => {
                                let response = match result {
                                    Ok((saved, false)) => {
                                        let entry = MessageReceipt { digest:saved.digest, response:saved.response, created:std::time::Instant::now() };
                                        let response = receipt_response(&entry, &message_digest(&frame), id, false);
                                        receipts.insert(key, entry);
                                        response
                                    }
                                    Err(error) => {
                                        eprintln!("agitd: message claim is unavailable: {error}");
                                        let mut error = RpcError::new(ErrorCode::RuntimeUnavailable,
                                            "Message acceptance could not be verified. Check the conversation before sending more input.");
                                        error.data = Some(serde_json::json!({"outcome":"unknown","retryable":false}));
                                        Frame::error_response(id, error)
                                    }
                                    Ok((_, true)) => unreachable!(),
                                };
                                deliver_response(response, None, &mut pending, &mut clients, &diagnostics).await;
                            }
                        }
                    }
                    ReceiptEvent::Finished { frame, key, not_sent, replay } => {
                        if not_sent { receipts.remove(&key); }
                        else if let Some(entry) = receipts.get_mut(&key) { entry.response = Some(frame.clone()); }
                        deliver_response(frame, replay, &mut pending, &mut clients, &diagnostics).await;
                    }
                }
            }
            Some(accepted) = async { cloud.as_mut().unwrap().incoming.recv().await }, if cloud.is_some() => {
                let ingress = cloud.as_mut().unwrap();
                if let Some(refusal) = ingress.remembered(&accepted.grant) {
                    refuse(ingress, accepted, &refusal, None, &diagnostics);
                    continue;
                }
                let attached = clients.values().filter(|client| client.cloud.is_some()).count();
                if attached + cloud_admissions.len() >= MAX_CLOUD_CLIENTS {
                    let Some(idle) = idle_cloud_client(&clients, &pending) else {
                        let refusal = super::cloud::refusal::Refusal::capacity(format!("{attached} cloud clients attached"));
                        refuse(ingress, accepted, &refusal, Some("capacity"), &diagnostics);
                        continue;
                    };
                    if let Some(log) = &diagnostics {
                        log.record("cloud.client_evicted", serde_json::json!({"client_id":idle,"idle_ms":clients[&idle].active.elapsed().as_millis(),"grant_id":accepted.grant.id}));
                    }
                    clients.remove(&idle);
                }
                let admission = ingress.registry.admitted(accepted.grant.clone());
                cloud_admissions.spawn(async move { (accepted, admission.await) });
            }
            Some(admitted) = cloud_admissions.join_next(), if !cloud_admissions.is_empty() => {
                let Ok((accepted, guard)) = admitted else { continue; };
                let guard = match guard {
                    Ok(guard) => guard,
                    Err(error) => {
                        let refusal = super::cloud::refusal::Refusal::classify(&error);
                        let ingress = cloud.as_mut().context("cloud admission outlived its ingress")?;
                        ingress.remember(&accepted.grant, &refusal);
                        refuse(ingress, accepted, &refusal, Some(&error.to_string()), &diagnostics);
                        continue;
                    }
                };
                serial = serial.checked_add(1).context("client identity exhausted")?;
                if let Some(log) = &diagnostics {
                    log.record("cloud.client_attached", serde_json::json!({"client_id":serial,"grant_id":accepted.grant.id,"source_id":accepted.grant.source.id,"principal":accepted.grant.caller,"grant_expires_at_ms":accepted.grant.expires_at_ms}));
                }
                clients.insert(serial, cloud::attach(accepted, guard, serial, input.clone(), diagnostics.clone()));
            }
            state = peer_states.recv() => {
                if let Some(log) = &diagnostics {
                    match state {
                        Ok(agit_controller::Event::State { status }) => log.peer(&status),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => log.record("peer.log_gap", serde_json::json!({"missed":missed})),
                        _ => {},
                    }
                }
            }
            accepted = listener.accept() => {
                let (socket, _) = accepted?;
                // A peer can disappear before its credentials are read. Reject
                // that connection without terminating the shared listener.
                if super::local::authenticate_client(&socket).is_err() || clients.values().filter(|client| client.cloud.is_none()).count() >= MAX_CLIENTS { continue; }
                serial = serial.checked_add(1).context("local client identity exhausted")?;
                clients.insert(serial, attach(socket, serial, input.clone(), &controller));
            }
            Some(message) = incoming.recv() => match message {
                Incoming::Closed(client) => {
                    clients.remove(&client);
                    // Accepted work remains tracked until its response, even if its viewer leaves.
                }
                Incoming::Request(client, raw) => {
                    let Some(peer) = clients.get_mut(&client) else { continue };
                    if let Some(log) = &diagnostics { log.request(client, &raw); }
                    peer.active = std::time::Instant::now();
                    let original_id = raw.id.clone().unwrap_or(RequestId::Num(0));
                    let authorized = if let Some(guard) = &peer.cloud {
                        match guard.authorize(*raw) {
                            Ok(frame) => Ok(frame),
                            Err(super::cloud::ingress::Rejection::Reply(error)) => Err(error),
                            Err(super::cloud::ingress::Rejection::Close) => {
                                if let Some(log) = &diagnostics { log.record("cloud.client_rejected", serde_json::json!({"client_id":client,"reason":"invalid_or_active_request_id_or_capacity"})); }
                                clients.remove(&client);
                                continue;
                            }
                        }
                    } else { authorize(*raw, client) };
                    let authorized = authorized.map(|mut frame| {
                        frame.authority.requested_by(peer.requester.subscribe());
                        frame
                    });
                    let Some(work) = admission.enter() else {
                        let response = Frame::error_response(original_id, RpcError::new(ErrorCode::SessionBusy,
                            "local daemon is restarting; nothing was accepted"));
                        let _ = peer.output.try_send(response.to_json());
                        continue;
                    };
                    match authorized {
                        Ok(frame) if frame.method().starts_with("peer.") => {
                            if matches!(frame.method(), "peer.connect" | "peer.connect_cloud")
                                && let Some(id) = frame.params.as_ref().and_then(|p| p.get("peer_id")).and_then(serde_json::Value::as_str) {
                                    let mut peers = peer.peers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if peers.len() >= 64 || id.len() > 256 {
                                        let _ = peer.output.send_work(Frame::error_response(original_id, RpcError::new(ErrorCode::SessionBusy, "peer subscription capacity exceeded")).to_json(), work);
                                        continue;
                                    }
                                    peers.insert(id.into());
                            }
                            let Ok(permit) = peer.peer_slots.clone().try_acquire_owned() else {
                                let response = Frame::error_response(original_id, RpcError::new(ErrorCode::SessionBusy, "too many peer requests"));
                                let _ = peer.output.send_work(response.to_json(), work);
                                continue;
                            };
                            let Ok(global_permit) = peer_slots.clone().try_acquire_owned() else {
                                let _ = peer.output.send_work(Frame::error_response(original_id, RpcError::new(ErrorCode::SessionBusy, "peer request capacity exhausted")).to_json(), work);
                                continue;
                            };
                            let controller = controller.clone();
                            let cloud_clients = cloud_clients.clone();
                            let output = peer.output.clone();
                            let diagnostics = diagnostics.clone();
                            tokio::spawn(async move {
                                let _permit = (permit, global_permit);
                                let response = super::peers::dispatch(&controller, &cloud_clients, frame).await;
                                if let Some(log) = &diagnostics { log.response(client, &response); }
                                let _ = output.send_work(response.to_json(), work);
                            });
                        }
                        Ok(frame) if matches!(frame.method(), "session.inputReceipt" | "session.ownerInputReceipt" | "session.enqueueReceipt") => {
                            let queue = frame.method()=="session.enqueueReceipt";
                            if queue && peer.cloud.is_none(){
                                let response = Frame::error_response(original_id,RpcError::new(ErrorCode::Forbidden,"a session controller is required"));
                                let _ = peer.output.send_work(response.to_json(),work);
                                continue;
                            }
                            let key = input_receipt::key(&frame).and_then(|key| match &peer.cloud {
                                Some(guard) => Some(guard.receipt_key(key, &frame)),
                                None if frame.method() == "session.inputReceipt" => Some(key),
                                None => None,
                            });
                            let store = receipt_store.clone();
                            let output = peer.output.clone();
                            let Ok(permit) = discovery_slots.clone().try_acquire_owned() else {
                                let response = Frame::error_response(original_id, RpcError::new(ErrorCode::SessionBusy,"receipt reader busy"));
                                let _ = output.send_work(response.to_json(), work);
                                continue;
                            };
                            tokio::spawn(async move {
                                let _permit = permit;
                                let response = if queue {
                                    enqueue_receipt::inspect(frame,original_id).await
                                }else{
                                    input_receipt::inspect(frame, original_id, store, key).await
                                };
                                let _ = output.send_work(response.to_json(), work);
                            });
                        }
                        Ok(frame) if frame.method() == "machine.describe" => {
                            let response = Frame::response(original_id, description.clone());
                            if let Some(log) = &diagnostics { log.response(client, &response); }
                            if peer.output.send_work(response.to_json(), work).is_err() { clients.remove(&client); }
                        }
                        Ok(frame) if matches!(frame.method(), "runtime.models" | "session.goal.read") => {
                            let output = peer.output.clone();
                            let slots = discovery_slots.clone();
                            let diagnostics = diagnostics.clone();
                            tokio::spawn(async move {
                                let permit = tokio::select! {
                                    permit = tokio::time::timeout(std::time::Duration::from_secs(30), slots.acquire_owned()) => permit.ok().and_then(Result::ok),
                                    // A departed requester gives its place in the queue to a live one.
                                    () = frame.authority.until_departed() => None,
                                };
                                let response = match (permit, frame.authority.check()) {
                                    (None, _) => Frame::error_response(original_id, RpcError::new(ErrorCode::SessionBusy, "Runtime inspection is busy; try again shortly")),
                                    (Some(_), Err(error)) => Frame::error_response(original_id, error),
                                    (Some(_permit), Ok(())) => {
                                        let is_goal = frame.method() == "session.goal.read";
                                        let params = frame.params.unwrap_or_default();
                                        let runtime = params.get("runtime").and_then(serde_json::Value::as_str).unwrap_or("");
                                        let cwd = params.get("cwd").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from)
                                            .unwrap_or_else(|| crate::infra::config::user_home().unwrap_or_default());
                                        let result = if is_goal { super::local_goal::read(params).await } else { super::harness::models::discover(runtime, cwd).await };
                                        match frame.authority.check() {
                                            Err(error) => Frame::error_response(original_id, error),
                                            Ok(()) => match result {
                                                Ok(models) => Frame::response(original_id, models),
                                                Err(error) => Frame::error_response(original_id, RpcError::new(ErrorCode::RuntimeUnavailable, error.to_string())),
                                            },
                                        }
                                    }
                                };
                                if let Some(log) = &diagnostics { log.response(client, &response); }
                                let _ = output.send_work(response.to_json(), work);
                            });
                        }
                        Ok(frame) if frame.method() == "session.history" => {
                            let Ok(permit) = history_slots.clone().try_acquire_owned() else {
                                let response = Frame::error_response(original_id, super::local_history::rpc_error(super::local_history::Failure::Busy.into()));
                                let _ = peer.output.send_work(response.to_json(), work);
                                continue;
                            };
                            let output = peer.output.clone();
                            let diagnostics = diagnostics.clone();
                            let started = std::time::Instant::now();
                            tokio::spawn(async move {
                                let result = tokio::task::spawn_blocking(move || {
                                    let _permit = permit;
                                    let queue_ms = started.elapsed().as_secs_f64() * 1000.0;
                                    let mut timings = super::local_history::Timings::default();
                                    // A page nobody awaits gives its blocking worker to a live reader.
                                    let result = if frame.authority.departed() {
                                        Err(super::local_history::Failure::Busy.into())
                                    } else {
                                        frame.authority.check().map_err(|error| anyhow::anyhow!(error.message))
                                            .and_then(|()| super::local_history::read_timed(frame.params.unwrap_or_default(), &mut timings))
                                    };
                                    (result, queue_ms, timings)
                                }).await;
                                if let (Some(log), Ok((_, queue_ms, phases))) = (&diagnostics, &result) {
                                    log.record("history.read_phases", serde_json::json!({"client_id":client,"request_id":original_id,"queue_ms":queue_ms,"phases":phases}));
                                }
                                let response = match result {
                                    Ok((Ok(value), _, _)) => Frame::response(original_id,value),
                                    Ok((Err(error), _, _)) => Frame::error_response(original_id,super::local_history::rpc_error(error)),
                                    Err(_) => Frame::error_response(original_id,RpcError::new(ErrorCode::RuntimeUnavailable,"History reader stopped unexpectedly")),
                                };
                                if let Some(log) = &diagnostics {
                                    log.response(client, &response);
                                    log.record("history.read_completed", serde_json::json!({"client_id":client,"request_id":response.id,"elapsed_ms":started.elapsed().as_secs_f64()*1000.0}));
                                }
                                let _ = output.send_work(response.to_json(), work);
                            });
                        }
                        // Answered here like a history page and from the same workers: the read is
                        // the conversation's, and the bytes never pass through the daemon.
                        Ok(frame) if frame.method() == super::local_history::session_image::METHOD => {
                            use super::local_history::{Failure, session_image};
                            let owner = frame.caller.as_ref().is_some_and(CallerClaim::is_owner)
                                && peer.cloud.as_ref().is_none_or(|peer| peer.direct_device_owner());
                            let Ok(permit) = history_slots.clone().try_acquire_owned() else {
                                let response = Frame::error_response(original_id, session_image::rpc_error(Failure::Busy.into()));
                                let _ = peer.output.send_work(response.to_json(), work);
                                continue;
                            };
                            let output = peer.output.clone();
                            let diagnostics = diagnostics.clone();
                            tokio::spawn(async move {
                                let result = tokio::task::spawn_blocking(move || {
                                    let _permit = permit;
                                    if frame.authority.departed() {
                                        return Err(session_image::rpc_error(Failure::Busy.into()));
                                    }
                                    frame.authority.check()?;
                                    let image = session_image::read(frame.params.unwrap_or_default(), owner).map_err(session_image::rpc_error)?;
                                    frame.authority.check()?;
                                    Ok(image)
                                }).await;
                                let response = match result {
                                    Ok(Ok(image)) => Frame::response(original_id, image),
                                    Ok(Err(error)) => Frame::error_response(original_id, error),
                                    Err(_) => Frame::error_response(original_id, RpcError::new(ErrorCode::RuntimeUnavailable, "Image reader stopped unexpectedly")),
                                };
                                // Records the outcome only; the body stays out of the log.
                                if let Some(log) = &diagnostics { log.response(client, &response); }
                                let _ = output.send_work(response.to_json(), work);
                            });
                        }
                        Ok(mut frame) => {
                            if pending.len() >= MAX_PENDING * MAX_CLIENTS || pending.values().filter(|(owner, _, _, _)| *owner == client).count() >= MAX_PENDING {
                                let mut error = RpcError::new(ErrorCode::SessionBusy, "the device is handling too many requests; nothing was sent");
                                error.data = Some(serde_json::json!({"outcome":"not_sent","retryable":true,"retry_after_ms":1000}));
                                let response = Frame::error_response(original_id, error);
                                if peer.output.send_work(response.to_json(), work).is_err() { clients.remove(&client); }
                                continue;
                            }
                            let key = message_key(&frame).map(|key| peer.cloud.as_ref().map_or_else(|| key.clone(), |guard| guard.receipt_key(key.clone(), &frame)));
                            if let Some(key) = &key {
                                receipts.retain(|key, entry| entry.created.elapsed().as_secs() < 600
                                    || pending.values().any(|(_, _, active, _)| active.as_ref() == Some(key))
                                    || (receipt_store.is_none() && entry.response.is_none()));
                                if let Some(entry) = receipts.get(key) {
                                    let in_flight = pending.values().any(|(_, _, active, _)| active.as_ref() == Some(key));
                                    let response = receipt_response(entry, &message_digest(&frame), original_id, in_flight);
                                    if let Some(cloud) = &peer.cloud { cloud.observe_response(&response); }
                                    if peer.output.send_work(response.to_json(), work).is_err() { clients.remove(&client); }
                                    continue;
                                }
                                if receipt_store.is_some() && receipts.len() >= 4096
                                    && let Some(oldest) = receipts.iter().filter(|(key, _)| !pending.values().any(|(_, _, active, _)| active.as_ref() == Some(*key))).min_by_key(|(_, entry)| entry.created).map(|(key, _)| key.clone()) {
                                    receipts.remove(&oldest);
                                }
                                if receipts.len() >= 4096 || key.len() > 1024 {
                                    let response = Frame::error_response(original_id, RpcError::new(ErrorCode::SessionBusy, "message retry capacity exceeded; nothing was sent"));
                                    if peer.output.send_work(response.to_json(), work).is_err() { clients.remove(&client); }
                                    continue;
                                }
                                receipts.insert(key.clone(), MessageReceipt { digest: message_digest(&frame), response: None, created: std::time::Instant::now() });
                            }
                            let id = RequestId::fresh();
                            if let Some(log) = &diagnostics {
                                log.dispatch(client, &original_id, &id, frame.method());
                            }
                            frame.id = Some(id.clone());
                            pending.insert(id, (client, original_id, key.clone(), work));
                            if let (Some(key), Some(store)) = (key, receipt_store.clone()) {
                                receipt_tasks.spawn(async move {
                                    let result = store.claim(key.clone(), message_digest(&frame)).await;
                                    ReceiptEvent::Claimed { frame, key, result: Box::new(result) }
                                });
                                continue;
                            }
                            events.send(super::link::LinkEvent::Frame { epoch: 1, frame: Box::new(frame) }).await?;
                        }
                        Err(error) => {
                            let response = Frame::error_response(original_id, error);
                            let result = if peer.output.is_recovery(&response) {
                                if let Some(cloud) = &peer.cloud {
                                    let _ = cloud.project(&response.to_json());
                                }
                                peer.output.recover(&response, None, work)
                            } else {
                                peer.output.send_work(response.to_json(), work)
                            };
                            if result.is_err() { clients.remove(&client); }
                        }
                    }
                }
            },
            write = outbound.next_write() => {
                let Some(mut write) = write else { break };
                let mut frame = write.frame().clone();
                let replay = write.take_replay();
                write.commit();
                if let Some(id) = &frame.id {
                    if let Some(key) = pending.get(id).and_then(|(_, _, key, _)| key.clone()) {
                            // Daemon busy replies certify no native write unless they explicitly
                            // retain uncertainty. An uncertain receipt keeps its operation identity.
                            let not_sent = if let Some(error) = frame.error.as_mut().filter(|error| error.is(ErrorCode::SessionBusy)) {
                                let data = error.data.get_or_insert_with(|| serde_json::json!({}));
                                if let Some(object) = data.as_object_mut() {
                                    object.entry("outcome").or_insert_with(|| serde_json::json!("not_sent"));
                                }
                                data.get("outcome").and_then(serde_json::Value::as_str) == Some("not_sent")
                            } else {
                                false
                            };
                        if !not_sent && let Some(entry) = receipts.get_mut(&key) {
                            entry.response = Some(frame.clone());
                        }
                        if let Some(store) = receipt_store.clone() {
                            receipt_tasks.spawn(async move {
                                if let Err(error) = store.finish(key.clone(), (!not_sent).then(|| frame.clone())).await {
                                    eprintln!("agitd: message result could not be persisted; its durable claim remains uncertain: {error}");
                                }
                                ReceiptEvent::Finished { frame, key, not_sent, replay }
                            });
                            continue;
                        }
                        if not_sent { receipts.remove(&key); }
                        else if let Some(entry) = receipts.get_mut(&key) { entry.response = Some(frame.clone()); }
                    }
                    deliver_response(frame, replay, &mut pending, &mut clients, &diagnostics).await;
                } else {
                    if frame.method() == crate::protocol::method::SESSION_STATUS
                        && let Some(log) = &diagnostics {
                            log.record("executor.state", serde_json::json!({"stream":frame.stream,"seq":frame.seq,"status":frame.params.as_ref().and_then(|params|params.get("status")).and_then(serde_json::Value::as_str)}));
                        }
                    let record = frame.to_json();
                    let mut closed = Vec::new();
                    for (id, peer) in &mut clients {
                        if peer.cloud.as_ref().is_some_and(|guard| !guard.accepts_notification(&frame)) {
                            continue;
                        }
                        peer.active = std::time::Instant::now();
                        // Subscription replay stays in its requester's writer. Only live
                        // notifications consume each client's event queue here.
                        if peer.output.send_event(&frame, &record).is_err() {
                            if let Some(log) = &diagnostics {
                                log.record("executor.client_closed", serde_json::json!({"client_id":id,"reason":"event_output_capacity","stream":frame.stream,"seq":frame.seq}));
                            }
                            closed.push(*id);
                        }
                    }
                    for id in closed { clients.remove(&id); }
                }
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::net::{UnixListener, UnixStream};

    /// A machine's description stays within its budget whatever the machine holds: with the
    /// largest catalog a runtime sends, bounded, it is under the budget as it is, and past the
    /// budget every runtime's commands are left out and counted. A description that sent them
    /// all would be refused by a controller and the machine would show offline.
    #[test]
    fn a_machines_description_stays_within_its_budget() {
        let catalog: Vec<crate::protocol::SlashCommand> = (0..5000)
            .map(|index| crate::protocol::SlashCommand {
                name: format!("/skill-{index}"),
                description: Some("d".repeat(2000)),
                argument_hint: Some("h".repeat(500)),
            })
            .collect();
        let mut claude = super::super::harness::capability_of("unknown");
        claude.runtime = "claude-code".into();
        (claude.commands, claude.commands_omitted) =
            super::super::harness::bounded_commands(catalog.clone());
        let describe = |claude: &crate::protocol::RuntimeCapability| {
            serde_json::json!({
                "protocol_version": 1,
                "capabilities": {
                    "claude-code": claude,
                    "codex": super::super::harness::capability_of("codex"),
                    "opencode": super::super::harness::capability_of("opencode"),
                },
                "rpc_features": vec!["a".repeat(64); 64],
            })
        };
        let bounded = describe(&claude);
        assert_eq!(bounded_description(bounded.clone()), bounded);
        assert!(bounded.to_string().len() <= DESCRIPTION_BUDGET);

        claude.commands = catalog;
        claude.commands_omitted = 7;
        let backstopped = bounded_description(describe(&claude));
        assert!(backstopped.to_string().len() <= DESCRIPTION_BUDGET);
        let capability = &backstopped["capabilities"]["claude-code"];
        assert_eq!(capability["commands"], serde_json::json!([]));
        assert_eq!(capability["commands_omitted"], 5007);
    }

    #[tokio::test]
    async fn detached_accepted_requests_keep_the_restart_boundary_closed() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rpc");
        let listener = UnixListener::bind(&path).unwrap();
        let (out, outbound) = super::super::outbound::channel();
        let (events, mut requests) = mpsc::channel(16);
        let admission = Admission::default();
        let server = tokio::spawn(serve_described(
            listener,
            outbound,
            events,
            serde_json::json!({}),
            super::super::peers::controller().unwrap(),
            None,
            None,
            admission.clone(),
            None,
        ));
        let mut client = UnixStream::connect(&path).await.unwrap();
        let request = Frame::request("project.bind", serde_json::json!({}));
        client
            .write_all(format!("{}\n", request.to_json()).as_bytes())
            .await
            .unwrap();
        let super::super::link::LinkEvent::Frame { frame, .. } = requests.recv().await.unwrap();
        drop(client);
        // The executor learns that nobody awaits the result, but the accepted request still
        // holds the restart boundary until its response.
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            frame.authority.until_departed(),
        )
        .await
        .unwrap();
        assert!(admission.freeze().is_err());
        out.send(Frame::response(
            frame.id.unwrap(),
            serde_json::json!({"ok":true}),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(frozen) = admission.freeze() {
                    drop(frozen);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        server.abort();
    }
    #[tokio::test]
    async fn a_peer_closed_before_authentication_cannot_stop_other_clients() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rpc");
        let listener = UnixListener::bind(&path).unwrap();
        // Queue a closed peer before the accept loop can inspect credentials.
        drop(std::os::unix::net::UnixStream::connect(&path).unwrap());
        let (_out, outbound) = super::super::outbound::channel();
        let (events, _requests) = mpsc::channel(16);
        let server = tokio::spawn(serve_described(
            listener,
            outbound,
            events,
            serde_json::json!({"instance_id":"survivor"}),
            super::super::peers::controller().unwrap(),
            None,
            None,
            Admission::default(),
            Some(receipts::Store::at(root.path().join("receipts"))),
        ));
        let mut client = BufReader::new(UnixStream::connect(&path).await.unwrap());
        let request = Frame::request("machine.describe", serde_json::json!({}));
        client
            .get_mut()
            .write_all(format!("{}\n", request.to_json()).as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let reply: Frame = serde_json::from_str(&line).unwrap();
        assert_eq!(reply.result.unwrap()["instance_id"], "survivor");
        assert!(!server.is_finished());
        server.abort();
    }

    #[test]
    fn local_authority_refuses_hub_scope_and_forged_claim() {
        let request = |params| Frame::request("workspace.list", params);
        assert!(authorize(request(serde_json::json!({"workspace_id":"hub-owner"})), 1).is_err());
        let mut frame = request(serde_json::json!({"workspace_id":WORKSPACE}));
        frame.caller = Some(CallerClaim {
            account_id: None,
            username: None,
            role: "owner".into(),
            workspace_id: WORKSPACE.into(),
        });
        assert!(authorize(frame, 1).is_err());
        let frame = authorize(request(serde_json::json!({"workspace_id":WORKSPACE})), 4).unwrap();
        assert_eq!(frame.caller.unwrap().account_id.as_deref(), Some("local:4"));
    }
    #[tokio::test]
    async fn framing_rejects_truncated_and_oversized_records() {
        assert!(read_record(&mut &b"{}"[..]).await.is_err());
        let oversized = vec![b'x'; MAX_FRAME + 1];
        assert!(read_record(&mut oversized.as_slice()).await.is_err());
        let mut data = &b"{}\n{}\n"[..];
        assert_eq!(read_record(&mut data).await.unwrap().unwrap(), b"{}\n");
        assert!(read_record(&mut data).await.unwrap().is_some());
        assert!(read_record(&mut data).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn pending_receipt_storage_does_not_block_reads_or_live_output() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rpc");
        let (out, outbound) = super::super::outbound::channel();
        let (events, mut requests) = mpsc::channel(16);
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
        let admission = Admission::default();
        let server = tokio::spawn(serve_described(
            UnixListener::bind(&path).unwrap(),
            outbound,
            events,
            serde_json::json!({"instance_id":"responsive"}),
            super::super::peers::controller().unwrap(),
            None,
            None,
            admission.clone(),
            Some(receipts::Store::gated(
                root.path().join("receipts"),
                gate.clone(),
            )),
        ));
        let mut writer = BufReader::new(UnixStream::connect(&path).await.unwrap());
        let request = Frame::request(
            "turn.start",
            serde_json::json!({
                "session_id":"conversation", "client_msg_id":"message", "message":"hello"
            }),
        );
        writer
            .get_mut()
            .write_all(format!("{}\n", request.to_json()).as_bytes())
            .await
            .unwrap();
        let mut reader = BufReader::new(UnixStream::connect(&path).await.unwrap());
        // A queued inspection proves the routing loop can advance past the claim.
        let inspection = Frame::request("machine.describe", serde_json::json!({}));
        writer
            .get_mut()
            .write_all(format!("{}\n", inspection.to_json()).as_bytes())
            .await
            .unwrap();
        async fn receive(client: &mut BufReader<UnixStream>) -> Frame {
            let mut line = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.read_line(&mut line),
            )
            .await
            .unwrap()
            .unwrap();
            serde_json::from_str(&line).unwrap()
        }
        assert_eq!(receive(&mut writer).await.id, inspection.id);
        assert!(requests.try_recv().is_err());
        assert!(admission.freeze().is_err());
        gate.add_permits(1);
        let super::super::link::LinkEvent::Frame { frame, .. } =
            tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
                .await
                .unwrap()
                .unwrap();
        out.send(Frame::response(
            frame.id.unwrap(),
            serde_json::json!({"turn_id":"turn"}),
        ));
        out.send(Frame::notification(
            "fixture.output",
            serde_json::json!({"text":"still streaming"}),
        ));
        assert_eq!(receive(&mut reader).await.method(), "fixture.output");
        reader
            .get_mut()
            .write_all(format!("{}\n", inspection.to_json()).as_bytes())
            .await
            .unwrap();
        assert_eq!(receive(&mut reader).await.id, inspection.id);
        assert!(admission.freeze().is_err());
        gate.add_permits(1);
        loop {
            let response = receive(&mut writer).await;
            if response.id == request.id {
                assert_eq!(response.result.unwrap()["turn_id"], "turn");
                break;
            }
        }
        for (session, method, status) in [
            ("conversation", "turn.start", "accepted"),
            ("other", "turn.start", "unknown"),
            ("conversation", "turn.steer", "unknown"),
        ] {
            let inspection = Frame::request(
                "session.inputReceipt",
                serde_json::json!({"session_id":session,"client_msg_id":"message","input_method":method}),
            );
            reader
                .get_mut()
                .write_all(format!("{}\n", inspection.to_json()).as_bytes())
                .await
                .unwrap();
            let response = receive(&mut reader).await;
            assert_eq!(response.id, inspection.id);
            let result = response.result.unwrap();
            assert_eq!(result["status"], status);
            if status == "accepted" {
                assert_eq!(result["turn_id"], "turn")
            }
            assert!(requests.try_recv().is_err());
        }
        server.abort();
    }

    #[tokio::test]
    async fn accepted_messages_replay_across_clients_without_a_second_native_dispatch() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("rpc");
        let listener = UnixListener::bind(&path).unwrap();
        let (out, outbound) = super::super::outbound::channel();
        let (events, mut requests) = mpsc::channel(16);
        let server = tokio::spawn(serve_described(
            listener,
            outbound,
            events,
            serde_json::json!({}),
            super::super::peers::controller().unwrap(),
            None,
            None,
            Admission::default(),
            Some(receipts::Store::at(root.path().join("receipts"))),
        ));
        let mut first = BufReader::new(UnixStream::connect(&path).await.unwrap());
        let request = Frame::request(
            "turn.start",
            serde_json::json!({"session_id":"session-a","client_msg_id":"message-a","message":"hello"}),
        );
        first
            .get_mut()
            .write_all(format!("{}\n", request.to_json()).as_bytes())
            .await
            .unwrap();
        let Some(super::super::link::LinkEvent::Frame { frame, .. }) = requests.recv().await else {
            panic!("missing dispatch")
        };
        let mut pending_peer = BufReader::new(UnixStream::connect(&path).await.unwrap());
        pending_peer
            .get_mut()
            .write_all(format!("{}\n", request.to_json()).as_bytes())
            .await
            .unwrap();
        let mut pending_line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pending_peer.read_line(&mut pending_line),
        )
        .await
        .unwrap()
        .unwrap();
        let pending_error = serde_json::from_str::<Frame>(&pending_line)
            .unwrap()
            .error
            .unwrap();
        assert!(pending_error.is(ErrorCode::SessionBusy));
        let pending_data = pending_error.data.unwrap();
        assert_eq!(pending_data["outcome"], "pending");
        assert_eq!(pending_data["retryable"], true);
        assert!(requests.try_recv().is_err());
        out.send(Frame::error_response(
            frame.id.clone().unwrap(),
            RpcError::new(ErrorCode::SessionBusy, "native admission is occupied")
                .with_hint("retry"),
        ));
        let mut rejected_line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            first.read_line(&mut rejected_line),
        )
        .await
        .unwrap()
        .unwrap();
        let rejected_error = serde_json::from_str::<Frame>(&rejected_line)
            .unwrap()
            .error
            .unwrap();
        assert_eq!(rejected_error.data.as_ref().unwrap()["outcome"], "not_sent");
        assert_eq!(rejected_error.data.unwrap()["hint"], "retry");
        first
            .get_mut()
            .write_all(format!("{}\n", request.to_json()).as_bytes())
            .await
            .unwrap();
        let Some(super::super::link::LinkEvent::Frame { frame, .. }) =
            tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
                .await
                .unwrap()
        else {
            panic!("missing retry dispatch")
        };
        drop(first);
        out.send(Frame::response(
            frame.id.clone().unwrap(),
            serde_json::json!({"turn_id":"turn-a"}),
        ));
        let mut second = BufReader::new(UnixStream::connect(&path).await.unwrap());
        let mut line = String::new();
        second
            .get_mut()
            .write_all(format!("{}\n", request.to_json()).as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            second.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let response: Frame = serde_json::from_str(&line).unwrap();
        assert_eq!(response.result.unwrap()["turn_id"], "turn-a");
        assert!(requests.try_recv().is_err());
        let changed = Frame::request(
            "turn.start",
            serde_json::json!({"session_id":"session-a","client_msg_id":"message-a","message":"different"}),
        );
        second
            .get_mut()
            .write_all(format!("{}\n", changed.to_json()).as_bytes())
            .await
            .unwrap();
        line.clear();
        second.read_line(&mut line).await.unwrap();
        assert!(
            serde_json::from_str::<Frame>(&line)
                .unwrap()
                .error
                .unwrap()
                .message
                .contains("different content")
        );
        assert!(requests.try_recv().is_err());
        let uncertain = Frame::request(
            "turn.start",
            serde_json::json!({"session_id":"session-a","client_msg_id":"uncertain-message","message":"retain"}),
        );
        second
            .get_mut()
            .write_all(format!("{}\n", uncertain.to_json()).as_bytes())
            .await
            .unwrap();
        let Some(super::super::link::LinkEvent::Frame { frame, .. }) =
            tokio::time::timeout(std::time::Duration::from_secs(5), requests.recv())
                .await
                .unwrap()
        else {
            panic!("missing uncertain dispatch")
        };
        let mut error = RpcError::new(ErrorCode::SessionBusy, "acceptance is uncertain");
        error.data = Some(serde_json::json!({"outcome":"unknown"}));
        out.send(Frame::error_response(frame.id.unwrap(), error));
        for replay in [false, true] {
            if replay {
                second
                    .get_mut()
                    .write_all(format!("{}\n", uncertain.to_json()).as_bytes())
                    .await
                    .unwrap();
            }
            line.clear();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                second.read_line(&mut line),
            )
            .await
            .unwrap()
            .unwrap();
            let error = serde_json::from_str::<Frame>(&line).unwrap().error.unwrap();
            assert_eq!(error.data.unwrap()["outcome"], "unknown");
            assert!(requests.try_recv().is_err());
        }
        server.abort();
    }
}
