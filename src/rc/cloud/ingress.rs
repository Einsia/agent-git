//! A cloud connection cannot inherit owner RPC authority or unfiltered fanout.

use super::{
    access::{self, Permit},
    delegation,
    resources::Resources,
    store,
};
use crate::protocol::{Frame, RequestId, RpcError};
use agit_peer::access::{Policy, Principal};
use anyhow::Context;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[derive(Default)]
struct State {
    policy: Policy,
    resources: Resources,
}

pub struct Registry {
    state: Arc<RwLock<State>>,
    owners: Arc<delegation::Owners>,
    task: tokio::task::JoinHandle<()>,
    log: Option<crate::rc::diagnostics::Log>,
    reload: Option<fn() -> crate::Result<Resources>>,
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Registry {
    pub(in crate::rc) fn start(log: Option<crate::rc::diagnostics::Log>) -> Self {
        let state = Arc::new(RwLock::new(State::default()));
        let current = state.clone();
        let monitor = log.clone();
        let task = tokio::spawn(async move {
            let log = monitor;
            let mut healthy = None;
            let mut reload = tokio::time::interval(Duration::from_secs(1));
            reload.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                reload.tick().await;
                let loaded = tokio::task::spawn_blocking(|| {
                    Ok::<_, anyhow::Error>((store::policy()?, Resources::load()?))
                })
                .await;
                let mut state = current
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match loaded {
                    Ok(Ok((policy, resources))) => {
                        if (healthy != Some(true) || policy.revision() != state.policy.revision())
                            && let Some(log) = &log
                        {
                            log.record(
                                "cloud.policy_loaded",
                                serde_json::json!({"revision":policy.revision()}),
                            );
                        }
                        healthy = Some(true);
                        state.policy = policy;
                        state.resources.refresh(resources);
                    }
                    _ => {
                        if healthy != Some(false)
                            && let Some(log) = &log
                        {
                            log.record(
                                "cloud.policy_unavailable",
                                serde_json::json!({"action":"deny"}),
                            );
                        }
                        healthy = Some(false);
                        *state = State::default();
                    }
                }
            }
        });
        Self {
            state,
            owners: Default::default(),
            task,
            log,
            reload: Some(Resources::load),
        }
    }

    #[cfg(test)]
    pub fn fixed(policy: Policy) -> Self {
        Self {
            state: Arc::new(RwLock::new(State {
                policy,
                resources: Resources::default(),
            })),
            owners: Default::default(),
            task: tokio::spawn(std::future::pending()),
            log: None,
            reload: None,
        }
    }

    pub fn client(&self, principal: Principal, expires_at_ms: i64) -> Client {
        Client {
            principal,
            grant: None,
            controller: None,
            lease: Lease(Arc::new(RwLock::new(LeaseState::new(expires_at_ms)))),
            state: self.state.clone(),
            permits: Default::default(),
            live: Arc::new(RwLock::new(true)),
            session_events: Arc::new(AtomicBool::new(true)),
            log: self.log.clone(),
        }
    }

    pub fn admitted(
        &self,
        grant: agit_peer::cloud::ConnectionGrant,
    ) -> impl std::future::Future<Output = anyhow::Result<Client>> + Send + use<> {
        let mut client = self.client(grant.caller.clone(), grant.expires_at_ms);
        let (state, owners, reload) = (self.state.clone(), self.owners.clone(), self.reload);
        async move {
            let source = grant
                .session_controller
                .as_ref()
                .filter(|scope| scope.session_id.starts_with("local-"))
                .map(|scope| scope.session_id.clone());
            let resource_pin = if let Some(id) = source {
                let (resources, session) = tokio::task::spawn_blocking(move || {
                    let mut resources = Resources::load()?;
                    let session = resources.prepare_controller_source(&id)?;
                    Ok::<_, anyhow::Error>((resources, session))
                })
                .await??;
                let mut state = state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.resources.refresh(resources);
                Some(state.resources.pin_controller_source(session)?)
            } else {
                None
            };
            if grant.session_controller.is_some() || grant.project_controller.is_some() {
                let validated = delegation::validate_resources(
                    &grant,
                    &state
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .resources,
                );
                match (validated, reload) {
                    // Records refresh on a timer; a resource created since the last refresh must
                    // not be refused as permanently unavailable.
                    (Err(_), Some(reload)) => {
                        let current = tokio::task::spawn_blocking(reload).await??;
                        let mut state = state
                            .write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        state.resources.refresh(current);
                        delegation::validate_resources(&grant, &state.resources)?;
                    }
                    (validated, _) => validated?,
                }
            }
            // A delivery-only connection takes no ownership of the session: taking it would end
            // the controller the person's page holds, and nothing it may ask needs it.
            client.controller = if delivery_only(&grant) {
                None
            } else {
                owners.accept(&grant).await?
            };
            client.grant = Some(grant);
            if let Some(controller) = client.controller.as_mut() {
                controller.resource_pin = resource_pin;
            }
            Ok(client)
        }
    }
}

#[derive(Clone)]
pub(crate) struct Lease(Arc<RwLock<LeaseState>>);

struct LeaseState {
    expires_at_ms: i64,
    deadline: tokio::time::Instant,
}

impl LeaseState {
    fn new(expires_at_ms: i64) -> Self {
        let remaining = expires_at_ms
            .saturating_sub(chrono::Utc::now().timestamp_millis())
            .max(0);
        let now = tokio::time::Instant::now();
        let deadline = now
            .checked_add(Duration::from_millis(remaining as u64))
            .unwrap_or(now);
        Self {
            expires_at_ms,
            deadline,
        }
    }

    fn current(&self) -> bool {
        tokio::time::Instant::now() < self.deadline
            && chrono::Utc::now().timestamp_millis() < self.expires_at_ms
    }
}

impl Lease {
    pub fn deadline(&self) -> tokio::time::Instant {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .deadline
    }

    pub fn expires_at_ms(&self) -> i64 {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .expires_at_ms
    }

    fn current(&self) -> bool {
        self.0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current()
    }

    pub fn renew(&self, expires_at_ms: i64) -> anyhow::Result<()> {
        let mut lease = self
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        anyhow::ensure!(lease.current(), "expired cloud authority cannot be renewed");
        anyhow::ensure!(
            expires_at_ms > lease.expires_at_ms,
            "cloud lease must advance"
        );
        *lease = LeaseState::new(expires_at_ms);
        Ok(())
    }
}

#[derive(Clone)]
pub struct Client {
    pub principal: Principal,
    grant: Option<agit_peer::cloud::ConnectionGrant>,
    controller: Option<delegation::Controller>,
    lease: Lease,
    state: Arc<RwLock<State>>,
    permits: Arc<Mutex<HashMap<RequestId, Option<PendingPermit>>>>,
    live: Arc<RwLock<bool>>,
    session_events: Arc<AtomicBool>,
    log: Option<crate::rc::diagnostics::Log>,
}

struct PendingPermit {
    permit: Permit,
    observed: bool,
}

impl Drop for Client {
    fn drop(&mut self) {
        *self
            .live
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
    }
}

struct ExecutionAuthority {
    grant: Option<agit_peer::cloud::ConnectionGrant>,
    controller: Option<delegation::Controller>,
    lease: Lease,
    principal: Principal,
    role: String,
    permit: Permit,
    state: Arc<RwLock<State>>,
    live: Arc<RwLock<bool>>,
    request: RequestId,
    log: Option<crate::rc::diagnostics::Log>,
}

impl crate::rc::authority::Authority for ExecutionAuthority {
    fn turn_files_owner(&self) -> Option<crate::rc::input_attachments::Owner> {
        let grant = self.grant.as_ref()?;
        if grant.session_controller.is_some()
            || grant.project_controller.is_some()
            || grant.caller != grant.target.owner
            || grant.source.owner != grant.target.owner
        {
            return None;
        }
        Some(crate::rc::input_attachments::Owner::device(&grant.target))
    }
    fn permits_turn_files(&self, session: &str) -> bool {
        self.role == "operator"
            && self.permit.is_controlled_turn_for(session)
            && self.grant.as_ref().is_some_and(|grant| {
                grant.session_controller.is_none()
                    && grant.project_controller.is_none()
                    && grant.caller == grant.target.owner
                    && grant.source.owner == grant.target.owner
            })
    }
    fn owned_machine_grant(&self) -> Option<agit_peer::cloud::ConnectionGrant> {
        if self.permit.method != crate::protocol::method::PROJECT_PUBLICATION_BIND {
            return None;
        }
        let mut grant = self.grant.clone()?;
        if grant.session_controller.is_some()
            || grant.project_controller.is_some()
            || grant.caller != grant.target.owner
            || grant.source.owner != grant.target.owner
        {
            return None;
        }
        grant.expires_at_ms = self.lease.expires_at_ms();
        Some(grant)
    }

    fn folder_bind_owner(&self) -> Option<agit_peer::access::Principal> {
        if self.permit.method != crate::protocol::method::PROJECT_BIND {
            return None;
        }
        let grant = self.grant.as_ref()?;
        (grant.session_controller.is_none()
            && grant.project_controller.is_none()
            && grant.caller == grant.target.owner
            && grant.source.owner == grant.target.owner)
            .then(|| grant.target.owner.clone())
    }

    fn publication_grant(&self) -> Option<agit_peer::cloud::ConnectionGrant> {
        if self.permit.method != crate::protocol::method::SESSION_PUBLICATION_DELIVER {
            return None;
        }
        let mut grant = self.grant.clone()?;
        grant.session_controller.as_ref()?;
        grant.expires_at_ms = self.lease.expires_at_ms();
        Some(grant)
    }

    fn watch_owner(&self) -> Option<String> {
        self.controller
            .as_ref()
            .and_then(|controller| controller.watch_owner())
    }

    fn project(&self) -> Option<(&str, &std::path::Path)> {
        self.controller
            .as_ref()
            .and_then(|controller| controller.project())
    }

    fn admit(&self, accept: &mut dyn FnMut() -> bool) -> bool {
        let live = self
            .live
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let owner = self
            .controller
            .as_ref()
            .and_then(|controller| controller.current());
        let policy = delegation::policy(
            self.controller.as_ref(),
            &state.policy,
            &state.resources,
            &self.principal,
        );
        let allowed = (self.controller.is_none() || owner.is_some())
            && *live
            && self.lease.current()
            && self.permit.authority_matches(
                &state.resources,
                &policy,
                &self.principal,
                &self.role,
            );
        if !allowed && let Some(log) = &self.log {
            log.record("cloud.execution_rejected", serde_json::json!({"principal":self.principal,"request_id":self.request,"method":self.permit.method,"policy_revision":state.policy.revision(),"connected":*live,"grant_expires_at_ms":self.lease.expires_at_ms()}));
        }
        allowed && accept()
    }
}

#[derive(Debug)]
pub enum Rejection {
    Close,
    Reply(RpcError),
}

/// What a delivery-only connection is told for any request but its own.
const DELIVERY_ONLY: &str = "this connection only collects publication receipts";

/// Whether `grant` is the Hub's publication delivery for one session (see
/// [`agit_peer::cloud::SessionController::delivery_only`]).
fn delivery_only(grant: &agit_peer::cloud::ConnectionGrant) -> bool {
    grant
        .session_controller
        .as_ref()
        .is_some_and(|scope| scope.delivery_only)
}

impl Client {
    pub(crate) fn direct_device_owner(&self) -> bool {
        self.grant.as_ref().is_some_and(|grant| {
            grant.session_controller.is_none()
                && grant.project_controller.is_none()
                && grant.caller == grant.target.owner
                && grant.source.owner == grant.target.owner
        })
    }

    fn delivery_only(&self) -> bool {
        self.grant.as_ref().is_some_and(delivery_only)
    }

    fn current(&self) -> bool {
        *self
            .live
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            && self.lease.current()
            && self
                .controller
                .as_ref()
                .is_none_or(|controller| controller.current().is_some())
    }

    pub(crate) fn lease(&self) -> Lease {
        self.lease.clone()
    }

    /// A request holds its permit until its response is projected or dropped.
    pub fn in_flight(&self) -> bool {
        !self
            .permits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    pub fn accepts_notification(&self, frame: &Frame) -> bool {
        // A delivery-only connection follows no stream: it hears only its own requests' answers.
        if self.delivery_only() {
            return false;
        }
        if frame.method() == crate::protocol::method::SESSION_LIST_CHANGED {
            return self.hears_list_change(frame);
        }
        if !self.current()
            || self
                .controller
                .as_ref()
                .is_some_and(|controller| !controller.has_session_stream())
            || (!self.session_events.load(Ordering::Relaxed)
                && !matches!(frame.method(), "terminal.output" | "terminal.exited"))
        {
            return false;
        }
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let effective = delegation::policy(
            self.controller.as_ref(),
            &state.policy,
            &state.resources,
            &self.principal,
        );
        access::event_allowed(frame, &state.resources, &effective, &self.principal)
    }

    /// A `session.list.changed` reaches this connection only if its own `session.list` shows a
    /// row that changed, judged under the policy in force now and narrowed by any delegation, as
    /// the list's filter judges it. It needs no session stream, so a controller limited to one
    /// project hears changes there, and it passes while session events are off: the owner's own
    /// route turns those off to carry only terminals, and this is the only way the owner's local
    /// rows tell that route they changed. It carries no content.
    fn hears_list_change(&self, frame: &Frame) -> bool {
        let Some(audience) = frame.list_audience.as_deref() else {
            return false;
        };
        if !self.current() {
            return false;
        }
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let effective = delegation::policy(
            self.controller.as_ref(),
            &state.policy,
            &state.resources,
            &self.principal,
        );
        audience.heard_by(&effective, &self.principal)
    }

    pub fn authorize(&self, frame: Frame) -> Result<Frame, Rejection> {
        if !self.current() {
            return Err(Rejection::Close);
        }
        let mut permits = self
            .permits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // An error reply with a reused ID would consume the original request's permit.
        if permits.len() >= 64 || frame.id.as_ref().is_none_or(|id| permits.contains_key(id)) {
            return Err(Rejection::Close);
        }
        let id = frame.id.clone().unwrap();
        permits.insert(id.clone(), None);
        // Admitted by name, before the grant's access is consulted: whatever that access allows,
        // a delivery-only connection asks for receipts and nothing else.
        if self.delivery_only()
            && frame.method() != crate::protocol::method::SESSION_PUBLICATION_DELIVER
        {
            return Err(Rejection::Reply(RpcError::new(
                crate::protocol::ErrorCode::Forbidden,
                DELIVERY_ONLY,
            )));
        }
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let State { policy, resources } = &mut *state;
        let owner = self
            .controller
            .as_ref()
            .and_then(|controller| controller.current());
        if self.controller.is_some() && owner.is_none() {
            return Err(Rejection::Close);
        }
        let effective =
            delegation::policy(self.controller.as_ref(), policy, resources, &self.principal);
        if frame.method() == "session.enqueueReceipt"
            && !(self.controller.is_some()
                && self
                    .grant
                    .as_ref()
                    .and_then(|g| g.session_controller.as_ref())
                    .is_some_and(|c| {
                        frame
                            .params
                            .as_ref()
                            .is_some_and(|p| p["session_id"] == c.session_id)
                    }))
        {
            return Err(Rejection::Reply(RpcError::new(
                crate::protocol::ErrorCode::Forbidden,
                "queue receipt requires the current session controller",
            )));
        }
        // Only an owner-authenticated session controller acting for the owner
        // can inspect that owner's separate personal connection journal.
        if frame.method() == "session.ownerInputReceipt"
            && !(self.controller.is_some()
                && self.grant.as_ref().is_some_and(|grant| {
                    grant.session_controller.is_some()
                        && grant.target.owner == self.principal
                        && grant.source.owner == self.principal
                })
                && frame
                    .params
                    .as_ref()
                    .is_some_and(|p| p["controller_actor"] == serde_json::json!(self.principal)))
        {
            return Err(Rejection::Reply(RpcError::new(
                crate::protocol::ErrorCode::Forbidden,
                "owner receipt requires the owner's session controller",
            )));
        }
        let (mut frame, permit) = access::authorize(frame, &self.principal, &effective, resources)
            .map_err(Rejection::Reply)?;
        if let Some(controller) = &self.controller {
            controller.actor(&mut frame, &self.principal).map_err(|_| {
                Rejection::Reply(RpcError::new(
                    crate::protocol::ErrorCode::Forbidden,
                    "controller command is outside delegated authority",
                ))
            })?;
        }
        if frame.method() == "machine.describe"
            && let Some(enabled) = frame
                .params
                .as_ref()
                .and_then(|params| params["session_events"].as_bool())
        {
            self.session_events.store(enabled, Ordering::Relaxed);
        }
        let personal_rc_start = frame.authority.personal_rc_start.take();
        frame.authority = crate::rc::authority::Guard::new(ExecutionAuthority {
            grant: self.grant.clone(),
            controller: self.controller.clone(),
            principal: self.principal.clone(),
            lease: self.lease.clone(),
            role: frame.caller.as_ref().unwrap().role.clone(),
            permit: permit.clone(),
            state: self.state.clone(),
            live: self.live.clone(),
            request: id.clone(),
            log: self.log.clone(),
        });
        frame.authority.personal_rc_start = personal_rc_start;
        permits.insert(
            id,
            Some(PendingPermit {
                permit,
                observed: false,
            }),
        );
        drop(state);
        if frame.method() == crate::protocol::method::SESSION_PUBLICATION_DELIVER {
            frame
                .authority
                .publication_grant()
                .map_err(Rejection::Reply)?;
        }
        Ok(frame)
    }

    pub(crate) fn observe_response(&self, frame: &Frame) {
        let (Some(id), Some(result)) = (&frame.id, &frame.result) else {
            return;
        };
        if !self.current() {
            return;
        }
        let mut permits = self
            .permits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(Some(pending)) = permits.get_mut(id) else {
            return;
        };
        if !pending.observed {
            // Trusted response identities precede notification admission, independent of writer scheduling.
            pending.permit.observe(
                &mut self
                    .state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .resources,
                result,
            );
            pending.observed = true;
        }
    }

    pub fn project(&self, record: &str) -> crate::Result<Option<String>> {
        self.project_queued(record, None)
    }

    /// [`Self::project`] for a record taken from this client's queue, with the audience of the
    /// `session.list.changed` it carries: the JSON can't hold it, and the last check before
    /// writing asks it again under the policy in force then.
    pub(crate) fn project_queued(
        &self,
        record: &str,
        audience: Option<Arc<crate::rc::list_changes::Audience>>,
    ) -> crate::Result<Option<String>> {
        let mut frame: Frame =
            serde_json::from_str(record).context("executor produced an invalid frame")?;
        if frame.id.is_none() {
            frame.list_audience = audience;
            // Queued events must still be readable when their writer reaches them.
            return Ok(self.accepts_notification(&frame).then(|| frame.to_json()));
        }
        if !self.current() {
            self.record_dropped_response(&frame, "authority_expired");
            return Ok(None);
        }
        self.observe_response(&frame);
        let permit = frame.id.as_ref().and_then(|id| {
            self.permits
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(id)
        });
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let State { policy, resources } = &mut *state;
        let owner = self
            .controller
            .as_ref()
            .and_then(|controller| controller.current());
        if self.controller.is_some() && owner.is_none() {
            self.record_dropped_response(&frame, "controller_replaced");
            return Ok(None);
        }
        if let Some(Some(pending)) = &permit {
            let permit = &pending.permit;
            let effective =
                delegation::policy(self.controller.as_ref(), policy, resources, &self.principal);
            frame = permit.response(frame, resources, &effective, &self.principal);
            if permit.method == "machine.describe"
                && let Some(result) = frame.result.as_mut()
            {
                result["authority"] = serde_json::json!(
                    self.controller
                        .as_ref()
                        .map_or("cloud-principal", |controller| controller.authority())
                );
                result["access_ceiling"] = serde_json::json!(true);
                result["controller_delegation"] = serde_json::json!([
                    "session-v1",
                    "project-v1",
                    "project-history-v1",
                    "watch-v1",
                    "session-events-v1"
                ]);
                result["session_events"] =
                    serde_json::json!(self.session_events.load(Ordering::Relaxed));
                if let Some(result) = result.as_object_mut() {
                    result.remove("diagnostic_log");
                }
            }
            return Ok(Some(frame.to_json()));
        }
        if matches!(permit, Some(None)) {
            Ok(Some(frame.to_json()))
        } else {
            self.record_dropped_response(&frame, "request_permit_missing");
            Ok(None)
        }
    }

    fn record_dropped_response(&self, frame: &Frame, reason: &str) {
        if let Some(log) = &self.log {
            log.record(
                "cloud.response_dropped",
                serde_json::json!({
                    "request_id":frame.id,
                    "reason":reason,
                    "connected":*self.live.read().unwrap_or_else(std::sync::PoisonError::into_inner),
                    "lease_current":self.lease.current(),
                }),
            );
        }
    }

    pub fn receipt_key(&self, key: String, frame: &Frame) -> String {
        if self.controller.is_some() && frame.method() != "session.ownerInputReceipt" {
            serde_json::json!([
                "session-controller",
                self.principal.issuer,
                frame
                    .caller
                    .as_ref()
                    .and_then(|caller| caller.account_id.as_deref()),
                key
            ])
            .to_string()
        } else {
            serde_json::json!([self.principal, key]).to_string()
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use agit_peer::access::{Access, Resource, Rule};
    use serde_json::json;

    pub(crate) fn controller_fixture() -> (Registry, agit_peer::cloud::ConnectionGrant) {
        use agit_peer::cloud::{ConnectionGrant, Device, SessionController};
        let policy = Policy::new(
            1,
            vec![Rule {
                principal: principal(),
                resource: Resource::Session("native".into()),
                access: Access::Control,
            }],
        )
        .unwrap();
        let registry = Registry::fixed(policy);
        registry.state.write().unwrap().resources.observe(
            "session.list",
            &json!({"sessions":[{
                "session_id":"logical", "runtime_session_id":"native", "runtime":"codex",
                "workspace_id":"local-owner", "cwd":"/trusted"
            }]}),
        );
        let device = Device {
            id: "executor".into(),
            owner: principal(),
            machine_id: "machine".into(),
            display_name: "Fixture".into(),
            credential_epoch: 1,
            certificate: agit_peer::Identity::generate()
                .unwrap()
                .certificate()
                .clone(),
        };
        let now = chrono::Utc::now().timestamp_millis();
        let grant = ConnectionGrant {
            id: "grant".into(),
            caller: principal(),
            source: Device {
                id: "controller".into(),
                ..device.clone()
            },
            target: device,
            expires_at_ms: now + 60_000,
            project_controller: None,
            session_controller: Some(SessionController {
                session_id: "native".into(),
                runtime: "codex".into(),
                generation: 1,
                access: Access::Control,
                delivery_only: false,
            }),
        };
        (registry, grant)
    }

    /// Only an admitted current controller can provide authority for a publication receipt.
    #[test]
    fn publication_grant_follows_live_controller_policy_and_generation() {
        let home = tempfile::tempdir().unwrap();
        crate::rc::with_agit_home(home.path(), || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let (registry, mut grant) = controller_fixture();
                let now = chrono::Utc::now().timestamp_millis();
                let request = || {
                    Frame::request(
                        crate::protocol::method::SESSION_PUBLICATION_DELIVER,
                        json!({"session_id":"logical", "grant_id":"forged"}),
                    )
                };
                assert!(
                    crate::rc::authority::Guard::default()
                        .publication_grant()
                        .is_err()
                );
                let ordinary = registry.client(principal(), now + 60_000);
                assert!(ordinary.authorize(request()).is_err());
                let client = registry.admitted(grant.clone()).await.unwrap();
                assert!(
                    std::fs::read_dir(crate::rc::rc_dir().unwrap())
                        .unwrap()
                        .any(|entry| entry
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .starts_with("cloud-session-owner-"))
                );
                let frame = client.authorize(request()).unwrap();
                assert_eq!(frame.authority.publication_grant().unwrap().id, "grant");
                client.lease().renew(now + 120_000).unwrap();
                assert_eq!(
                    frame.authority.publication_grant().unwrap().expires_at_ms,
                    now + 120_000
                );
                let policy = std::mem::take(&mut registry.state.write().unwrap().policy);
                assert!(frame.authority.publication_grant().is_err());
                registry.state.write().unwrap().policy = policy;
                grant.id = "replacement".into();
                grant.session_controller.as_mut().unwrap().generation += 1;
                let replacement = registry.admitted(grant).await.unwrap();
                assert!(frame.authority.publication_grant().is_err());
                let fresh = replacement.authorize(request()).unwrap();
                assert_eq!(
                    fresh.authority.publication_grant().unwrap().id,
                    "replacement"
                );
                let history = replacement
                    .authorize(Frame::request(
                        "session.history",
                        json!({"session_id":"logical"}),
                    ))
                    .unwrap();
                assert!(history.authority.publication_grant().is_err());
                drop(replacement);
                assert!(fresh.authority.publication_grant().is_err());
            });
        });
    }

    fn principal() -> Principal {
        Principal {
            issuer: "https://cloud.example".into(),
            account_id: "reader".into(),
        }
    }

    /// Destination setup requires an owned machine grant and cannot lend receipt-delivery authority.
    /// A delivery-only controller is let through by name: `session.publication.deliver` for its
    /// session and nothing else, every other method refused with the same reason whatever the
    /// grant's access allows, and no event of the session reaches it. Admitting it leaves the
    /// controller that holds the session current. A device that refused a list of methods would
    /// let a method off that list through; one that took ownership for it would cut off the
    /// person's page whenever the Hub collected a receipt.
    #[test]
    fn a_delivery_only_controller_collects_receipts_and_nothing_else() {
        let home = tempfile::tempdir().unwrap();
        crate::rc::with_agit_home(home.path(), || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                use agit_peer::cloud::{ConnectionGrant, Device, SessionController};
                let registry = Registry::fixed(
                    Policy::new(
                        1,
                        vec![Rule {
                            principal: principal(),
                            resource: Resource::Session("native".into()),
                            access: Access::Control,
                        }],
                    )
                    .unwrap(),
                );
                registry.state.write().unwrap().resources.observe(
                    "session.list",
                    &json!({"sessions":[{
                        "session_id":"logical", "runtime_session_id":"native", "runtime":"codex",
                        "workspace_id":"local-owner", "cwd":"/trusted"
                    }]}),
                );
                let device = Device {
                    id: "executor".into(),
                    owner: principal(),
                    machine_id: "machine".into(),
                    display_name: "Fixture".into(),
                    credential_epoch: 1,
                    certificate: agit_peer::Identity::generate()
                        .unwrap()
                        .certificate()
                        .clone(),
                };
                let now = chrono::Utc::now().timestamp_millis();
                let grant = |id: &str, generation: u64, delivery_only: bool| ConnectionGrant {
                    id: id.into(),
                    caller: principal(),
                    source: Device {
                        id: "controller".into(),
                        ..device.clone()
                    },
                    target: device.clone(),
                    expires_at_ms: now + 60_000,
                    project_controller: None,
                    session_controller: Some(SessionController {
                        session_id: "native".into(),
                        runtime: "codex".into(),
                        generation,
                        access: Access::Control,
                        delivery_only,
                    }),
                };
                let page = registry.admitted(grant("page", 1, false)).await.unwrap();
                let history = || Frame::request("session.history", json!({"session_id":"logical"}));
                assert!(page.authorize(history()).is_ok());

                let driver = registry.admitted(grant("driver", 2, true)).await.unwrap();
                let deliver = driver
                    .authorize(Frame::request(
                        crate::protocol::method::SESSION_PUBLICATION_DELIVER,
                        json!({"session_id":"logical"}),
                    ))
                    .unwrap();
                assert_eq!(deliver.authority.publication_grant().unwrap().id, "driver");
                for (method, params) in [
                    ("machine.describe", json!({})),
                    ("session.history", json!({"session_id":"logical"})),
                    ("session.watch", json!({"session_id":"logical"})),
                    (
                        "session.subscribe",
                        json!({"session_id":"logical", "after_seq":0}),
                    ),
                    (
                        "turn.start",
                        json!({"session_id":"logical", "message":"hello"}),
                    ),
                    (
                        "session.setPermissionMode",
                        json!({"session_id":"logical", "mode":"bypass"}),
                    ),
                    ("terminal.open", json!({"cwd":"/trusted"})),
                    ("fs.readFile", json!({"path":"/trusted/notes.md"})),
                ] {
                    let request = Frame::request(method, params);
                    match driver.authorize(request.clone()) {
                        Err(Rejection::Reply(error)) => {
                            assert_eq!(error.message, DELIVERY_ONLY, "{method}");
                            assert!(error.is(crate::protocol::ErrorCode::Forbidden));
                            assert!(matches!(
                                driver.authorize(request.clone()),
                                Err(Rejection::Close)
                            ));
                            let denial =
                                Frame::error_response(request.id.unwrap(), error).to_json();
                            assert_eq!(driver.project(&denial).unwrap(), Some(denial.clone()));
                            assert!(driver.project(&denial).unwrap().is_none());
                        }
                        other => panic!("{method} reached a delivery-only connection: {other:?}"),
                    }
                }
                let event = Frame::event("logical", 1, "item.completed", json!({"item_id":"1"}));
                assert!(page.accepts_notification(&event));
                assert!(!driver.accepts_notification(&event));
                assert!(
                    page.authorize(history()).is_ok(),
                    "the page's controller stays current"
                );
            });
        });
    }

    #[tokio::test]
    async fn project_publication_grants_require_the_current_device_owner() {
        use agit_peer::cloud::{ConnectionGrant, Device};
        let owner = principal();
        let policy = || {
            Policy::new(
                1,
                vec![Rule {
                    principal: owner.clone(),
                    resource: Resource::Machine,
                    access: Access::Admin,
                }],
            )
            .unwrap()
        };
        let registry = Registry::fixed(policy());
        let device = Device {
            id: "executor".into(),
            owner: owner.clone(),
            machine_id: "machine".into(),
            display_name: "Fixture".into(),
            credential_epoch: 1,
            certificate: agit_peer::Identity::generate()
                .unwrap()
                .certificate()
                .clone(),
        };
        let grant = ConnectionGrant {
            id: "owner-grant".into(),
            caller: owner.clone(),
            source: Device {
                id: "controller".into(),
                ..device.clone()
            },
            target: device,
            expires_at_ms: chrono::Utc::now().timestamp_millis() + 60_000,
            session_controller: None,
            project_controller: None,
        };
        let request = || {
            Frame::request(
                crate::protocol::method::PROJECT_PUBLICATION_BIND,
                json!({"project_id":"project", "grant_id":"untrusted"}),
            )
        };
        let unbound = registry.client(owner.clone(), grant.expires_at_ms);
        assert!(
            unbound
                .authorize(request())
                .unwrap()
                .authority
                .owned_machine_grant()
                .is_err()
        );
        let client = registry.admitted(grant.clone()).await.unwrap();
        let frame = client.authorize(request()).unwrap();
        registry.state.write().unwrap().resources.observe(
            "session.list",
            &json!({"local":[{"runtime_session_id":"visible","runtime":"codex","cwd":"/trusted"}]}),
        );
        let turn = || {
            Frame::request(
                "turn.start",
                json!({"session_id":"visible","access_ceiling":"control"}),
            )
        };
        let input = client.authorize(turn()).unwrap();
        assert_eq!(input.caller.as_ref().unwrap().role, "operator");
        assert!(input.authority.permits_turn_files("visible"));
        assert!(!input.authority.permits_turn_files("another"));
        let scoped = client
            .authorize(Frame::request(
                "turn.steer",
                json!({"session_id":"visible","access_ceiling":"control"}),
            ))
            .unwrap();
        assert_eq!(scoped.caller.as_ref().unwrap().role, "operator");
        assert!(scoped.authority.permits_turn_files("visible"));
        assert!(!scoped.authority.permits_turn_files("another"));
        assert!(
            !unbound
                .authorize(turn())
                .unwrap()
                .authority
                .permits_turn_files("visible")
        );
        assert!(!frame.authority.permits_turn_files("visible"));
        assert_eq!(
            frame.authority.owned_machine_grant().unwrap().id,
            "owner-grant"
        );
        assert!(frame.authority.publication_grant().is_err());
        let bind = client
            .authorize(Frame::request("project.bind", json!({})))
            .unwrap();
        assert!(bind.authority.owned_machine_grant().is_err());
        // A folder bind names its owner, for the folder's destination, and lends nothing else.
        assert_eq!(bind.authority.folder_bind_owner(), Some(owner.clone()));
        assert!(frame.authority.folder_bind_owner().is_none());
        assert!(
            unbound
                .authorize(Frame::request("project.bind", json!({})))
                .unwrap()
                .authority
                .folder_bind_owner()
                .is_none()
        );
        registry.state.write().unwrap().policy = Policy::default();
        assert!(frame.authority.owned_machine_grant().is_err());
        registry.state.write().unwrap().policy = policy();
        let mut transferred = grant.clone();
        transferred.target.owner.account_id = "another-owner".into();
        let foreign = registry.admitted(transferred).await.unwrap();
        assert!(
            foreign
                .authorize(request())
                .unwrap()
                .authority
                .owned_machine_grant()
                .is_err()
        );
        assert!(
            foreign
                .authorize(Frame::request("project.bind", json!({})))
                .unwrap()
                .authority
                .folder_bind_owner()
                .is_none()
        );
        drop(client);
        assert!(frame.authority.owned_machine_grant().is_err());
    }

    fn policy() -> Policy {
        Policy::new(
            1,
            vec![Rule {
                principal: principal(),
                resource: Resource::Session("visible".into()),
                access: Access::Read,
            }],
        )
        .unwrap()
    }

    #[tokio::test]
    async fn revoked_or_disconnected_work_cannot_be_taken_from_the_executor_queue() {
        use crate::rc::ticket::{Abandon, ticket_authorized};
        let registry = Registry::fixed(policy());
        let client = registry.client(principal(), i64::MAX);
        registry.state.write().unwrap().resources.observe(
            "session.list",
            &json!({"local":[{"runtime_session_id":"visible","runtime":"codex","cwd":"/trusted"}]}),
        );
        let frame = client
            .authorize(Frame::request(
                "session.history",
                json!({"session_id":"visible"}),
            ))
            .unwrap();
        let (accepted, receipt) = ticket_authorized::<()>(frame.authority.clone());
        assert!(accepted.accept());
        registry.state.write().unwrap().policy = Policy::default();
        assert_eq!(receipt.abandon(), Abandon::AlreadyTaken);
        let (queued, receipt) = ticket_authorized::<()>(frame.authority.clone());
        assert!(!queued.accept());
        assert_eq!(receipt.abandon(), Abandon::NeverRan);
        registry.state.write().unwrap().policy = policy();
        let (queued, receipt) = ticket_authorized::<()>(frame.authority.clone());
        drop(client);
        assert!(!queued.accept());
        assert_eq!(receipt.abandon(), Abandon::NeverRan);
    }

    #[tokio::test(start_paused = true)]
    async fn renewed_authority_reaches_queued_work_but_cannot_resurrect_an_expired_lease() {
        use crate::rc::ticket::ticket_authorized;
        let registry = Registry::fixed(policy());
        registry.state.write().unwrap().resources.observe(
            "session.list",
            &json!({"local":[{"runtime_session_id":"visible","runtime":"codex","cwd":"/trusted"}]}),
        );
        let now = chrono::Utc::now().timestamp_millis();
        let client = registry.client(principal(), now + 60_000);
        let frame = client
            .authorize(Frame::request(
                "session.history",
                json!({"session_id":"visible"}),
            ))
            .unwrap();
        let (ticket, _) = ticket_authorized::<()>(frame.authority.clone());
        tokio::time::advance(Duration::from_secs(30)).await;
        client.lease().renew(now + 120_000).unwrap();
        tokio::time::advance(Duration::from_secs(31)).await;
        assert!(ticket.accept());
        tokio::time::advance(Duration::from_secs(90)).await;
        assert!(client.lease().renew(now + 240_000).is_err());
        let (ticket, _) = ticket_authorized::<()>(frame.authority.clone());
        assert!(!ticket.accept());
    }

    #[tokio::test(start_paused = true)]
    async fn live_connections_cannot_read_write_or_release_queued_work_after_grant_expiry() {
        use crate::rc::ticket::{Abandon, ticket_authorized};
        let registry = Registry::fixed(
            Policy::new(
                1,
                vec![Rule {
                    principal: principal(),
                    resource: Resource::Session("visible".into()),
                    access: Access::Control,
                }],
            )
            .unwrap(),
        );
        registry.state.write().unwrap().resources.observe(
            "session.list",
            &json!({"local":[{"runtime_session_id":"visible","runtime":"codex","cwd":"/trusted"}]}),
        );
        let client = registry.client(principal(), chrono::Utc::now().timestamp_millis() + 60_000);
        let request = Frame::request("turn.start", json!({"session_id":"visible"}));
        let queued = client.authorize(request.clone()).unwrap();
        let (ticket, receipt) = ticket_authorized::<()>(queued.authority.clone());
        let read = client
            .authorize(Frame::request(
                "session.history",
                json!({"session_id":"visible"}),
            ))
            .unwrap();
        let response = Frame::response(read.id.unwrap(), json!({"items":["private"]}));
        let mut event = Frame::notification("item.completed", json!({"text":"private"}));
        event.stream = Some("visible".into());
        assert!(client.project(&event.to_json()).unwrap().is_some());
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(*client.live.read().unwrap());
        assert!(!ticket.accept());
        assert_eq!(receipt.abandon(), Abandon::NeverRan);
        assert!(matches!(
            client.authorize(request.clone()),
            Err(Rejection::Close)
        ));
        assert!(matches!(
            client.authorize(Frame::request(
                "session.history",
                json!({"session_id":"visible"})
            )),
            Err(Rejection::Close)
        ));
        assert!(client.project(&event.to_json()).unwrap().is_none());
        assert!(client.project(&response.to_json()).unwrap().is_none());
        let renewed = registry.client(principal(), chrono::Utc::now().timestamp_millis() + 60_000);
        assert!(
            renewed
                .authorize(request)
                .unwrap()
                .authority
                .check()
                .is_ok()
        );
        assert!(queued.authority.check().is_err());
    }

    #[tokio::test]
    async fn request_ceiling_survives_queue_admission_without_elevating_policy() {
        let rule = |access| Rule {
            principal: principal(),
            resource: Resource::Session("visible".into()),
            access,
        };
        let registry = Registry::fixed(Policy::new(1, vec![rule(Access::Admin)]).unwrap());
        let client = registry.client(principal(), i64::MAX);
        registry.state.write().unwrap().resources.observe(
            "session.list",
            &json!({"local":[{"runtime_session_id":"visible","runtime":"codex","cwd":"/trusted"}]}),
        );
        let request = |ceiling| {
            Frame::request(
                "turn.start",
                json!({"session_id":"visible","access_ceiling":ceiling}),
            )
        };
        let queued = client.authorize(request("control")).unwrap();
        assert_eq!(queued.caller.as_ref().unwrap().role, "operator");
        assert!(
            queued
                .params
                .as_ref()
                .unwrap()
                .get("access_ceiling")
                .is_none()
        );
        assert!(queued.authority.check().is_ok());
        assert!(client.authorize(request("read")).is_err());
        assert!(client.authorize(request("invalid")).is_err());

        registry.state.write().unwrap().policy =
            Policy::new(2, vec![rule(Access::Control)]).unwrap();
        assert!(queued.authority.check().is_ok());
        let bounded = client.authorize(request("admin")).unwrap();
        assert_eq!(bounded.caller.as_ref().unwrap().role, "operator");
        registry.state.write().unwrap().policy = Policy::new(3, vec![rule(Access::Read)]).unwrap();
        assert!(queued.authority.check().is_err());
        assert!(bounded.authority.check().is_err());
    }

    #[tokio::test]
    async fn a_role_downgrade_cannot_reuse_queued_owner_authority() {
        let rule = |access| Rule {
            principal: principal(),
            resource: Resource::Session("visible".into()),
            access,
        };
        let registry = Registry::fixed(Policy::new(1, vec![rule(Access::Admin)]).unwrap());
        let client = registry.client(principal(), i64::MAX);
        registry.state.write().unwrap().resources.observe(
            "session.list",
            &json!({"local":[{"runtime_session_id":"visible","runtime":"codex","cwd":"/trusted"}]}),
        );
        let request = Frame::request("turn.start", json!({"session_id":"visible"}));
        let frame = client.authorize(request).unwrap();
        assert_eq!(frame.caller.as_ref().unwrap().role, "owner");
        assert!(frame.authority.check().is_ok());
        registry.state.write().unwrap().policy =
            Policy::new(2, vec![rule(Access::Control)]).unwrap();
        assert!(frame.authority.check().is_err());
        let fresh = client
            .authorize(Frame::request(
                "turn.start",
                json!({"session_id":"visible"}),
            ))
            .unwrap();
        assert_eq!(fresh.caller.as_ref().unwrap().role, "operator");
        assert!(fresh.authority.check().is_ok());
        let decoded: Frame = serde_json::from_str(&frame.to_json()).unwrap();
        assert!(decoded.authority.check().is_ok());
        assert!(!frame.to_json().contains("authority"));
    }

    #[tokio::test]
    async fn active_and_rejected_ids_remain_reserved_until_their_own_response() {
        let registry = Registry::fixed(policy());
        let client = registry.client(principal(), i64::MAX);
        let request = Frame::request("machine.describe", json!({}));
        client.authorize(request.clone()).unwrap();
        assert!(matches!(
            client.authorize(request.clone()),
            Err(Rejection::Close)
        ));
        let response = Frame::response(
            request.id.clone().unwrap(),
            json!({"authority":"local-owner","diagnostic_log":"private-path"}),
        );
        let projected: Frame =
            serde_json::from_str(&client.project(&response.to_json()).unwrap().unwrap()).unwrap();
        let result = projected.result.unwrap();
        assert_eq!(result["authority"], "cloud-principal");
        assert_eq!(
            result["controller_delegation"],
            json!([
                "session-v1",
                "project-v1",
                "project-history-v1",
                "watch-v1",
                "session-events-v1"
            ])
        );
        assert!(result.get("diagnostic_log").is_none());
        assert!(client.project(&response.to_json()).unwrap().is_none());

        let rejected = Frame::request("peer.list", json!({}));
        let Err(Rejection::Reply(error)) = client.authorize(rejected.clone()) else {
            panic!("peer management must be denied")
        };
        let mut replacement = request;
        replacement.id = rejected.id.clone();
        assert!(matches!(
            client.authorize(replacement.clone()),
            Err(Rejection::Close)
        ));
        let denial = Frame::error_response(rejected.id.unwrap(), error);
        assert!(client.project(&denial.to_json()).unwrap().is_some());
        client.authorize(replacement).unwrap();
    }

    #[tokio::test]
    async fn utility_connections_mute_only_their_own_session_events() {
        let registry = Registry::fixed(
            Policy::new(
                1,
                vec![Rule {
                    principal: principal(),
                    resource: Resource::Machine,
                    access: Access::Admin,
                }],
            )
            .unwrap(),
        );
        registry.state.write().unwrap().resources.observe(
            "session.list",
            &json!({"local":[{"runtime_session_id":"visible","runtime":"codex","cwd":"/trusted"}]}),
        );
        let utility = registry.client(principal(), i64::MAX);
        let interactive = registry.client(principal(), i64::MAX);
        let mut event = Frame::notification("item.completed", json!({}));
        event.stream = Some("visible".into());
        let event = event.to_json();
        assert!(utility.project(&event).unwrap().is_some());
        let describe = |params| {
            let request = utility
                .authorize(Frame::request("machine.describe", params))
                .unwrap();
            let response = Frame::response(request.id.unwrap(), json!({}));
            serde_json::from_str::<Frame>(&utility.project(&response.to_json()).unwrap().unwrap())
                .unwrap()
                .result
                .unwrap()
        };
        assert_eq!(
            describe(json!({"session_events":false}))["session_events"],
            false
        );
        assert!(utility.project(&event).unwrap().is_none());
        assert!(interactive.project(&event).unwrap().is_some());
        assert_eq!(describe(json!({}))["session_events"], false);
        for method in ["terminal.output", "terminal.exited"] {
            let terminal = Frame::notification(method, json!({})).to_json();
            assert!(utility.project(&terminal).unwrap().is_some());
        }
        let history = utility
            .authorize(Frame::request(
                "session.history",
                json!({"session_id":"visible"}),
            ))
            .unwrap();
        let reply = Frame::response(history.id.unwrap(), json!({"items":[]}));
        assert!(utility.project(&reply.to_json()).unwrap().is_some());
        registry.state.write().unwrap().policy = Policy::default();
        assert!(
            utility
                .project(&Frame::notification("terminal.output", json!({})).to_json())
                .unwrap()
                .is_none()
        );
        *utility.live.write().unwrap() = false;
        assert!(
            utility
                .authorize(Frame::request(
                    "machine.describe",
                    json!({"session_events":true})
                ))
                .is_err()
        );
        assert!(!utility.session_events.load(Ordering::Relaxed));
    }

    /// A `session.list.changed` reaches a connection exactly when that connection's own
    /// `session.list` would show a row that changed, under the policy in force when it is sent. It
    /// passes on a route that turned session events off, since the owner's own route does that
    /// and its local rows have no other way to say they changed. A rule that kept the
    /// session-events gate, required a stream, or judged by the project alone would fail one of
    /// these.
    #[tokio::test]
    async fn a_list_change_reaches_whoever_may_list_a_changed_row() {
        let registry = Registry::fixed(
            Policy::new(
                1,
                vec![
                    Rule {
                        principal: principal(),
                        resource: Resource::Project("p".into()),
                        access: Access::Read,
                    },
                    Rule {
                        principal: principal(),
                        resource: Resource::Session("private".into()),
                        access: Access::Deny,
                    },
                ],
            )
            .unwrap(),
        );
        let reader = registry.client(principal(), i64::MAX);
        reader.session_events.store(false, Ordering::Relaxed);
        let changed = |id: &str| {
            let mut pending = crate::rc::list_changes::Pending::default();
            pending.session(crate::rc::cloud::resources::Session {
                id: id.into(),
                native_id: id.into(),
                source: None,
                runtime: "codex".into(),
                cwd: String::new(),
                project: Some("p".into()),
            });
            pending.take().remove(0)
        };
        assert!(!reader.accepts_notification(&changed("private")));
        assert!(reader.accepts_notification(&changed("shared")));
        // Only the device mints one: a frame with this method and no audience reaches nobody,
        // even a reader of the project it names.
        let bare = Frame::notification(
            crate::protocol::method::SESSION_LIST_CHANGED,
            json!({"project_id": "p"}),
        );
        assert!(!reader.accepts_notification(&bare));
        registry.state.write().unwrap().policy = Policy::default();
        assert!(!reader.accepts_notification(&changed("shared")));
    }

    #[tokio::test]
    async fn new_session_events_are_admitted_before_the_creation_receipt_is_written() {
        let registry = Registry::fixed(
            Policy::new(
                1,
                vec![Rule {
                    principal: principal(),
                    resource: Resource::Project("project".into()),
                    access: Access::Control,
                }],
            )
            .unwrap(),
        );
        let root = tempfile::tempdir().unwrap();
        registry.state.write().unwrap().resources.observe(
            "project.bind",
            &json!({
                "project_id":"project", "local_path":root.path(),
            }),
        );
        let client = registry.client(principal(), i64::MAX);
        let request = client
            .authorize(Frame::request(
                "session.start",
                json!({"project_id":"project"}),
            ))
            .unwrap();
        let response = Frame::response(
            request.id.clone().unwrap(),
            json!({"session":{
                "session_id":"new", "runtime_session_id":"native", "runtime":"codex",
                "workspace_id":crate::rc::endpoint::WORKSPACE, "project_id":"project",
            }}),
        );
        let mut event = Frame::notification("item.completed", json!({}));
        event.stream = Some("new".into());
        assert!(!client.accepts_notification(&event));
        let mut unrelated = response.clone();
        unrelated.id = Some(RequestId::Str("unrelated".into()));
        client.observe_response(&unrelated);
        assert!(!client.accepts_notification(&event));
        client.observe_response(&response);
        assert!(client.accepts_notification(&event));
        assert!(matches!(client.authorize(request), Err(Rejection::Close)));
        registry.state.write().unwrap().policy = Policy::default();
        assert!(client.project(&event.to_json()).unwrap().is_none());
        let written = client.project(&response.to_json()).unwrap().unwrap();
        assert!(
            serde_json::from_str::<Frame>(&written)
                .unwrap()
                .error
                .is_some()
        );
    }

    #[tokio::test]
    async fn queued_results_and_events_use_current_policy() {
        let registry = Registry::fixed(policy());
        let client = registry.client(principal(), i64::MAX);
        let list = Frame::request("session.list", json!({}));
        client.authorize(list.clone()).unwrap();
        let result = json!({"sessions":[], "local":[
            {"runtime_session_id":"visible","runtime":"codex","cwd":"/trusted"},
            {"runtime_session_id":"hidden","runtime":"codex","cwd":"/private"}
        ]});
        let projected = client
            .project(&Frame::response(list.id.unwrap(), result).to_json())
            .unwrap()
            .unwrap();
        let projected: Frame = serde_json::from_str(&projected).unwrap();
        assert_eq!(
            projected.result.unwrap()["local"].as_array().unwrap().len(),
            1
        );
        let read = Frame::request("session.history", json!({"session_id":"visible"}));
        client.authorize(read.clone()).unwrap();
        let mut event = Frame::notification("item.completed", json!({"text":"private transcript"}));
        event.stream = Some("visible".into());
        assert!(client.project(&event.to_json()).unwrap().is_some());
        registry.state.write().unwrap().policy = Policy::default();
        let response = Frame::response(read.id.unwrap(), json!({"items":["private transcript"]}));
        let projected = client.project(&response.to_json()).unwrap().unwrap();
        assert!(!projected.contains("private transcript"));
        assert!(
            serde_json::from_str::<Frame>(&projected)
                .unwrap()
                .error
                .is_some()
        );
        assert!(client.project(&event.to_json()).unwrap().is_none());
    }
}
