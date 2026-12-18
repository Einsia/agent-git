//! The host supervises independent presence and data workers for each cloud origin.

use super::store;
use agit_controller::{Authority, Connector, Opening, Worker};
use agit_peer::{
    client::{Client, Presence, join_data, verified_transport},
    cloud::{ConnectionGrant, Device, DeviceCredential, PresenceEvent, Secret},
    transport::{Role, authenticate},
};
use anyhow::{Context, ensure};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

pub struct Authenticated {
    pub connection: agit_tunnel::Connection,
    pub grant: ConnectionGrant,
    pub stopped: watch::Receiver<()>,
    pub renewal: Option<Renewal>,
}

#[derive(Clone)]
pub struct Renewal {
    pub api: Client,
    pub credential: DeviceCredential,
    pub token: Secret,
}

pub struct Service {
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Service {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Task {
    device: Option<Device>,
    presence: tokio::task::JoinHandle<()>,
    enrollment: Option<tokio::task::JoinHandle<()>>,
    publication: tokio::task::JoinHandle<()>,
    changed: watch::Sender<()>,
}
impl Drop for Task {
    fn drop(&mut self) {
        self.presence.abort();
        self.publication.abort();
        if let Some(enrollment) = &self.enrollment {
            enrollment.abort();
        }
    }
}

impl Service {
    pub(in crate::rc) fn start(
        worker: Worker,
        incoming: mpsc::Sender<Authenticated>,
        log: Option<super::super::diagnostics::Log>,
    ) -> Self {
        let publication_directory = store::directory().ok();
        let task = tokio::spawn(async move {
            let mut tasks = HashMap::<String, Task>::new();
            let slots = Arc::new(tokio::sync::Semaphore::new(16));
            let mut refresh = tokio::time::interval(Duration::from_secs(5));
            refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                refresh.tick().await;
                let origins = match tokio::task::spawn_blocking(|| {
                    store::origins()?
                        .into_iter()
                        .map(|hub| {
                            let pending = store::inbound_pending(&hub)?;
                            let enrollment = store::load(&hub)?;
                            let renamed = enrollment.as_ref().is_some_and(|enrollment| {
                                enrollment.inbound_enabled
                                    && super::super::identity::identity().is_ok_and(|identity| {
                                        identity.display_name
                                            != enrollment.credential.device.display_name
                                    })
                            });
                            let device = enrollment
                                .filter(|enrollment| enrollment.inbound_enabled)
                                .map(|enrollment| enrollment.credential.device);
                            Ok((hub, pending || renamed, device))
                        })
                        .collect::<crate::Result<Vec<_>>>()
                })
                .await
                {
                    Ok(Ok(origins)) => origins,
                    _ => {
                        record(&log, "cloud.enrollment_read_failed", serde_json::json!({}));
                        continue;
                    }
                };
                retire_changed_enrollments(&mut tasks, &origins);
                super::state::observe(
                    &origins
                        .iter()
                        .map(|(hub, pending, device)| {
                            (
                                hub.clone(),
                                *pending,
                                device.as_ref().map(|device| device.id.clone()),
                            )
                        })
                        .collect::<Vec<_>>(),
                );
                for (hub, pending, device) in origins {
                    let task = tasks.entry(hub.clone()).or_insert_with(|| {
                        let (changed, receiver) = watch::channel(());
                        Task {
                            device,
                            presence: tokio::spawn(run_executor(
                                hub.clone(),
                                worker.clone(),
                                incoming.clone(),
                                slots.clone(),
                                log.clone(),
                                receiver,
                            )),
                            enrollment: None,
                            publication: spawn_publication(
                                &hub,
                                publication_directory.as_ref(),
                                &log,
                            ),
                            changed,
                        }
                    });
                    if task.presence.is_finished() {
                        task.presence = tokio::spawn(run_executor(
                            hub.clone(),
                            worker.clone(),
                            incoming.clone(),
                            slots.clone(),
                            log.clone(),
                            task.changed.subscribe(),
                        ));
                    }
                    if task.publication.is_finished() {
                        task.publication =
                            spawn_publication(&hub, publication_directory.as_ref(), &log);
                    }
                    if pending && task.enrollment.as_ref().is_none_or(|job| job.is_finished()) {
                        let (changed, log) = (task.changed.clone(), log.clone());
                        task.enrollment = Some(tokio::spawn(async move {
                            match super::commands::enroll_pending(&hub).await {
                                Ok(replaced) => {
                                    record(
                                        &log,
                                        "cloud.enrollment_ready",
                                        serde_json::json!({"hub":hub,"credential_changed":replaced}),
                                    );
                                    if replaced {
                                        changed.send_replace(());
                                    }
                                }
                                Err(error) => {
                                    super::state::enrollment_failed(
                                        &hub,
                                        super::state::failure_class(&error),
                                    );
                                    record(
                                        &log,
                                        "cloud.enrollment_failed",
                                        serde_json::json!({"hub":hub,"http_status":error.downcast_ref::<agit_peer::client::HttpFailure>().map(|error| error.status)}),
                                    );
                                }
                            }
                        }));
                    }
                }
            }
        });
        Self { task }
    }
}

/// A task that had no enrollment adopts the first one instead of being retired: it held no
/// authority to revoke, and its presence worker already follows the enrollment through
/// `changed`. Retiring it would reset every socket the device opened under the new enrollment.
fn retire_changed_enrollments(
    tasks: &mut HashMap<String, Task>,
    origins: &[(String, bool, Option<Device>)],
) {
    tasks.retain(|hub, task| {
        origins.iter().any(|(origin, _, device)| {
            if origin != hub {
                return false;
            }
            if task.device.is_none() {
                task.device.clone_from(device);
                return true;
            }
            same_enrollment(task.device.as_ref(), device.as_ref())
        })
    });
}

fn same_enrollment(left: Option<&Device>, right: Option<&Device>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.id == right.id
                && left.owner == right.owner
                && left.machine_id == right.machine_id
                && left.certificate == right.certificate
                && left.credential_epoch == right.credential_epoch
        }
        _ => false,
    }
}

fn spawn_publication(
    hub: &str,
    directory: Option<&std::path::PathBuf>,
    log: &Option<super::super::diagnostics::Log>,
) -> tokio::task::JoinHandle<()> {
    let (hub, directory, log) = (hub.to_owned(), directory.cloned(), log.clone());
    tokio::spawn(async move {
        if let Some(directory) = directory {
            super::publication::run(hub, directory, log).await;
        }
    })
}

fn record(log: &Option<super::super::diagnostics::Log>, event: &str, metadata: serde_json::Value) {
    if let Some(log) = log {
        log.record(event, metadata);
    }
}

async fn receive_presence(
    presence: &mut Presence,
    children: &mut tokio::task::JoinSet<()>,
) -> anyhow::Result<PresenceEvent> {
    // Reaping offer workers must not cancel a consumed ping's pending pong write.
    let receiving = presence.next();
    tokio::pin!(receiving);
    loop {
        tokio::select! {
            Some(_) = children.join_next(), if !children.is_empty() => {},
            offer = &mut receiving => return offer,
        }
    }
}

/// Waits for the next presence event, or `None` once the enrollment presence opened under is
/// replaced. A notice for the enrollment presence already uses is absorbed without cancelling the
/// receive, which may own a consumed ping whose pong is still being written.
async fn next_offer<F, Fut>(
    presence: &mut Presence,
    children: &mut tokio::task::JoinSet<()>,
    changed: &mut watch::Receiver<()>,
    still_current: F,
) -> anyhow::Result<Option<PresenceEvent>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::select! {
        () = enrollment_replaced(changed, still_current) => Ok(None),
        offer = receive_presence(presence, children) => offer.map(Some),
    }
}

/// A notice is marked seen only after it was checked, so cancelling this future loses none.
async fn enrollment_replaced<F, Fut>(changed: &mut watch::Receiver<()>, mut still_current: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    loop {
        let mut notice = changed.clone();
        if notice.changed().await.is_err() || !still_current().await {
            return;
        }
        *changed = notice;
    }
}

async fn still_enrolled(hub: String, device: Device) -> bool {
    matches!(
        tokio::task::spawn_blocking(move || store::load(&hub)).await,
        Ok(Ok(Some(current)))
            if current.inbound_enabled
                && same_enrollment(Some(&current.credential.device), Some(&device))
    )
}

/// Refusals this host makes itself while admitting an offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostRefusal {
    EnrollmentMissing,
    InboundDisabled,
    SourceMismatch,
    IngressFull,
}
impl std::fmt::Display for HostRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::EnrollmentMissing => "cloud enrollment is missing",
            Self::InboundDisabled => "inbound cloud connections are disabled",
            Self::SourceMismatch => "cloud offer source does not match its grant",
            Self::IngressFull => "executor ingress is full or stopped",
        })
    }
}
impl std::error::Error for HostRefusal {}

/// Hands an authenticated connection to the executor. The Hub's line stops reading as refusing
/// only once the connection is in the queue, so a full queue keeps the time of its first refusal.
fn enqueue<T>(hub: &str, incoming: &mpsc::Sender<T>, connection: T) -> Result<(), HostRefusal> {
    incoming
        .try_send(connection)
        .map_err(|_| HostRefusal::IngressFull)?;
    super::state::offer_taken(hub);
    Ok(())
}

/// The fixed class an offer's rejection is logged under. It names the check that failed, never
/// an id, a token or a message from the Hub or the operating system.
// The endpoint handshake runs over the paired transport. Its I/O errors
// cannot establish a local worker failure, which would mark the entire
// device as refusing new connections.
fn offer_failure(phase: &str, error: &anyhow::Error) -> &'static str {
    match (phase, rejection_reason(error)) {
        ("endpoint_tls", "local_io") => "endpoint_tls_io",
        ("relay_pair", "local_io") => "relay_pair_io",
        (_, reason) => reason,
    }
}

fn rejection_reason(error: &anyhow::Error) -> &'static str {
    if let Some(refusal) = error.downcast_ref::<agit_peer::client::Refusal>() {
        return refusal.class();
    }
    if let Some(refusal) = error.downcast_ref::<HostRefusal>() {
        return match refusal {
            HostRefusal::EnrollmentMissing => "enrollment_missing",
            HostRefusal::InboundDisabled => "inbound_disabled",
            HostRefusal::SourceMismatch => "source_mismatch",
            HostRefusal::IngressFull => "ingress_full",
        };
    }
    if error
        .downcast_ref::<agit_peer::client::HttpFailure>()
        .is_some()
    {
        return "hub_refused";
    }
    if error
        .downcast_ref::<tokio::time::error::Elapsed>()
        .is_some()
    {
        return "timed_out";
    }
    if error.downcast_ref::<std::io::Error>().is_some() {
        return "local_io";
    }
    "other"
}

/// When the presence comes back after it ends. A failure backs off by doubling. A relay restart
/// is expected and brief: the daemon returns at a random moment within a short spread, so the
/// devices the old relay held do not all arrive at once, and while the replacement starts it keeps
/// trying on a steady short cadence, so it is back within one step of the replacement being up
/// instead of one doubled step. The cadence holds for one window per restart: only a presence
/// that opened again starts another, so a relay that keeps closing with the restart code without
/// coming up falls back to doubling.
struct Reconnect {
    backoff: Duration,
    /// When the restart this daemon is reconnecting after began; cleared only by a presence that
    /// opened.
    restarted: Option<Instant>,
}

impl Reconnect {
    const FIRST: Duration = Duration::from_millis(250);
    const LONGEST: Duration = Duration::from_secs(30);
    /// The spread the first try after a relay restart falls in.
    const RESTART_SPREAD: Duration = Duration::from_secs(5);
    /// The steady cadence while the replacement starts, plus up to as much again at random.
    const RESTART_STEP: Duration = Duration::from_secs(2);
    /// How long after a restart the steady cadence holds before failures double again.
    const RESTART_WINDOW: Duration = Duration::from_secs(120);

    fn new() -> Self {
        Self {
            backoff: Self::FIRST,
            restarted: None,
        }
    }

    fn connected(&mut self) {
        *self = Self::new();
    }

    /// The wait before the next try after `error`, given a uniformly random `random`.
    fn after(&mut self, error: &anyhow::Error, now: Instant, random: u64) -> Duration {
        let within = |span: Duration| Duration::from_millis(random % span.as_millis() as u64);
        if error.is::<agit_peer::client::RelayRestarting>() && self.restarted.is_none() {
            self.restarted = Some(now);
            return within(Self::RESTART_SPREAD);
        }
        if self
            .restarted
            .is_some_and(|at| now.duration_since(at) < Self::RESTART_WINDOW)
        {
            return Self::RESTART_STEP + within(Self::RESTART_STEP);
        }
        let wait = self.backoff + within(Duration::from_millis(256));
        self.backoff = (self.backoff * 2).min(Self::LONGEST);
        wait
    }
}

async fn run_executor(
    hub: String,
    worker: Worker,
    incoming: mpsc::Sender<Authenticated>,
    slots: Arc<tokio::sync::Semaphore>,
    log: Option<super::super::diagnostics::Log>,
    mut changed: watch::Receiver<()>,
) {
    let (lifetime, mut stopped) = watch::channel(());
    let mut reconnect = Reconnect::new();
    let mut children = tokio::task::JoinSet::new();
    loop {
        let attempt = async {
            let origin = hub.clone();
            let enrollment = tokio::task::spawn_blocking(move || store::load(&origin)).await??
                .context("cloud enrollment is missing")?;
            ensure!(enrollment.inbound_enabled, "inbound cloud connections are disabled");
            let api = Client::new(&hub)?;
            let raw = worker.open(api.presence_config(&enrollment.credential)?).await?;
            let transport_timing = raw.connect_timing;
            let mut presence = Presence::open(raw).await?;
            super::state::connected(&hub, &enrollment.credential.device.id);
            record(&log, "cloud.presence_connected", serde_json::json!({"hub":hub,"device_id":enrollment.credential.device.id,"epoch":presence.epoch,"worker_pid":presence.worker_pid,"transport_timing":transport_timing}));
            reconnect.connected();
            loop {
                let offer = next_offer(&mut presence, &mut children, &mut changed, || {
                    still_enrolled(hub.clone(), enrollment.credential.device.clone())
                })
                .await?;
                let Some(offer) = offer else {
                    lifetime.send_replace(());
                    stopped.borrow_and_update();
                    children.abort_all();
                    return Ok(());
                };
                let PresenceEvent::Offer { link_id, source_id, ticket, grant_token, grant } = offer else { continue };
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    record(&log, "cloud.offer_capacity", serde_json::json!({"hub":hub,"link_id":link_id}));
                    continue;
                };
                let started = Instant::now();
                let (hub, worker, incoming, log, stopped, api) = (hub.clone(), worker.clone(), incoming.clone(), log.clone(), stopped.clone(), api.clone());
                children.spawn(async move {
                    let _permit = permit;
                    let mut phase = "enrollment";
                    let accepted = async {
                        let origin = hub.clone();
                        let enrollment = tokio::task::spawn_blocking(move || store::load(&origin)).await??
                            .ok_or(HostRefusal::EnrollmentMissing)?;
                        ensure!(enrollment.inbound_enabled, HostRefusal::InboundDisabled);
                        let enrollment_ms = started.elapsed().as_secs_f64() * 1000.0;
                        phase = "admission";
                        let config = api.data_config(&enrollment.credential)?;
                        let inline_grant = grant.is_some();
                        let verification_source = if grant.is_some() { "presence" } else { "http" };
                        let verification = async {
                            let started = Instant::now();
                            let grant = api.offered_grant(&enrollment.credential, &grant_token, grant.map(|grant| *grant)).await?;
                            ensure!(grant.source.id == source_id, HostRefusal::SourceMismatch);
                            Ok::<_, anyhow::Error>((grant, started.elapsed().as_secs_f64() * 1000.0))
                        };
                        let transport = |config| async {
                            let started = Instant::now();
                            let raw = worker.open(config).await.inspect_err(super::super::lifecycle::helper_failed_to_start)?;
                            Ok::<_, anyhow::Error>((raw, started.elapsed().as_secs_f64() * 1000.0))
                        };
                        // A join-bearing upgrade must follow admission; speculative sockets carry no ticket.
                        let ((grant, verification_ms), (raw, transport_ms), transport_reopened) = if inline_grant {
                            let grant = verification.await?;
                            let config = api.admitted_data_config(&enrollment.credential, &grant.0, &ticket)?;
                            (grant, transport(config).await?, false)
                        } else {
                            verified_transport(verification, || transport(config.clone())).await?
                        };
                        let transport_timing = raw.connect_timing;
                        phase = "relay_pair";
                        let paired = Instant::now();
                        let raw = join_data(raw, &link_id, ticket).await?;
                        let pairing_ms = paired.elapsed().as_secs_f64() * 1000.0;
                        phase = "endpoint_tls";
                        let authenticated = Instant::now();
                        let connection = authenticate(raw, &enrollment.identity, &grant.source.certificate, Role::Executor).await?;
                        record(&log, "cloud.endpoint_authenticated", serde_json::json!({"hub":hub,"link_id":link_id,"grant_id":grant.id,"source_id":source_id,"worker_pid":connection.worker_pid,"enrollment_ms":enrollment_ms,"verification_source":verification_source,"verification_ms":verification_ms,"transport_ms":transport_ms,"transport_timing":transport_timing,"transport_reopened":transport_reopened,"pairing_ms":pairing_ms,"tls_ms":authenticated.elapsed().as_secs_f64()*1000.0,"total_ms":started.elapsed().as_secs_f64()*1000.0}));
                        let renewal = Some(Renewal { api, credential: enrollment.credential, token: grant_token });
                        phase = "ingress";
                        enqueue(&hub, &incoming, Authenticated { connection, grant, stopped, renewal })?;
                        Ok::<_, anyhow::Error>(())
                    }.await;
                    if let Err(error) = &accepted {
                        let reason = offer_failure(phase, error);
                        super::state::offer_refused(&hub, reason, chrono::Utc::now().timestamp_millis());
                        record(&log, "cloud.endpoint_rejected", serde_json::json!({"hub":hub,"link_id":link_id,"source_id":source_id,"phase":phase,"reason":reason,"total_ms":started.elapsed().as_secs_f64()*1000.0}));
                    }
                });
            }
            #[allow(unreachable_code)]
            Ok::<_, anyhow::Error>(())
        }.await;
        let error = attempt.as_ref().err();
        super::state::disconnected(&hub, error.map(super::state::failure_class));
        let random = u64::from_be_bytes(
            uuid::Uuid::new_v4().as_bytes()[..8]
                .try_into()
                .unwrap_or_default(),
        );
        let retry = error.map(|error| reconnect.after(error, Instant::now(), random));
        record(
            &log,
            "cloud.presence_disconnected",
            serde_json::json!({
                "hub":hub, "failed":attempt.is_err(), "retry_ms":retry.unwrap_or_default().as_millis(),
                "slept":error.is_some_and(|error| error.is::<agit_peer::client::PresenceSlept>()),
                "relay_restarting":error.is_some_and(|error| error.is::<agit_peer::client::RelayRestarting>()),
                "error":error.map(|error| format!("{error:#}").chars().take(512).collect::<String>()),
            }),
        );
        let Some(retry) = retry else {
            reconnect.connected();
            continue;
        };
        tokio::select! {
            _ = tokio::time::sleep(retry) => {}
            _ = changed.changed() => {
                lifetime.send_replace(());
                stopped.borrow_and_update();
                children.abort_all();
                reconnect.connected();
                continue;
            }
        }
    }
}

pub struct Route {
    key: String,
    api: Client,
    target: Device,
}

impl Route {
    pub fn new(api: Client, target: Device) -> crate::Result<Self> {
        ensure!(
            target.owner.issuer == api.origin(),
            "cloud target issuer mismatch"
        );
        let key = serde_json::json!([api.origin(), target.id, target.certificate.fingerprint()])
            .to_string();
        Ok(Self { key, api, target })
    }
}

impl Connector for Route {
    fn key(&self) -> &str {
        &self.key
    }
    fn authority(&self) -> Authority {
        Authority::CloudPrincipal
    }
    fn open<'a>(&'a self, worker: &'a Worker) -> Opening<'a> {
        Box::pin(async move {
            let source = super::commands::controller(self.api.origin()).await?;
            let identity = Arc::new(source.identity);
            let mut refresh = false;
            loop {
                let credentials = Arc::new(agit_controller::cloud::Credentials {
                    identity: identity.clone(),
                    device: source.credential.clone(),
                    account: super::account_token(self.api.origin(), refresh).await?,
                });
                let route = agit_controller::cloud::Route::new(
                    self.api.clone(),
                    credentials,
                    self.target.clone(),
                )?;
                match route.open(worker).await {
                    Err(error)
                        if !refresh
                            && error
                                .downcast_ref::<agit_peer::client::HttpFailure>()
                                .is_some_and(|error| error.status == 401) =>
                    {
                        refresh = true;
                    }
                    result => return result,
                }
            }
        })
    }
}

#[cfg(test)]
mod presence_tests {
    use super::*;
    use agit_tunnel::Packet;
    use futures_util::poll;
    use tokio::sync::oneshot;

    /// A connection that does not reach the queue is not taken: two in a row keep the first
    /// refusal's time, and one that is queued clears the refusal.
    #[test]
    fn a_connection_that_cannot_be_queued_keeps_the_first_refusal() {
        let _serial = super::super::state::serial();
        let hub = "https://host-enqueue.invalid";
        let line = || {
            super::super::state::lines()
                .into_iter()
                .find(|line| line.hub == hub)
                .unwrap()
        };
        super::super::state::observe(&[(hub.into(), false, Some("dev".into()))]);
        let (queue, mut accepted) = mpsc::channel(1);
        queue.try_send(0u8).unwrap();
        for now_ms in [1_000, 9_000] {
            let refused = enqueue(hub, &queue, 1u8).unwrap_err();
            assert_eq!(refused, HostRefusal::IngressFull);
            super::super::state::offer_refused(
                hub,
                rejection_reason(&anyhow::Error::new(refused)),
                now_ms,
            );
        }
        let refusing = line().refusing.unwrap();
        assert_eq!(
            (refusing.class.as_str(), refusing.since_ms),
            ("ingress_full", 1_000)
        );
        accepted.try_recv().unwrap();
        enqueue(hub, &queue, 2u8).unwrap();
        assert_eq!(line().refusing, None);
        super::super::state::observe(&[]);
    }

    /// #298: a rejected offer is logged under the check that refused it, and only that: a fixed
    /// class, the same through any context the error picked up on the way, and nothing from the
    /// error's own text.
    /// After a relay restart the first try falls inside the spread, the tries while the replacement
    /// starts stay on the steady cadence however many fail, and once the window has passed failures
    /// double again from the first step; an ordinary failure doubles from the start. A daemon that
    /// put a restart on the doubling ladder would return up to one doubled step after the
    /// replacement is up, and one that tried at once would bring every device the relay held in
    /// the same instant.
    #[test]
    fn a_relay_restart_reconnects_within_the_spread_then_on_a_steady_cadence() {
        let restart = anyhow::Error::new(agit_peer::client::RelayRestarting);
        let failed = anyhow::anyhow!("connection refused");
        let start = Instant::now();
        for random in [0, 4_999, u64::MAX] {
            let mut reconnect = Reconnect::new();
            assert!(reconnect.after(&restart, start, random) < Reconnect::RESTART_SPREAD);
            for step in 1..20 {
                let wait = reconnect.after(&failed, start + Duration::from_secs(step * 4), random);
                assert!(
                    wait >= Reconnect::RESTART_STEP && wait < Reconnect::RESTART_STEP * 2,
                    "{wait:?}"
                );
            }
            let late = start + Reconnect::RESTART_WINDOW;
            assert_eq!(
                [0, 0].map(|_| reconnect.after(&failed, late, 0)),
                [Reconnect::FIRST, Reconnect::FIRST * 2]
            );
        }
        let mut ordinary = Reconnect::new();
        assert_eq!(
            [0; 4].map(|_| ordinary.after(&failed, start, 0)),
            [1, 2, 4, 8].map(|step| Reconnect::FIRST * step)
        );
    }

    /// The fast cadence is one window per restart. A restart code that arrives again before any
    /// presence opened does not start a new window, so a relay that keeps closing without coming
    /// up puts its devices back on doubling once the first window ends; after a presence opened,
    /// the next restart gets a window of its own. A daemon that renewed the window on every
    /// restart code would retry a crash-looping relay every few seconds for as long as it loops.
    #[test]
    fn a_restart_window_is_renewed_only_by_a_presence_that_opened() {
        let restart = anyhow::Error::new(agit_peer::client::RelayRestarting);
        let start = Instant::now();
        let mut reconnect = Reconnect::new();
        assert!(reconnect.after(&restart, start, 0) < Reconnect::RESTART_SPREAD);
        let again = start + Reconnect::RESTART_WINDOW / 2;
        assert!(reconnect.after(&restart, again, 0) >= Reconnect::RESTART_STEP);
        let past = start + Reconnect::RESTART_WINDOW;
        assert_eq!(reconnect.after(&restart, past, 0), Reconnect::FIRST);
        assert_eq!(reconnect.after(&restart, past, 0), Reconnect::FIRST * 2);
        reconnect.connected();
        assert!(reconnect.after(&restart, past, 0) < Reconnect::RESTART_SPREAD);
        assert!(reconnect.after(&restart, past, 0) >= Reconnect::RESTART_STEP);
    }

    #[test]
    fn a_rejected_offer_names_the_check_that_refused_it() {
        use agit_peer::client::{HttpFailure, Refusal};
        let closed = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        assert_eq!(offer_failure("endpoint_tls", &closed), "endpoint_tls_io");
        assert_eq!(offer_failure("relay_pair", &closed), "relay_pair_io");
        assert_eq!(offer_failure("transport", &closed), "local_io");
        let cases: Vec<(anyhow::Error, &str)> = vec![
            (Refusal::StaleCredential.into(), "stale_credential"),
            (Refusal::OtherExecutor.into(), "other_executor"),
            (Refusal::GrantExpired.into(), "grant_expired"),
            (Refusal::IssuerMismatch.into(), "issuer_mismatch"),
            (Refusal::InvalidDelegation.into(), "invalid_delegation"),
            (HostRefusal::EnrollmentMissing.into(), "enrollment_missing"),
            (HostRefusal::InboundDisabled.into(), "inbound_disabled"),
            (HostRefusal::SourceMismatch.into(), "source_mismatch"),
            (HostRefusal::IngressFull.into(), "ingress_full"),
            (
                HttpFailure {
                    status: 403,
                    reason: None,
                }
                .into(),
                "hub_refused",
            ),
            (
                std::io::Error::other("secret-path /home/someone").into(),
                "local_io",
            ),
            (anyhow::anyhow!("secret text from somewhere"), "other"),
        ];
        for (error, class) in cases {
            let error = error.context("tunnel worker failed");
            assert_eq!(rejection_reason(&error), class, "{error:#}");
        }
    }

    /// An enrollment replacement ends the lifetimes held by old Cloud connections and workers;
    /// a first enrollment and a rename keep them. Retiring on the first enrollment would reset
    /// every socket the device opened just after it enrolled.
    #[tokio::test]
    async fn only_a_replaced_enrollment_retires_cloud_authority() {
        let device = Device {
            id: "device".into(),
            owner: agit_peer::access::Principal {
                issuer: "https://cloud.example".into(),
                account_id: "owner".into(),
            },
            machine_id: "machine".into(),
            display_name: "original".into(),
            certificate: agit_peer::Identity::generate()
                .unwrap()
                .certificate()
                .clone(),
            credential_epoch: 1,
        };
        let (lifetime, mut stopped) = watch::channel(());
        let presence = tokio::spawn(async move {
            let _lifetime = lifetime;
            std::future::pending::<()>().await;
        });
        let (publication, mut publication_stopped) = watch::channel(());
        let publication = tokio::spawn(async move {
            let _lifetime = publication;
            std::future::pending::<()>().await;
        });
        let hub = device.owner.issuer.clone();
        let mut tasks = HashMap::from([(
            hub.clone(),
            Task {
                device: None,
                presence,
                enrollment: None,
                publication,
                changed: watch::channel(()).0,
            },
        )]);
        retire_changed_enrollments(&mut tasks, &[(hub.clone(), false, Some(device.clone()))]);
        assert!(stopped.has_changed().is_ok());
        let mut renamed = device.clone();
        renamed.display_name = "renamed".into();
        retire_changed_enrollments(&mut tasks, &[(hub.clone(), false, Some(renamed.clone()))]);
        assert_eq!(tasks.len(), 1);
        assert!(stopped.has_changed().is_ok());
        renamed.owner.account_id = "new-owner".into();
        retire_changed_enrollments(&mut tasks, &[(hub, false, Some(renamed))]);
        assert!(tasks.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_secs(1), stopped.changed())
                .await
                .unwrap()
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(1), publication_stopped.changed())
                .await
                .unwrap()
                .is_err()
        );
    }

    /// Neither a finished offer worker nor a notice for the enrollment presence already uses can
    /// leave a consumed heartbeat's reply unpolled; only a replaced enrollment ends the wait. A
    /// receive restarted on either event would never write the pong, and the Hub would close the
    /// socket for a missed heartbeat.
    #[tokio::test]
    async fn offer_completion_and_enrollment_notices_keep_the_inflight_heartbeat_alive() {
        let (packets, incoming) = mpsc::unbounded_channel();
        let source = futures_util::stream::unfold(incoming, |mut incoming| async move {
            incoming.recv().await.map(|packet| (Ok(packet), incoming))
        });
        let (pong_started, started) = oneshot::channel();
        let (release_pong, pong_released) = oneshot::channel();
        let (written, mut writes) = mpsc::unbounded_channel();
        let sink = futures_util::sink::unfold(
            (Some(pong_started), pong_released, written),
            |(mut started, mut released, written), packet| async move {
                if matches!(packet, Packet::Pong(_)) {
                    started.take().unwrap().send(()).unwrap();
                    (&mut released).await.unwrap();
                }
                written.send(packet).unwrap();
                Ok::<_, anyhow::Error>((started, released, written))
            },
        );
        packets
            .send(Packet::Text(
                serde_json::to_string(&PresenceEvent::Ready {
                    epoch: "presence".into(),
                })
                .unwrap(),
            ))
            .unwrap();
        let mut presence = Presence::open(agit_tunnel::Connection::from_parts(
            0,
            Box::pin(sink),
            Box::pin(source),
        ))
        .await
        .unwrap();
        let (finish_offer, offer_finished) = oneshot::channel();
        let (completed, completion) = oneshot::channel();
        let mut children = tokio::task::JoinSet::new();
        children.spawn(async move {
            offer_finished.await.unwrap();
            completed.send(()).unwrap();
        });
        packets.send(Packet::Ping(vec![1])).unwrap();
        let (notices, mut changed) = watch::channel(());
        let mut receiving = Box::pin(next_offer(
            &mut presence,
            &mut children,
            &mut changed,
            || async { true },
        ));
        assert!(poll!(&mut receiving).is_pending());
        started.await.unwrap();
        finish_offer.send(()).unwrap();
        completion.await.unwrap();
        tokio::task::yield_now().await;
        assert!(poll!(&mut receiving).is_pending());
        notices.send_replace(());
        assert!(poll!(&mut receiving).is_pending());
        tokio::task::yield_now().await;
        assert!(poll!(&mut receiving).is_pending());
        release_pong.send(()).unwrap();
        assert!(poll!(&mut receiving).is_pending());
        assert_eq!(writes.try_recv().unwrap(), Packet::Pong(vec![1]));
        packets
            .send(Packet::Text(
                serde_json::to_string(&PresenceEvent::Offer {
                    link_id: "link".into(),
                    source_id: "source".into(),
                    ticket: Secret::new("ticket".into()),
                    grant_token: Secret::new("grant".into()),
                    grant: None,
                })
                .unwrap(),
            ))
            .unwrap();
        assert!(matches!(
            receiving.await.unwrap(),
            Some(PresenceEvent::Offer { .. })
        ));
        assert!(children.is_empty());
        notices.send_replace(());
        assert!(
            next_offer(&mut presence, &mut children, &mut changed, || async {
                false
            })
            .await
            .unwrap()
            .is_none()
        );
    }
}
