use super::*;
use std::io::Read;
use std::path::Path;

fn shared_claude_available(
    runtime: &str,
    session: &str,
    cwd: &Path,
    caller: &crate::protocol::CallerClaim,
) -> bool {
    #[cfg(unix)]
    {
        runtime == "claude-code"
            && caller.is_owner()
            && crate::rc::native_claude::Client::available(session, cwd)
    }
    #[cfg(not(unix))]
    {
        let _ = (runtime, session, cwd, caller);
        false
    }
}

/// What `session.resume` with `attach_only` may do here: join only a Claude Code terminal it can
/// attach to for native control. Anything else would launch the runtime, so it is refused with
/// the reason `not_running`, before any launch is reserved. A conversation already running in
/// the daemon is answered before this is asked.
pub(super) fn attach_only_refusal(
    attach_only: bool,
    runtime: &str,
    thread: &str,
    cwd: &Path,
) -> Result<(), RpcError> {
    if !attach_only {
        return Ok(());
    }
    #[cfg(unix)]
    if runtime == "claude-code" && crate::rc::native_claude::Client::available(thread, cwd) {
        return Ok(());
    }
    let _ = (runtime, thread, cwd);
    Err(not_running_error())
}

/// The refusal of an attach-only opening that finds no terminal to join.
pub(super) fn not_running_error() -> RpcError {
    let mut error = RpcError::new(
        ErrorCode::SessionBusy,
        crate::rc::harness::AttachOnlyNotRunning.to_string(),
    );
    error.data = Some(serde_json::json!({"retryable": false, "reason": "not_running"}));
    error
}

fn active_writer_error(
    runtime: &str,
    session: &str,
    cwd: &Path,
    caller: &crate::protocol::CallerClaim,
) -> RpcError {
    #[cfg(unix)]
    if runtime == "claude-code"
        && caller.is_owner()
        && crate::rc::native_claude::Client::reconnecting(session, cwd)
    {
        let mut error = busy_error();
        error.data = Some(serde_json::json!({
            "retryable": true,
            "outcome": "not_sent",
            "reason": "native_control_reconnecting"
        }));
        return error;
    }
    #[cfg(not(unix))]
    let _ = (cwd, caller);
    if native_writer_active(runtime, session) == Some(true) {
        // A native writer or an uncertain known registration prevents another writer.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut error = classified(busy_error(), false, "native_writer_active");
        // The owner could share a terminal Claude session; say why this one cannot be.
        #[cfg(unix)]
        if runtime == "claude-code"
            && caller.is_owner()
            && let Some(reason) = crate::rc::native_claude::status::unavailable()
            && let Some(data) = error.data.as_mut().and_then(|data| data.as_object_mut())
        {
            data.insert("shared_control".into(), serde_json::json!(reason));
        }
        return error;
    }
    // Only transcript age is known, and it stops counting once the transcript stays quiet.
    classified(
        RpcError::new(
            ErrorCode::SessionBusy,
            "this conversation was written moments ago by a process this machine cannot identify",
        )
        .with_hint("control is admitted once the transcript stays quiet; nothing was launched"),
        true,
        "native_recent_activity",
    )
}

impl Daemon {
    /// Local sessions on this machine that can be taken over.
    ///
    /// The test is **the session record's cwd lands inside a project this workspace binds** —
    /// not which directory the file sits in (codex splits directories by date; the path carries
    /// no project information).
    ///
    /// Enumerating opens no transcript; only the most recent [`LOCAL_GIST_BUDGET`] sessions in
    /// the web listing are parsed once each for a gist, so the cost is a constant rather than
    /// "times the number of sessions on disk". The internal locate for resume / watch passes
    /// [`LocalSessionScan::Locate`] and opens no transcript for a gist at all.
    pub(super) fn local_sessions(
        &self,
        workspace_id: &str,
        purpose: LocalSessionScan,
    ) -> Vec<LocalSession> {
        self.local_session_scan(self.mirror.roots(workspace_id))
            .scan(purpose)
    }

    pub(super) fn local_session_scan(&self, roots: policy::CanonicalRoots) -> LocalSessionSnapshot {
        LocalSessionSnapshot {
            roots,
            supervised: self
                .sessions
                .values()
                .filter(|session| session.info.native_source.is_none())
                .filter_map(|session| session.runtime_thread_id.clone())
                .collect(),
        }
    }

    pub(super) fn prepare_session_list(
        &self,
        frame: &Frame,
    ) -> Result<LocalSessionSnapshot, RpcError> {
        let caller = caller_scope(frame)?;
        require_role(&caller, frame.method())?;
        if !self.mirror.has_workspace(&caller.workspace_id) {
            return Err(RpcError::new(
                ErrorCode::WorkspaceNotFound,
                "workspace is not bound on this machine",
            ));
        }
        Ok(self.local_session_scan(self.roots_for(&caller)))
    }

    /// [`Self::finish_session_list`], logging where this list spent its time.
    pub(super) fn finish_session_list_timed(
        &mut self,
        frame: &Frame,
        roots: &policy::CanonicalRoots,
        local: Vec<LocalSession>,
        timing: ListTiming,
    ) -> Result<serde_json::Value, RpcError> {
        let local_rows = local.len();
        let finishing = std::time::Instant::now();
        let result = self.finish_session_list(frame, roots, local);
        let session_rows = result
            .as_ref()
            .ok()
            .and_then(|value| value["sessions"].as_array())
            .map_or(0, Vec::len);
        crate::rc::diagnostics::event(
            "session.list_timing",
            serde_json::json!({
                "executor_request_id": crate::rc::diagnostics::rpc_id(frame.id.as_ref()),
                "include_local": timing.include_local,
                "local_rows": local_rows,
                "session_rows": session_rows,
                "lock_prepare_ms": timing.lock_prepare,
                "prepare_ms": timing.prepare,
                "scan_ms": timing.scan,
                "enumerate_ms": timing.scan_times.enumerate,
                "gist_ms": timing.scan_times.gist,
                "lock_finish_ms": timing.lock_finish,
                "finish_ms": crate::rc::diagnostics::elapsed_ms(finishing),
                "total_ms": crate::rc::diagnostics::elapsed_ms(timing.started),
            }),
        );
        result
    }

    pub(super) fn finish_session_list(
        &mut self,
        frame: &Frame,
        roots: &policy::CanonicalRoots,
        local: Vec<LocalSession>,
    ) -> Result<serde_json::Value, RpcError> {
        let caller = caller_scope(frame)?;
        require_role(&caller, frame.method())?;
        if !self.mirror.has_workspace(&caller.workspace_id) || self.roots_for(&caller) != *roots {
            return Err(RpcError::new(
                ErrorCode::WorkspaceNotFound,
                "workspace folders changed during discovery; refresh the list",
            ));
        }
        // Native metadata belongs to the managed row once supervision takes over.
        let native: std::collections::HashMap<_, _> = local
            .iter()
            .map(|row| ((row.runtime.as_str(), row.runtime_session_id.as_str()), row))
            .collect();
        for session in self.sessions.values_mut().filter(|session| {
            session.info.workspace_id == caller.workspace_id
                && session.info.native_source.is_some()
                && session.info.title.is_none()
                && session.info.gist.is_none()
        }) {
            if let (Some(source), Some(native)) = (
                session.info.native_source.as_ref(),
                session.runtime_thread_id.as_deref(),
            ) {
                (session.info.title, session.info.gist) =
                    source_sessions::catalog_labels(source, native);
            }
        }
        for session in self.sessions.values_mut().filter(|session| {
            session.info.workspace_id == caller.workspace_id && session.info.native_source.is_none()
        }) {
            if let Some(row) = session
                .runtime_thread_id
                .as_deref()
                .and_then(|id| native.get(&(session.info.runtime.as_str(), id)))
                .map(|row| (*row).clone())
            {
                take_list_labels(&mut session.info, &row);
            }
        }
        // Dormant roster identities must remain discoverable after a daemon restart.
        // Native rows stay available for read-only history and explicit resume.
        let catalog = self
            .roster
            .sessions
            .values()
            .any(|entry| entry.workspace_id == caller.workspace_id && entry.native_source.is_some())
            .then(crate::rc::runtime_catalog::Catalog::open)
            .and_then(Result::ok);
        let mut dormant = Vec::new();
        for (id, entry) in &self.roster.sessions {
            if self.sessions.contains_key(id)
                || entry.workspace_id != caller.workspace_id
                || policy::require_within(Path::new(&entry.cwd), roots).is_err()
            {
                continue;
            }
            let (title, gist, modified_at) = if let Some(source) = &entry.native_source {
                // A native thread ID alone cannot identify a conversation across source homes.
                let Some(row) = catalog.as_ref().and_then(|catalog| {
                    catalog
                        .lookup(&source.session_ref(&entry.thread_id))
                        .ok()
                        .flatten()
                }) else {
                    continue;
                };
                let project = entry
                    .project_id
                    .as_deref()
                    .and_then(|id| self.mirror.project_path(&entry.workspace_id, id));
                if row.source_id != source.source_id
                    || row.native_session_id != entry.thread_id
                    || row.runtime != entry.runtime
                    || row.cwd != Path::new(&entry.cwd)
                    || !project.is_some_and(|root| row.cwd.starts_with(root))
                {
                    continue;
                }
                let modified_at = row
                    .updated_at_ms
                    .and_then(chrono::DateTime::from_timestamp_millis)
                    .unwrap_or_default()
                    .to_rfc3339();
                (row.title, row.gist, modified_at)
            } else {
                let Some(row) = native.get(&(entry.runtime.as_str(), entry.thread_id.as_str()))
                else {
                    continue;
                };
                if row.cwd != entry.cwd {
                    continue;
                }
                (row.title.clone(), row.gist.clone(), row.modified_at.clone())
            };
            let lineage = entry
                .agit_session
                .as_deref()
                .zip(entry.expected_agent_id.as_deref())
                .and_then(|(route, identity)| {
                    crate::rc::lineage::AgitSession::parse(route, identity).ok()
                });
            let source_id = entry
                .native_source
                .as_ref()
                .map(|source| source.source_id.as_str());
            dormant.push(self.stamped(SessionInfo {
                interrupt_fenced: None,
                interrupted: self.roster.interrupted.get(id).cloned(),
                paused: self.roster.paused.get(id).cloned(),
                lease: None,
                publication: None,
                native_source: entry.native_source.clone(),
                session_id: id.clone(),
                runtime_session_id: Some(entry.thread_id.clone()),
                workspace_id: entry.workspace_id.clone(),
                project_id: entry.project_id.clone(),
                runtime: entry.runtime.clone(),
                agent: lineage.as_ref().map(|lineage| lineage.slug()),
                branch: lineage.as_ref().map(|lineage| lineage.branch().into()),
                status: SessionStatus::Ended,
                last_seq: 0,
                title,
                labels_withheld: None,
                gist,
                dangerous: self.roster.transcript_ever_dangerous_in(
                    &entry.runtime,
                    source_id,
                    &entry.thread_id,
                    &entry.workspace_id,
                    &entry.cwd,
                ),
                permission_mode: entry.restart_permission_mode(),
                created_at: modified_at.clone(),
                updated_at: modified_at,
            }));
        }
        let snapshot = self.local_session_scan(self.roots_for(&caller));
        let local = local
            .into_iter()
            .filter(|item| !snapshot.supervised.contains(&item.runtime_session_id))
            .collect();
        let sessions = self
            .sessions
            .values()
            .filter(|session| session.info.workspace_id == caller.workspace_id)
            .map(|session| self.stamped(session.info.clone()))
            .chain(dormant)
            .collect();
        let mut result = serde_json::to_value(SessionListResult { sessions, local }).unwrap();
        // The bare Codex inbox uses the default home. A copied thread in another
        // home can have the same UUID and cwd without owning that address.
        if result["local"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
            && let Ok(Some(source)) = crate::rc::runtime_sources::Registry::open()
                .and_then(|registry| registry.default_for_launch())
        {
            let shared: std::collections::HashSet<_> = self
                .sessions
                .values()
                .filter(|live| {
                    !live.ended
                        && live.shared_executor
                        && live.info.workspace_id == caller.workspace_id
                        && live.info.native_source.as_ref() == Some(&source)
                })
                .filter_map(|live| live.runtime_thread_id.as_deref())
                .collect();
            for row in result["local"].as_array_mut().unwrap() {
                if row["runtime"] == "codex"
                    && row["runtime_session_id"]
                        .as_str()
                        .is_some_and(|id| shared.contains(id))
                {
                    row["native_source"] = serde_json::json!(source);
                }
            }
        }
        Ok(result)
    }

    /// Adopt a conversation found on this machine into the workspace without launching it.
    ///
    /// The owner shares it on purpose: from then on the workspace lists it under a logical
    /// identity like any session continued there, and members read it. Nothing runs and the
    /// transcript is untouched; a later resume takes over the same identity, so sharing twice,
    /// or sharing one that already runs here, returns the identity it has.
    pub(super) fn share_session(&mut self, frame: &Frame) -> Result<serde_json::Value, RpcError> {
        let caller = caller_scope(frame)?;
        require_role(&caller, frame.method())?;
        let p: crate::protocol::SessionShare = frame.params_as()?;
        if !self.mirror.has_workspace(&caller.workspace_id) {
            return Err(RpcError::new(
                ErrorCode::WorkspaceNotFound,
                "workspace is not bound on this machine",
            ));
        }
        let elsewhere = || {
            RpcError::new(
                ErrorCode::SessionNotFound,
                "that conversation is not in this project; refresh the session list",
            )
        };
        // A conversation running here is already shared; the scan below skips it.
        if let Some(info) = self.supervised_in(&p.runtime_session_id, &caller) {
            if info.runtime != p.runtime || info.project_id.as_deref() != Some(&p.project_id) {
                return Err(elsewhere());
            }
            return Ok(serde_json::to_value(crate::protocol::SessionShareResult {
                session: self.stamped(info),
            })
            .unwrap());
        }
        let located = self.locate_local(&caller.workspace_id, &p.runtime_session_id)?;
        if located.runtime != p.runtime || located.project_id.as_deref() != Some(&p.project_id) {
            return Err(elsewhere());
        }
        let workspace = caller.workspace_id.clone();
        let cwd = located.cwd.to_string_lossy().into_owned();
        let logical =
            match self
                .roster
                .logical_for_thread(&p.runtime, &p.runtime_session_id, &workspace)
            {
                Some(logical) => logical,
                None => {
                    let logical = crate::domain::meta::mint_session_id();
                    let previous = self.roster.clone();
                    let ever_dangerous = danger::judge(
                        &self.roster,
                        &p.runtime,
                        &p.runtime_session_id,
                        &workspace,
                        &cwd,
                    )
                    .ever_dangerous();
                    let entry = roster::Entry {
                        native_source: None,
                        runtime: p.runtime.clone(),
                        thread_id: p.runtime_session_id.clone(),
                        cwd: cwd.clone(),
                        workspace_id: workspace.clone(),
                        project_id: Some(p.project_id.clone()),
                        agit_session: None,
                        expected_agent_id: None,
                        permission_mode: None,
                        guard_attempts: Default::default(),
                        prior_threads: Vec::new(),
                        ever_dangerous,
                        project_share: false,
                    };
                    if let Err(error) = self.roster.record(&logical, entry) {
                        self.roster = previous;
                        return Err(RpcError::new(ErrorCode::Forbidden, error.to_string()));
                    }
                    if self.roster.save().is_err() {
                        self.roster = previous;
                        return Err(classified(
                            RpcError::new(
                                ErrorCode::Internal,
                                "the share could not be persisted; nothing changed",
                            ),
                            false,
                            "state_unwritable",
                        ));
                    }
                    logical
                }
            };
        let entry = self
            .roster
            .get(&logical)
            .ok_or_else(|| RpcError::new(ErrorCode::Internal, "shared identity is missing"))?;
        let now = chrono::Utc::now().to_rfc3339();
        let info = SessionInfo {
            interrupt_fenced: None,
            interrupted: None,
            paused: None,
            lease: None,
            publication: None,
            native_source: None,
            session_id: logical.clone(),
            runtime_session_id: Some(entry.thread_id.clone()),
            workspace_id: workspace.clone(),
            project_id: entry.project_id.clone(),
            runtime: entry.runtime.clone(),
            agent: None,
            branch: None,
            status: SessionStatus::Ended,
            last_seq: 0,
            title: located.title,
            labels_withheld: None,
            gist: located.gist,
            dangerous: self.roster.transcript_ever_dangerous(
                &entry.runtime,
                &entry.thread_id,
                &workspace,
                &entry.cwd,
            ),
            permission_mode: entry.restart_permission_mode(),
            created_at: now.clone(),
            updated_at: now,
        };
        Ok(serde_json::to_value(crate::protocol::SessionShareResult {
            session: self.stamped(info),
        })
        .unwrap())
    }

    /// Take over a local session.
    ///
    /// Same semantics as `agit resume`: the fast path resumes natively (the harness's own
    /// `--resume`), content untouched, id unchanged. The slow path (across harnesses,
    /// materializing a new id) is not done in RC — that changes something on the user's machine
    /// without being asked.
    pub(super) fn prepare_resume_session(
        &mut self,
        p: SessionResume,
        caller: &crate::protocol::CallerClaim,
        frames: &mpsc::Sender<Frame>,
        authority: &crate::rc::authority::Guard,
    ) -> Result<SessionOpening, RpcError> {
        if !self.mirror.has_workspace(&p.workspace_id) {
            return Err(RpcError::new(
                ErrorCode::WorkspaceNotFound,
                format!("workspace {} is not bound on this machine", p.workspace_id),
            ));
        }
        if let Some(project) = p.project_id.as_deref() {
            let root = self
                .mirror
                .project_path(&p.workspace_id, project)
                .ok_or_else(|| source_sessions::unavailable("requested project is not bound"))?;
            authority.check_project(project, &root)?;
        }
        // Already supervised: hand it straight back rather than starting a second process to
        // fight over the same transcript file.
        //
        // **Look it up by workspace** (`supervised_in`). A `find` over `self.sessions.values()`
        // that does not compare workspaces lets a member of B hand in one of A's harness thread
        // ids and get A's session `SessionInfo` back verbatim — and the hub registers that
        // response as "a session just created" into B's projection row, so B's operator passes
        // `session_belongs_to` from then on and A's stream starts fanning out to B's viewers.
        //
        // This branch **judges no danger**: it hands back only metadata `session.list` already
        // exposed, not one byte of transcript. Judging here would instead close off the
        // operator's last route to "what state is that dangerous session in now", while the
        // genuinely dangerous actions (sending a message, allowing an approval) each sit behind
        // their own gate.
        if self.ending_in(&p.session_id, caller) {
            return Err(classified(
                RpcError::new(
                    ErrorCode::SessionBusy,
                    "that session ended while an accepted instruction is still settling",
                )
                .with_hint(
                    "wait for the outstanding instruction to resolve before resuming this conversation",
                ),
                true,
                "settling",
            ));
        }
        if let Some(mut info) = self.supervised_in(&p.session_id, caller) {
            // A conversation already running here keeps its mode; the reply says which. A mode
            // named here is still judged, so a refusal says why rather than passing unnoticed.
            if let Some(mode) = p.permission_mode {
                require_owner_to_loosen(
                    Some(caller),
                    mode,
                    self.sessions
                        .get(&info.session_id)
                        .map(|live| live.authorization_baseline()),
                )?;
            }
            if let Some(project) = p.project_id.as_deref()
                && info.project_id.as_deref() != Some(project)
            {
                self.align_resume_project(&info.session_id, project, caller)?;
                info.project_id = Some(project.to_owned());
            }
            if info.native_source.is_some() {
                self.session_channel(&info.session_id, caller, Need::Brake)?;
                let project = info.project_id.as_deref().ok_or_else(|| {
                    source_sessions::unavailable("session has no project binding")
                })?;
                let path = self
                    .mirror
                    .project_path(&p.workspace_id, project)
                    .ok_or_else(|| {
                        source_sessions::unavailable("session project is no longer bound")
                    })?;
                authority.check_project(project, &path)?;
            }
            return Ok(SessionOpening::Ready(
                serde_json::to_value(SessionResumeResult {
                    session: self.stamped(info),
                    launched: None,
                })
                .unwrap(),
            ));
        }

        // The durable mapping for logical ids (the main path after a daemon restart): the web
        // stores the `agit-...` id while the harness only knows its own thread id. The roster
        // joins the two ids back together and the session keeps one logical identity — for the
        // web, "the daemon restarted" does not exist.
        if let Some(project) = p.project_id.as_deref()
            && self.roster.get(&p.session_id).is_some()
        {
            self.align_resume_project(&p.session_id, project, caller)?;
        }
        if let Some(entry) = self.roster.get(&p.session_id).cloned() {
            if let Some(source) = &entry.native_source {
                return self.prepare_source_resume(
                    p,
                    caller,
                    frames,
                    (&source.source_id, &entry.thread_id),
                    Some(entry.clone()),
                    authority,
                );
            }
            // Tenant boundary: a session resumes only from the workspace it is registered
            // under. Comparing cwd alone is not enough — the same directory (or a subdirectory
            // of it) can be bound once by each of two workspaces, and then B's request takes A's
            // session over under the same logical id, with every later event and permission
            // charged to B. Overlapping paths are not tenant isolation.
            if entry.workspace_id != p.workspace_id {
                return Err(RpcError::new(
                    ErrorCode::SessionNotFound,
                    format!("no session {} in this workspace", p.session_id),
                )
                .with_hint("that session belongs to a different workspace"));
            }
            // Whether this session **ever** ran without approvals, for its marker.
            //
            // **The question is about that transcript, not this row.** What `resume_from` hands
            // over below is `entry.thread_id` — one harness transcript, and one transcript can
            // be pointed at by several rows: when the same directory is bound once by each of
            // two workspaces, the workspace test in `logical_for_thread` requires each side to
            // mint its own logical id (see the comment on `take_over_local_session`), and the
            // danger bit is armed per row. So ws-a's row poisoned and ws-b's row clean is the
            // **designed** state; asking only about your own row shows ws-b's clean sibling as
            // clean.
            //
            // When the ledger cannot be read (`history_lost`) **every session is treated as
            // dangerous**, and that branch of the test is still there — see
            // `Roster::transcript_ever_dangerous`.
            let danger = danger::authorize(
                &self.roster,
                &entry.runtime,
                &entry.thread_id,
                &p.workspace_id,
                &entry.cwd,
            );
            // The danger pre-write row from `prepare_spawn` may carry an empty thread id (the
            // harness crashed before reporting a native id). An empty string is not a resumable
            // address: feeding it to `--resume` starts a **brand new** conversation wearing the
            // old session's logical identity and permission mode. Refuse honestly; the
            // transcript, if it exists at all, shows up in the local sessions list and is taken
            // over there by its real thread id.
            if entry.thread_id.is_empty() {
                return Err(RpcError::new(
                    ErrorCode::SessionNotFound,
                    "this session crashed before its harness reported a native id, so there is no thread to resume",
                )
                .with_hint(
                    "if its transcript exists it appears in the local sessions list; take it over from there",
                ));
            }
            require_active_runtime(&entry.runtime, &entry.thread_id)?;
            let permission_mode = resume_mode(
                caller,
                &entry.runtime,
                p.permission_mode,
                entry.restart_permission_mode(),
            )?;
            if p.permission_mode.is_some() && !entry.guard_attempts.is_empty() {
                return Err(plan_restart_pending());
            }
            let roots = self.roots_for(caller);
            let cwd = policy::require_within(std::path::Path::new(&entry.cwd), &roots)
                .map_err(|e| {
                    RpcError::new(ErrorCode::PathNotAllowed, e.to_string()).with_hint(
                        "that session's working directory is outside this workspace's bound folders",
                    )
                })?;
            if let Some(error) = self.release_failed_refusal(&entry.thread_id) {
                return Err(error);
            }
            attach_only_refusal(p.attach_only, &entry.runtime, &entry.thread_id, &cwd)?;
            if transcript_likely_active(&entry.runtime, &entry.thread_id, &cwd)
                && !shared_claude_available(&entry.runtime, &entry.thread_id, &cwd, caller)
            {
                return Err(self.with_lease(
                    active_writer_error(&entry.runtime, &entry.thread_id, &cwd, caller),
                    &entry.thread_id,
                ));
            }
            // A turn a daemon that died left open is closed at the next start, where the writer is
            // proven gone (`open_turns`). A resume never writes the transcript: the terminal it
            // may attach to can be running a tool whose result is still to come.
            // The cell in the roster may hold legacy lineage that does not pass today's test.
            //
            // This path must not fail hard: the session belongs to the user, the roster is our
            // own ledger, and refusing to resume a whole conversation over one questionable
            // lineage plainly costs more. It must not pretend nothing is wrong either — a
            // session with no lineage runs normally and simply **settles no commit ever again**,
            // and `agit rc start --detach` points stderr at /dev/null, which is exactly the
            // deployment shape where this most needs to be seen. So: degrade to "no lineage",
            // and carry that word through to the web.
            let lineage = resume_lineage(
                self.settlement_feature(),
                &entry,
                p.agent.as_deref(),
                p.expected_agent_id.as_deref(),
                p.branch.as_deref(),
            )?;
            if lineage.is_none() && entry.agit_session.is_some() {
                eprintln!(
                    "agitd: session {} has legacy or unusable repository lineage; \
                     it will run but will not settle — start a new session after upgrading the hub",
                    p.session_id
                );
            }
            let (agent, branch) = match &lineage {
                Some(l) => (Some(l.slug()), Some(l.branch().to_string())),
                None => (None, None),
            };
            let now = chrono::Utc::now().to_rfc3339();
            let info = SessionInfo {
                interrupt_fenced: None,
                interrupted: None,
                paused: None,
                lease: None,
                publication: None,
                session_id: p.session_id.clone(),
                native_source: None,
                runtime_session_id: None,
                workspace_id: p.workspace_id.clone(),
                project_id: entry.project_id.clone(),
                runtime: entry.runtime.clone(),
                agent,
                branch,
                status: SessionStatus::Idle,
                last_seq: 0,
                gist: None,
                title: None,
                labels_withheld: None,
                // The monotonic bit is stamped by `prepare_spawn` from the slip above; it is
                // not inferred back from the current permission mode and not copied again here.
                // A resume that names Bypass starts unchecked, and that is recorded before launch.
                dangerous: p
                    .permission_mode
                    .is_some_and(crate::protocol::PermissionMode::is_dangerous),
                permission_mode,
                created_at: now.clone(),
                updated_at: now,
            };
            let spec = LaunchSpec {
                cwd,
                resume_from: Some(entry.thread_id.clone()),
                agit_session: lineage,
                // Native resume owns the current model; start receipts are immutable history.
                effort: None,
                model: None,
                dangerous: false,
                // Resume brings back the guard it ran under, unless it named another.
                permission_mode,
                attach_only: p.attach_only,
                // A shared project resumes held to the repository, as it was started.
                project_share: entry.project_share,
                memory_context: None,
            };
            let named_mode = p.permission_mode.is_some();
            let mut spawn = self.prepare_spawn(
                info,
                spec,
                danger,
                frames,
                p.prompt,
                MessageAttribution::from_caller(caller, p.by, None),
            )?;
            spawn.keep_recorded_mode = named_mode;
            return Ok(SessionOpening::launch(spawn, OpeningReply::Resume));
        }

        // **One** scan yields both the liveness bit and the launch coordinates. Asking
        // `local_sessions` for liveness and then letting `locate_local` scan again from scratch
        // puts both passes under the daemon's global mutex and opens the same Claude transcripts
        // for a gist twice. The internal locate needs no gist at all.
        if p.session_id.starts_with("local-") && p.session_id.len() == 70 {
            let row = crate::rc::runtime_catalog::Catalog::open()
                .and_then(|catalog| catalog.lookup(&p.session_id))
                .map_err(|error| {
                    super::catalog::known(&error, false)
                        .unwrap_or_else(|| source_sessions::unavailable(error))
                })?
                .ok_or_else(|| {
                    source_sessions::unavailable("conversation is no longer cataloged")
                })?;
            return self.prepare_source_resume(
                p,
                caller,
                frames,
                (&row.source_id, &row.native_session_id),
                None,
                authority,
            );
        }
        let mut local = self.locate_local(&p.workspace_id, &p.session_id)?;
        if let Some(project) = p.project_id.as_deref() {
            let root = self
                .mirror
                .project_path(&p.workspace_id, project)
                .ok_or_else(|| source_sessions::unavailable("requested project is not bound"))?;
            if !local.cwd.starts_with(&root) {
                return Err(RpcError::new(
                    ErrorCode::PathNotAllowed,
                    "conversation is outside the requested project",
                ));
            }
            local.project_id = Some(project.to_owned());
        }
        self.prepare_local_takeover(local, p, caller, frames)
    }

    fn align_resume_project(
        &mut self,
        session: &str,
        project: &str,
        caller: &crate::protocol::CallerClaim,
    ) -> Result<(), RpcError> {
        let Some(entry) = self.roster.get(session) else {
            return Err(source_sessions::unavailable(
                "conversation binding is not durable yet",
            ));
        };
        require_same_workspace(caller, session, &entry.workspace_id)?;
        if entry.project_id.as_deref() == Some(project) {
            return Ok(());
        }
        let old_root = entry
            .project_id
            .as_deref()
            .and_then(|id| self.mirror.project_path(&entry.workspace_id, id));
        let new_root = self.mirror.project_path(&entry.workspace_id, project);
        let within_project = new_root.as_ref().is_some_and(|root| {
            std::fs::canonicalize(&entry.cwd).is_ok_and(|cwd| cwd.starts_with(root))
        });
        if !caller.is_owner() || old_root.is_none() || old_root != new_root || !within_project {
            return Err(RpcError::new(
                ErrorCode::PathNotAllowed,
                "conversation belongs to a different project",
            ));
        }
        let previous = self.roster.clone();
        self.roster
            .sessions
            .get_mut(session)
            .expect("binding was checked")
            .project_id = Some(project.to_owned());
        if let Err(error) = self.roster.save() {
            self.roster = previous;
            return Err(RpcError::new(ErrorCode::Internal, error.to_string()));
        }
        if let Some(live) = self.sessions.get_mut(session) {
            live.info.project_id = Some(project.to_owned());
        }
        Ok(())
    }

    /// Take over a session on this machine that was **opened in a terminal** — the half
    /// `session.resume` takes when it finds no logical identity.
    ///
    /// This sits apart from `resume_session` for exactly one reason: **so a unit test can really
    /// walk the owner-only gate on this path.** `locate_local` needs a real transcript under a
    /// bound folder and the takeover goes on to launch a harness, so the whole takeover path is
    /// out of a unit test's reach — and it is the scene of the "a transcript that ran without checks
    /// gets minted into a clean identity" hole. Once the test is swapped for "ask this row" — a
    /// logical id fresh out of `mint_session_id` is forever clean to the ledger — an operator
    /// picks up everything that unchecked run read into its context; with this path unreachable,
    /// that edit turns no test red. The looser phrasing cannot leave the `roster` module (see
    /// [`Roster::transcript_ever_dangerous`](crate::rc::roster::Roster::transcript_ever_dangerous)),
    /// and the test itself comes from [`danger`](super::danger).
    pub(super) fn prepare_local_takeover(
        &mut self,
        local: LocatedLocal,
        p: SessionResume,
        caller: &crate::protocol::CallerClaim,
        frames: &mpsc::Sender<Frame>,
    ) -> Result<SessionOpening, RpcError> {
        if let Some(error) = self.release_failed_refusal(&p.session_id) {
            return Err(error);
        }
        // An active transcript may be controlled only through its existing native writer.
        if local.likely_active
            && !shared_claude_available(&local.runtime, &p.session_id, &local.cwd, caller)
        {
            return Err(self.with_lease(
                active_writer_error(&local.runtime, &p.session_id, &local.cwd, caller),
                &p.session_id,
            ));
        }

        // Find which project this session belongs to — the cwd must land inside the allowlist,
        // or a takeover amounts to bypassing that allowlist to start an agent in an arbitrary
        // directory.
        let LocatedLocal {
            title,
            gist,
            runtime,
            cwd,
            project_id,
            likely_active: _,
        } = local;
        require_active_runtime(&runtime, &p.session_id)?;
        let roots = self.roots_for(caller);
        let cwd = policy::require_within(&cwd, &roots).map_err(|e| {
            RpcError::new(ErrorCode::PathNotAllowed, e.to_string()).with_hint(
                "that session's working directory is outside this workspace's bound folders",
            )
        })?;
        attach_only_refusal(p.attach_only, &runtime, &p.session_id, &cwd)?;

        // Taking over a session opened in a terminal: if it was ever registered, reuse that
        // logical id — one conversation has one identity, or the web grows two rows pointing at
        // the same transcript.
        // **Check who it belongs to before reusing the old identity.**
        //
        // **The workspace is part of the `logical_for_thread` test**, and that cell exists for
        // exactly this. The same directory can be bound once by each of two workspaces (the
        // comment on `watch_stream_id` is written for the same thing): A has session `agit-X`
        // (thread `t1`, cwd `/srv/app`), and B binds `/srv/app` too. Looking up by
        // `(runtime, thread_id)` alone lets B's operator send `session.resume(t1)` and run that
        // session under B, and `SessionNote::Bound` then **rewrites to B** the workspace on the
        // `agit-X` row in the roster. A's members get "it belongs to another workspace" for
        // their own conversation from then on, while B's viewers receive its events and lineage.
        //
        // (The danger bit does not follow this test: that question is "did this transcript ever
        // run without checks", and the answer must not change because a different workspace is
        // asking. See `authorize_thread_takeover` below.)
        //
        // If it belongs elsewhere, treat it as having no old identity: mint a new one and let
        // the two sides go their separate ways.
        let logical = self
            .roster
            .logical_for_thread(&runtime, &p.session_id, &p.workspace_id)
            .unwrap_or_else(crate::domain::meta::mint_session_id);
        // Local-owner capture resolves the exact native claim before launch; delegated
        // controllers retain negotiated lineage and cannot select a different local claim.
        let prior = self.roster.get(&logical).cloned();
        // A roster row that already names a repository is this conversation's
        // first local identity claim. It wins over current wire params. In
        // particular, a legacy slug-only row cannot silently adopt the ID now
        // occupying that name. A clean row with neither field may accept the
        // first complete, negotiated identity (the checkout pin still gates it).
        let agit_session = match &prior {
            Some(entry) => resume_lineage(
                self.settlement_feature(),
                entry,
                p.agent.as_deref(),
                p.expected_agent_id.as_deref(),
                p.branch.as_deref(),
            )?,
            None => lineage_from_params(
                self.settlement_feature(),
                p.agent.as_deref(),
                p.expected_agent_id.as_deref(),
                p.branch.as_deref(),
            )?,
        };

        // **Has this session ever been dangerous.**
        //
        // The `logical_for_thread` call above just proved the roster may already hold it — that
        // record carries the monotonic `ever_dangerous` and the permission mode it last really
        // ran under. Writing `dangerous: false` / `Default` unconditionally here means: a session
        // an owner started with bypass comes back wearing a "clean" identity as soon as it is
        // resumed once more by **harness thread id**, and `SessionNote::Bound` then writes that
        // "clean" into the roster, washing the monotonic bit out **on disk**.
        //
        // One conversation has one identity, and one history.
        // The test lives in one place: `Roster::transcript_ever_dangerous`, taken from `danger`.
        //
        // Spelling the question out again here (`history_lost || prior.ever_dangerous`) is not
        // the same thing as the narrowed definition — the two answers are opposite when the
        // ledger was lost but this row **is written down again after that loss**. One question
        // with two definitions has a wrong one sooner or later.
        //
        // So this shares one judgement with `session.watch` and with the resume-by-logical-id
        // half above: besides reading the monotonic bit by logical identity, it treats as
        // dangerous the unknown thread of "an ownerless session on the same
        // `(runtime, workspace)` or the same directory that started dangerous and crashed before
        // `Bound`" — the ledger does not know that session's thread id, and the unrecognized id
        // in front of it may be exactly that one.
        let danger = danger::authorize(
            &self.roster,
            &runtime,
            &p.session_id,
            &p.workspace_id,
            &cwd.to_string_lossy(),
        );
        let inherited_mode = prior
            .as_ref()
            .and_then(roster::Entry::restart_permission_mode)
            .unwrap_or(crate::protocol::PermissionMode::Default);
        let inherited_mode =
            resume_mode(caller, &runtime, p.permission_mode, Some(inherited_mode))?
                .unwrap_or(inherited_mode);
        if p.permission_mode.is_some()
            && prior
                .as_ref()
                .is_some_and(|entry| !entry.guard_attempts.is_empty())
        {
            return Err(plan_restart_pending());
        }

        let now = chrono::Utc::now().to_rfc3339();
        let info = SessionInfo {
            interrupt_fenced: None,
            interrupted: None,
            paused: None,
            lease: None,
            publication: None,
            session_id: logical,
            native_source: None,
            runtime_session_id: None,
            workspace_id: p.workspace_id.clone(),
            project_id,
            runtime: runtime.clone(),
            agent: agit_session.as_ref().map(|l| l.slug()),
            branch: agit_session.as_ref().map(|l| l.branch().to_string()),
            status: SessionStatus::Idle,
            last_seq: 0,
            gist,
            title,
            labels_withheld: None,
            // The judged bit is stamped by `prepare_spawn` — copying it here is one more place
            // that has to be right. A takeover that names Bypass starts unchecked, and that is
            // recorded before launch.
            dangerous: p
                .permission_mode
                .is_some_and(crate::protocol::PermissionMode::is_dangerous),
            permission_mode: Some(inherited_mode),
            created_at: now.clone(),
            updated_at: now,
        };
        let spec = LaunchSpec {
            cwd,
            // This line is "keep talking where it left off": hand the harness back its own id.
            resume_from: Some(p.session_id.clone()),
            agit_session,
            effort: None,
            model: None,
            dangerous: false,
            // It runs in the permission mode it last ran in. `None` (= Default) here means a
            // session deliberately confined to `plan` silently takes write access back on one
            // takeover.
            permission_mode: Some(inherited_mode),
            attach_only: p.attach_only,
            // A conversation registered as a shared project stays one when taken over.
            project_share: prior.as_ref().is_some_and(|entry| entry.project_share),
            memory_context: None,
        };
        let named_mode = p.permission_mode.is_some();
        let mut spawn = self.prepare_spawn(
            info,
            spec,
            danger,
            frames,
            p.prompt,
            MessageAttribution::from_caller(caller, p.by, None),
        )?;
        spawn.keep_recorded_mode = named_mode;
        Ok(SessionOpening::launch(spawn, OpeningReply::Resume))
    }

    /// Local session → (runtime, cwd, project_id).
    pub(super) fn locate_local(
        &self,
        workspace_id: &str,
        runtime_session_id: &str,
    ) -> Result<LocatedLocal, RpcError> {
        locate_local_with(&self.mirror, workspace_id, runtime_session_id, || {
            self.local_sessions(workspace_id, LocalSessionScan::Locate)
        })
    }

    /// The roots a native message's source conversation is looked up under: the caller's.
    pub(super) fn inbox_roots(&self, frame: &Frame) -> Result<policy::CanonicalRoots, RpcError> {
        Ok(self.roots_for(&caller_scope(frame)?))
    }

    pub(super) fn prepare_native_inbox(
        &self,
        frame: &Frame,
        local: Option<LocalSession>,
    ) -> Result<crate::rc::native_inbox::Prepared, RpcError> {
        self.prepare_inbox_target(frame, local, None)
    }

    pub(super) fn prepare_inbox_target(
        &self,
        frame: &Frame,
        local: Option<LocalSession>,
        enrolled: Option<super::source_watch::SourceWatch>,
    ) -> Result<crate::rc::native_inbox::Prepared, RpcError> {
        let caller = caller_scope(frame)?;
        require_role(&caller, method::SESSION_ENQUEUE)?;
        let mut request: crate::rc::native_inbox::Request = frame.params_as()?;
        request
            .validate_message()
            .map_err(|error| RpcError::new(ErrorCode::MalformedFrame, error.to_string()))?;
        frame.authority.check()?;
        let (cwd, transcript, native, source) = if let Some(watch) = enrolled {
            use super::source_sessions::unavailable;
            if watch.context.source.session_ref(&watch.native_id) != request.session_id {
                return Err(unavailable("native inbox reference changed"));
            }
            for (field, expected) in [
                (
                    "source_id",
                    serde_json::json!(watch.context.source.source_id),
                ),
                (
                    "source_generation",
                    serde_json::json!(watch.context.source.generation),
                ),
                ("native_session_id", serde_json::json!(watch.native_id)),
                ("expected_cwd", serde_json::json!(watch.cwd)),
            ] {
                if frame
                    .params
                    .as_ref()
                    .and_then(|params| params.get(field))
                    .is_some_and(|value| value != &expected)
                {
                    return Err(unavailable("native inbox coordinates changed"));
                }
            }
            watch
                .validate(&self.roots_for(&caller))
                .map_err(unavailable)?;
            watch
                .context
                .locate(&watch.native_id, &self.roots_for(&caller))
                .map_err(unavailable)?;
            let native = watch.context.source.native().map_err(unavailable)?;
            request.session_id = watch.native_id;
            (
                watch.cwd,
                watch.path,
                crate::rc::native_inbox::Native::Codex(native.executable().to_path_buf()),
                Some(watch.context),
            )
        } else {
            request
                .validate()
                .map_err(|error| RpcError::new(ErrorCode::MalformedFrame, error.to_string()))?;
            let local = local
                .filter(|local| local.runtime_session_id == request.session_id)
                .ok_or_else(|| {
                    RpcError::new(ErrorCode::SessionNotFound, "native session is unavailable")
                })?;
            // A Claude Code session receives messages only through the process that runs it.
            let claude = match local.runtime.as_str() {
                "codex" => None,
                "claude-code" => Some(
                    crate::rc::claude_inbox::discover(&request.session_id).ok_or_else(|| {
                        RpcError::new(
                            ErrorCode::RuntimeUnavailable,
                            "this Claude Code session is not running in a process that accepts messages",
                        )
                        .with_hint("open the session in Claude Code on this machine, then send again")
                    })?,
                ),
                _ => {
                    return Err(RpcError::new(
                        ErrorCode::RuntimeUnavailable,
                        "this runtime does not offer a native inbox",
                    ));
                }
            };
            let roots = self.roots_for(&caller);
            let cwd = policy::require_within(Path::new(&local.cwd), &roots)
                .map_err(|error| RpcError::new(ErrorCode::PathNotAllowed, error.to_string()))?;
            // The message drives the process where it runs, which must lie inside the workspace too.
            if let Some(process) = claude.as_ref().and_then(|live| live.cwd()) {
                policy::require_within(process, &roots)
                    .map_err(|error| RpcError::new(ErrorCode::PathNotAllowed, error.to_string()))?;
            }
            // The transcript the live process writes; another copy of the session can differ.
            let transcript = match &claude {
                Some(live) => {
                    crate::rc::claude_inbox::live_transcript(live, &cwd).map_err(|error| {
                        RpcError::new(ErrorCode::RuntimeUnavailable, error.to_string())
                    })?
                }
                None => crate::adapter::get(&local.runtime)
                    .ok()
                    .and_then(|adapter| adapter.resolve(&request.session_id, Some(&cwd)))
                    .ok_or_else(|| {
                        RpcError::new(
                            ErrorCode::SessionNotFound,
                            "cannot locate this session's transcript",
                        )
                    })?,
            };
            let internal =
                |error: anyhow::Error| RpcError::new(ErrorCode::Internal, error.to_string());
            let native = match claude {
                Some(live) => {
                    crate::rc::native_inbox::Native::Claude(crate::rc::native_inbox::ClaudeTarget {
                        live,
                        registry: crate::adapter::claude_code::sessions_dir().map_err(internal)?,
                        queue: crate::rc::claude_inbox::Queue::path_for(&request.session_id)
                            .map_err(internal)?,
                    })
                }
                None => crate::rc::native_inbox::Native::Codex(
                    crate::rc::runtime_sources::default_codex_program()
                        .and_then(|path| path.canonicalize().ok())
                        .ok_or_else(|| {
                            RpcError::new(ErrorCode::RuntimeUnavailable, "Codex CLI is unavailable")
                        })?,
                ),
            };
            (cwd, transcript, native, None)
        };
        let receipts = crate::rc::rc_dir()
            .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?
            .join("native-inbox");
        Ok(crate::rc::native_inbox::Prepared {
            source,
            authority: frame.authority.clone(),
            confinement: None,
            request,
            transcript,
            cwd,
            native,
            receipts,
            hub: self.opts.hub.clone(),
            account: caller
                .account_id
                .as_ref()
                .filter(|value| !value.is_empty())
                .map(|value| {
                    if value.starts_with("local:") && caller.is_owner() {
                        "local-owner".to_owned()
                    } else {
                        value.clone()
                    }
                })
                .ok_or_else(|| {
                    RpcError::new(
                        ErrorCode::Unauthenticated,
                        "native messages require an authenticated account",
                    )
                })?,
            username: caller.username.filter(|value| !value.is_empty()),
        })
    }

    pub(super) fn prepare_start_session(
        &mut self,
        p: SessionStart,
        caller: &crate::protocol::CallerClaim,
        frames: &mpsc::Sender<Frame>,
        authority: &crate::rc::authority::Guard,
    ) -> Result<SessionOpening, RpcError> {
        // A shared project is started for a group member, never for the owner, and only in Claude
        // Code.
        let project_share = crate::rc::project_share::origin(p.origin.as_deref())?;
        if let Some(effort) = &p.effort
            && (!matches!(p.runtime.as_str(), "codex" | "claude-code")
                || effort.is_empty()
                || effort.len() > 64
                || !effort
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
        {
            return Err(RpcError::new(
                ErrorCode::MalformedFrame,
                "unsupported launch effort",
            ));
        }
        if project_share && caller.is_owner() {
            return Err(crate::rc::project_share::refused(
                "a shared project's session is started for someone else, not the owner; nothing was started",
                "share_owner",
            ));
        }
        if project_share && p.runtime != "claude-code" {
            return Err(crate::rc::project_share::refused(
                "a shared project runs only in Claude Code; nothing was started",
                "share_runtime_unsupported",
            ));
        }
        let start_id =
            negotiated_start_id(self.start_idempotency_feature(), p.start_id.as_deref())?;
        if let Some(id) = &p.session_id {
            if !self.opts.local_owner
                || !caller.is_owner()
                || caller.workspace_id != crate::rc::endpoint::WORKSPACE
                || p.workspace_id != caller.workspace_id
                || start_id.is_none()
                || !crate::domain::meta::is_bare_id(id)
            {
                return Err(RpcError::new(
                    ErrorCode::MalformedFrame,
                    "a reserved session_id requires a keyed local owner launch and a canonical logical ID",
                ));
            }
            if self.roster.history_lost || self.roster.start_history_lost {
                return Err(lost_start_history_error());
            }
            if !self
                .roster
                .starts
                .contains_key(start_id.as_deref().unwrap_or_default())
                && (self.roster.contains_logical_id(id)
                    || self.sessions.contains_key(id)
                    || self.opening_sessions.contains_key(id)
                    || self.archive_recovering.contains_key(id))
            {
                return Err(conflicting_start_error());
            }
        }
        let mut p = p;
        if self.opts.local_owner
            && p.agent.is_none()
            && p.expected_agent_id.is_none()
            && p.branch.is_none()
        {
            let project = self
                .mirror
                .project_path(&p.workspace_id, &p.project_id)
                .ok_or_else(|| RpcError::new(ErrorCode::PathNotAllowed, "project is not bound"))?;
            authority.check_project(&p.project_id, &project)?;
            let repository =
                crate::rc::local_repository::ensure_repository(&p.project_id, &project)
                    .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
            let branch = format!("desktop-{}", start_id.as_deref().unwrap_or_default());
            // Its uploads are judged by this project's own destination.
            (|| -> crate::Result<()> {
                let repo =
                    crate::rc::local_repository::require(&crate::rc::lineage::AgitSession::new(
                        &repository.slug,
                        &repository.agent_id,
                        "main",
                    )?)?;
                crate::rc::local_repository::note_session_project(&repo, &branch, &p.project_id)
            })()
            .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
            p.agent = Some(repository.slug);
            p.expected_agent_id = Some(repository.agent_id);
            p.branch = Some(branch);
        }
        let mode = p
            .permission_mode
            .unwrap_or(crate::protocol::PermissionMode::Default);
        // Naming a mode is changing a setting, judged as a switch from the mode a start without one
        // runs in: the machine's own default. Without one, a colleague's session starts in that
        // default as the owner's does.
        if !authority.permits_personal_rc_start(&p, caller) {
            require_owner_to_loosen(
                Some(caller),
                mode,
                Some(crate::protocol::PermissionMode::Default),
            )?;
        }
        let agit_session = lineage_from_params(
            self.settlement_feature(),
            p.agent.as_deref(),
            p.expected_agent_id.as_deref(),
            p.branch.as_deref(),
        )?;

        // A durable result or ambiguous Pending intent wins over environmental
        // drift. The project may have been unbound, moved, or lost its runtime
        // after the original launch; a retry is not a new launch and must
        // return the same result (or the same explicit recovery error), not
        // rediscover a different cwd/lineage first.
        if let Some(start_id) = start_id.as_deref()
            && let Some(intent) = self.roster.starts.get(start_id).cloned()
        {
            let retry_spec = roster::StartSpec {
                session_id: p.session_id.clone(),
                effort: p.effort.clone(),
                model: p.model.clone(),
                workspace_id: p.workspace_id.clone(),
                project_id: p.project_id.clone(),
                runtime: p.runtime.clone(),
                cwd: intent.spec.cwd.clone(),
                agit_session: agit_session.as_ref().map(ToString::to_string),
                expected_agent_id: agit_session
                    .as_ref()
                    .map(|lineage| lineage.agent_id().to_string()),
                prompt: p.prompt.clone(),
                by: p.by.clone(),
                permission_mode: mode,
                project_share,
            };
            if !retry_spec.same_launch_as(&intent.spec) {
                return Err(conflicting_start_error());
            }
            match intent.state {
                roster::StartState::Completed { result } => {
                    return serde_json::to_value(result)
                        .map(SessionOpening::Ready)
                        .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()));
                }
                roster::StartState::Pending { session }
                    if self.sessions.contains_key(&session.session_id) =>
                {
                    let result = SessionStartResult {
                        start_id: Some(start_id.to_string()),
                        session,
                    };
                    self.persist_completed_start(start_id, result.clone())?;
                    return serde_json::to_value(result)
                        .map(SessionOpening::Ready)
                        .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()));
                }
                roster::StartState::Pending { session } => {
                    let in_flight = self.opening_sessions.contains_key(&session.session_id);
                    return Err(pending_start_error(
                        start_id,
                        &session.session_id,
                        in_flight,
                    ));
                }
            }
        }
        if start_id.is_some() && self.roster.start_history_lost {
            return Err(lost_start_history_error());
        }
        // Re-check locally: the hub said this workspace is ours, but the hub is
        // a relay, not an authority.
        if !self.mirror.has_workspace(&p.workspace_id) {
            return Err(RpcError::new(
                ErrorCode::WorkspaceNotFound,
                format!("workspace {} is not bound on this machine", p.workspace_id),
            )
            .with_hint(
                "bind it from the web, or run `agit rc status` to see what this machine has",
            ));
        }
        let cwd = self
            .mirror
            .project_path(&p.workspace_id, &p.project_id)
            .ok_or_else(|| {
                RpcError::new(
                    ErrorCode::PathNotAllowed,
                    "that project is not bound in this workspace",
                )
            })?;
        let roots = self.roots_for(caller);
        let cwd = policy::require_within(&cwd, &roots)
            .map_err(|e| RpcError::new(ErrorCode::PathNotAllowed, e.to_string()))?;
        // The daemon mutex keeps the checked binding and the prepared launch path consistent.
        authority.check_project(&p.project_id, &cwd)?;

        let session_id = p
            .session_id
            .clone()
            .unwrap_or_else(crate::domain::meta::mint_session_id);
        // Judge that this runtime can really express it too. Launching with a mode it cannot
        // express gives the user a session that believes it is in `plan` and writes whatever it
        // likes.
        require_mode_supported(&p.runtime, mode)?;
        let now = chrono::Utc::now().to_rfc3339();
        let info = SessionInfo {
            interrupt_fenced: None,
            interrupted: None,
            paused: None,
            lease: None,
            publication: None,
            session_id: session_id.clone(),
            native_source: if p.runtime == "codex" {
                crate::rc::runtime_sources::Registry::open()
                    .and_then(|registry| registry.default_for_launch())
                    .map_err(source_sessions::unavailable)?
            } else {
                None
            },
            runtime_session_id: None,
            workspace_id: p.workspace_id.clone(),
            project_id: Some(p.project_id.clone()),
            runtime: p.runtime.clone(),
            agent: agit_session.as_ref().map(|l| l.slug()),
            branch: agit_session.as_ref().map(|l| l.branch().to_string()),
            status: SessionStatus::Idle,
            last_seq: 0,
            gist: None,
            title: None,
            labels_withheld: None,
            dangerous: mode.is_dangerous(),
            permission_mode: Some(mode),
            created_at: now.clone(),
            updated_at: now,
        };

        let spec = LaunchSpec {
            cwd: cwd.clone(),
            resume_from: None,
            agit_session: agit_session.clone(),
            effort: p.effort.clone(),
            model: p.model.clone(),
            dangerous: mode.is_dangerous(),
            permission_mode: Some(mode),
            attach_only: false,
            project_share,
            memory_context: None,
        };

        let Some(start_id) = start_id else {
            // Rolling compatibility: an old hub on an unnegotiated socket may
            // still launch exactly as before. It cannot send or receive keyed
            // semantics until the feature is explicitly ACKed.
            let spawn = self.prepare_spawn(
                info,
                spec,
                danger::TranscriptDanger::fresh_transcript(),
                frames,
                p.prompt,
                MessageAttribution::from_caller(caller, p.by, None),
            )?;
            return Ok(SessionOpening::launch(spawn, OpeningReply::Start(None)));
        };

        let start_spec = roster::StartSpec {
            session_id: p.session_id.clone(),
            effort: p.effort.clone(),
            model: p.model.clone(),
            workspace_id: p.workspace_id.clone(),
            project_id: p.project_id.clone(),
            runtime: p.runtime.clone(),
            cwd: cwd.to_string_lossy().into_owned(),
            agit_session: agit_session.as_ref().map(ToString::to_string),
            expected_agent_id: agit_session
                .as_ref()
                .map(|lineage| lineage.agent_id().to_string()),
            prompt: p.prompt.clone(),
            by: p.by.clone(),
            permission_mode: mode,
            project_share,
        };

        match self.roster.claim_start(&start_id, start_spec, info.clone()) {
            roster::StartClaim::Completed(result) => {
                return serde_json::to_value(result)
                    .map(SessionOpening::Ready)
                    .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()));
            }
            roster::StartClaim::Pending(session) => {
                // The daemon stayed alive and still owns the exact logical
                // session: the launch succeeded but persisting Completed did
                // not. Finish that write and replay; never launch again.
                if self.sessions.contains_key(&session.session_id) {
                    let result = SessionStartResult {
                        start_id: Some(start_id.clone()),
                        session,
                    };
                    self.persist_completed_start(&start_id, result.clone())?;
                    return serde_json::to_value(result)
                        .map(SessionOpening::Ready)
                        .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()));
                }
                let in_flight = self.opening_sessions.contains_key(&session.session_id);
                return Err(pending_start_error(
                    &start_id,
                    &session.session_id,
                    in_flight,
                ));
            }
            roster::StartClaim::Conflict => return Err(conflicting_start_error()),
            roster::StartClaim::HistoryLost => return Err(lost_start_history_error()),
            roster::StartClaim::Reserved => {}
        }

        if let Err(error) = self.roster.save() {
            self.roster.forget_start(&start_id);
            return Err(RpcError::new(
                ErrorCode::Internal,
                format!("could not durably reserve session.start before launch: {error:#}"),
            )
            .with_hint("nothing was launched; retry in a moment with the same start_id"));
        }

        let spawn = self
            .prepare_spawn(
                info,
                spec,
                danger::TranscriptDanger::fresh_transcript(),
                frames,
                p.prompt,
                MessageAttribution::from_caller(caller, p.by, None),
            )
            .map_err(|failure| self.failed_start(&start_id, failure))?;
        Ok(SessionOpening::launch(
            spawn,
            OpeningReply::Start(Some(start_id)),
        ))
    }

    pub(super) fn persist_completed_start(
        &mut self,
        start_id: &str,
        result: SessionStartResult,
    ) -> Result<(), RpcError> {
        let before = self.roster.starts.get(start_id).cloned();
        self.roster
            .complete_start(start_id, result)
            .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?;
        if let Err(error) = self.roster.save() {
            match before {
                Some(intent) => {
                    self.roster.starts.insert(start_id.to_string(), intent);
                }
                None => {
                    self.roster.starts.remove(start_id);
                }
            }
            return Err(RpcError::new(
                ErrorCode::SessionBusy,
                format!("the session launched but its idempotent result is not durable: {error:#}"),
            )
            .with_hint(format!(
                "retry the same start_id {start_id}; the daemon will not launch a second process"
            )));
        }
        Ok(())
    }

    /// Launch a session and register it. `spec.resume_from` is the only difference between
    /// `start_session` (create) and `resume_session` (take over one already on this machine), so
    /// they share this tail.
    ///
    /// `danger` is the verdict on that transcript and comes only from [`danger`](super::danger):
    /// this shared tail is the **only** place that stamps `SessionInfo.dangerous`, so "judged"
    /// and "the bit reported out" can never come apart — with each path copying into
    /// `SessionInfo` itself, the resume-by-logical-id path copies the value on its own row, and
    /// the same transcript turns clean when a different workspace asks.
    ///
    /// Failure comes back as [`SpawnFailure`]: keyed `session.start` needs `reached_launch` to
    /// tell "provably nothing happened" apart from "a native process may already be running".
    pub(super) fn prepare_spawn(
        &mut self,
        mut info: SessionInfo,
        mut spec: LaunchSpec,
        danger: danger::TranscriptDanger,
        frames: &mpsc::Sender<Frame>,
        prompt: Option<String>,
        attribution: MessageAttribution,
    ) -> Result<PreparedSpawn, SpawnFailure> {
        // **Resuming a transcript requires having judged it and having judged whoever asks for
        // it.**
        //
        // Two slips do not pass this check: `TranscriptDanger::fresh_transcript()` ("this run
        // continues no existing transcript", true only of a freshly started conversation) and
        // the one `danger::judge()` produces (for read-only following; it judges no caller).
        // Either of them together with `--resume` means someone added a resume path and missed
        // one of the steps — letting it through loads context that may have run unchecked into a
        // session reported as clean, and from then on every `turn.start` / `turn.steer` /
        // `approval.decide` passes the `Need::Drive` gate. Better this launch fails.
        if spec.resume_from.is_some() && !danger.cleared_a_transcript() {
            return Err(SpawnFailure::before_launch(RpcError::new(
                ErrorCode::Internal,
                "this launch resumes a harness transcript that was never cleared for this caller",
            )));
        }
        self.require_launch_slot(&info, &spec)?;
        danger::stamp(&mut info, danger);
        if self.opts.local_owner
            && spec.resume_from.is_none()
            && let Some(lineage) = &mut spec.agit_session
        {
            crate::rc::local_repository::require(lineage).map_err(|error| {
                SpawnFailure::before_launch(RpcError::new(
                    ErrorCode::PathNotAllowed,
                    error.to_string(),
                ))
            })?;
            lineage.capture = Some(crate::rc::capture::RepositoryKind::DeviceLocal {
                agent_id: lineage.agent_id().into(),
            });
        }
        let session_id = info.session_id.clone();
        // Capture only ambiguity inherited by this new harness generation.
        // A same-generation turn can arm another token after spawn; Ready must
        // never clear that newer attempt merely because its event was delayed.
        let restart_guard_attempts: std::collections::BTreeSet<String> = self
            .roster
            .sessions
            .get(&session_id)
            .map(|entry| entry.guard_attempts.keys().cloned().collect())
            .unwrap_or_default();
        let restart_guard_mode =
            (!restart_guard_attempts.is_empty()).then(|| spec.effective_mode());
        if restart_guard_mode.is_some_and(|mode| mode != crate::protocol::PermissionMode::Plan) {
            return Err(SpawnFailure::before_launch(RpcError::new(
                ErrorCode::Internal,
                "a session with unresolved turn guards was not prepared for a Plan restart",
            )));
        }
        // A session starting in a dangerous mode **persists the monotonic danger bit before the
        // harness gets anything** — the same invariant as `arm_danger_before_loosening`, guarding
        // here the "dangerous from birth" path (start-at-bypass, and takeover under history_lost
        // or a poisoned state).
        //
        // Writing the durable record only in `SessionNote::Bound` is too late: for claude that is
        // an async stretch after launch, for codex not until native Ready, and a `save()` failure
        // there is only an eprintln. If agitd crashes inside that window, the disk holds no trace
        // that this session ran without checks — whoever then takes it over by harness thread id
        // finds nothing through `logical_for_thread` and mints a clean `ever_dangerous == false`
        // identity that any operator can drive, picking up everything that unchecked run read
        // into its context.
        //
        // The thread id may not exist yet (codex waits for Ready), so an empty string holds the
        // danger bit's place; when `Bound` arrives, `record` fills in the real id and keeps the
        // monotonic bit. A failed launch **does not delete this row** either: the launch may
        // already have crossed the OS spawn boundary (the same treatment keyed start gives
        // Pending), and deleting it bets that process never existed.
        //
        // The session also goes into `unconfirmed_dangerous_bindings`, persisted in the **same
        // save**. An empty thread covers only the "the native id is not born yet" half; the other
        // half is that the id **changes** — claude's slow-path resume swaps in a new id at
        // `system/init` and the transcript file follows, while the ledger still holds the old
        // one. `Roster::dangerous_start_unaccounted` collects both halves, folding takeover and
        // following of an unknown thread on this ground into owner-only until `Bound` really
        // persists.
        if info.dangerous {
            let inserted = self.roster.get(&session_id).is_none();
            if inserted {
                self.roster
                    .record(
                        &session_id,
                        roster::Entry {
                            native_source: info.native_source.clone(),
                            runtime: info.runtime.clone(),
                            thread_id: spec.resume_from.clone().unwrap_or_default(),
                            cwd: spec.cwd.to_string_lossy().into_owned(),
                            workspace_id: info.workspace_id.clone(),
                            project_id: info.project_id.clone(),
                            agit_session: spec.agit_session.as_ref().map(ToString::to_string),
                            expected_agent_id: spec
                                .agit_session
                                .as_ref()
                                .map(|lineage| lineage.agent_id().to_string()),
                            permission_mode: info.permission_mode,
                            guard_attempts: Default::default(),
                            prior_threads: vec![],
                            ever_dangerous: true,
                            project_share: false,
                        },
                    )
                    .map_err(|error| {
                        SpawnFailure::before_launch(RpcError::new(
                            ErrorCode::Internal,
                            error.to_string(),
                        ))
                    })?;
            }
            // This row is **already** in the ledger (the resume-by-logical-id path lands here):
            // merge the judged bit into it, persisted before launch just the same.
            //
            // Without this step the row in the ledger and the session in front of it say two
            // different things — `ever_dangerous` is false while `info.dangerous` is true (that
            // bit is judged from the transcript: a sibling row for the same transcript in
            // another workspace was poisoned). The consequence is not "the display disagrees":
            // `arm_danger_before_loosening` uses this row to judge whether this mode switch is
            // what **newly** turned it dangerous, and answering "yes" means that once the switch
            // is proven not to have run, `disarm_danger` turns it back to false — washing a
            // transcript that really did run unchecked into a clean one. The monotonic bit only
            // goes false → true.
            let upgraded = !inserted
                && self
                    .roster
                    .sessions
                    .get_mut(&session_id)
                    .is_some_and(|entry| !std::mem::replace(&mut entry.ever_dangerous, true));
            let armed = self.roster.arm_unconfirmed_binding(&session_id);
            if (inserted || upgraded || armed)
                && let Err(error) = self.roster.save()
            {
                // No launch if it cannot be persisted. Better this start fails than releasing
                // a session that "runs without checks and leaves no record on disk" — one crash
                // brings it back with a clean identity. Each of the three flags records what
                // this pass actually changed, which is what makes the rollback complete.
                if inserted {
                    self.roster.sessions.remove(&session_id);
                }
                if upgraded && let Some(entry) = self.roster.sessions.get_mut(&session_id) {
                    entry.ever_dangerous = false;
                }
                if armed {
                    self.roster.confirm_binding(&session_id);
                }
                return Err(SpawnFailure::before_launch(
                    RpcError::new(
                        ErrorCode::Internal,
                        format!(
                            "could not durably record that this session starts without permission checks: {error:#}"
                        ),
                    )
                    .with_hint("nothing was launched; check that ~/.agit/rc is writable and retry"),
                ));
            }
        }
        self.session_generation += 1;
        let generation = self.session_generation;
        self.opening_sessions.insert(
            session_id,
            LaunchReservation {
                generation,
                runtime: info.runtime.clone(),
                native_source: info.native_source.clone(),
                native_id: spec.resume_from.clone(),
            },
        );
        let confinement = self.confinement_for(&info.workspace_id);
        Ok(PreparedSpawn {
            hub: self.opts.hub.clone(),
            capture_project: self
                .opts
                .local_owner
                .then(|| {
                    info.project_id.as_ref().and_then(|id| {
                        self.mirror
                            .project_path(&info.workspace_id, id)
                            .map(|path| (id.clone(), path))
                    })
                })
                .flatten(),
            prior_entry: self.roster.get(&info.session_id).cloned(),
            prior_capture: self.roster.captures.get(&info.session_id).cloned(),
            incarnation: self.identity.instance_id.clone(),
            authority: Default::default(),
            epoch: self.settlement.borrow().epoch,
            #[cfg(test)]
            launch_pause: None,
            info,
            spec,
            generation,
            restart_guard_attempts,
            restart_guard_mode,
            frames: frames.clone(),
            notes: self.notes.clone(),
            confinement,
            settlement: self.settlement.subscribe(),
            local_owner: self.opts.local_owner,
            prompt,
            attribution,
            capture_degraded: false,
            keep_recorded_mode: false,
        })
    }
}

/// The mode a resume launches in: the one it names, judged as a switch from `inherited`, the mode
/// it would otherwise run in; otherwise `inherited`. A non-owner naming a looser mode is refused and
/// nothing launches. Continuing in the mode the owner last chose changes nothing, so a colleague's
/// resume of a conversation the owner left in Bypass continues in Bypass (#341).
fn resume_mode(
    caller: &crate::protocol::CallerClaim,
    runtime: &str,
    named: Option<crate::protocol::PermissionMode>,
    inherited: Option<crate::protocol::PermissionMode>,
) -> Result<Option<crate::protocol::PermissionMode>, RpcError> {
    let Some(mode) = named else {
        return Ok(inherited);
    };
    require_owner_to_loosen(
        Some(caller),
        mode,
        Some(inherited.unwrap_or(crate::protocol::PermissionMode::Default)),
    )?;
    require_mode_supported(runtime, mode)?;
    Ok(Some(mode))
}

/// A conversation whose last permission change is unconfirmed comes back in Plan until its new
/// process confirms the mode (`Entry::restart_permission_mode`); it cannot launch in another.
fn plan_restart_pending() -> RpcError {
    RpcError::new(
        ErrorCode::SessionBusy,
        "this conversation comes back in Plan until its last permission change is confirmed; nothing was launched",
    )
    .with_hint("resume it without choosing a mode, then switch once it is running")
}

fn require_active_runtime(runtime: &str, session_id: &str) -> Result<(), RpcError> {
    let store = crate::domain::store::Store::open()
        .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?;
    let link = store
        .as_ref()
        .and_then(|store| crate::domain::link::get(store, runtime, session_id));
    require_active_link(link.as_ref())
}

fn require_active_link(link: Option<&crate::domain::link::Link>) -> Result<(), RpcError> {
    if link.is_some_and(|link| !link.is_active()) {
        return Err(RpcError::new(
            ErrorCode::SessionNotFound,
            "this runtime session was superseded by a newer instance",
        ).with_hint("resume the active branch, or import the historical transcript onto a separate recovery line"));
    }
    Ok(())
}

#[cfg(test)]
mod claim_tests {
    #[test]
    fn remote_resume_refuses_historical_claims_but_allows_unmanaged_sessions() {
        let mut link = crate::domain::link::Link::new("codex", "old", None);
        super::require_active_link(None).unwrap();
        super::require_active_link(Some(&link)).unwrap();
        link.superseded_by = Some("codex/current".into());
        let error = super::require_active_link(Some(&link)).unwrap_err();
        assert_eq!(
            error.code,
            crate::protocol::ErrorCode::SessionNotFound as i32
        );
        assert!(error.message.contains("superseded"));
    }
}

/// A discovery worker carries only authorized roots and native identities, never daemon state.
#[derive(Clone)]
pub(super) struct LocalSessionSnapshot {
    pub(super) roots: policy::CanonicalRoots,
    supervised: std::collections::HashSet<String>,
}

/// Join a running session to its row in the local list: the session takes the row's labels as
/// the list shows them.
pub(super) fn take_list_labels(info: &mut SessionInfo, row: &LocalSession) {
    info.title = row.title.clone();
    if row.gist.is_some() {
        info.gist = row.gist.clone();
    }
}

impl LocalSessionSnapshot {
    pub(super) fn scan(self, purpose: LocalSessionScan) -> Vec<LocalSession> {
        self.scan_timed(purpose).0
    }

    pub(super) fn scan_timed(self, purpose: LocalSessionScan) -> (Vec<LocalSession>, ScanTimes) {
        let started = std::time::Instant::now();
        let mut times = ScanTimes::default();
        let roots = self.roots;
        if roots.is_empty() {
            return (vec![], times);
        }
        let store = crate::domain::store::Store::open().ok().flatten();
        let mut out: Vec<LocalSession> = vec![];

        for adapter in crate::adapter::all() {
            // Sessions live in each runtime's own store, so whether its program can be found
            // decides launching only. If it gated discovery, a daemon started with a minimal PATH
            // (a desktop app's or a service manager's) would list none of them and answer every
            // watch of one with "no local session".
            if adapter.capability() == crate::adapter::Capability::ImportOnly {
                continue;
            }
            for root in &roots {
                // Every adapter filters by **this project directory** rather than scanning the
                // whole store: codex uses the `threads` table's
                // `(archived, cwd, updated_at_ms DESC)` index, Claude Code is one readdir of
                // `projects/<cwd-slug>/`. So the cost follows "how many sessions this project
                // has", not how many rollouts piled up on disk.
                let refs =
                    adapter.workspace_sessions_for(root, purpose == LocalSessionScan::Listing);
                let Ok(mut refs) = refs else {
                    continue;
                };
                // The index is already in reverse time order, but the file fallback path is
                // not — sort once and then truncate, so "the most recently talked to" always
                // sits within the first PER_PROJECT_LIMIT.
                refs.sort_by_key(|r| std::cmp::Reverse(r.mtime));
                refs.truncate(PER_PROJECT_LIMIT);
                for r in refs {
                    // Listing retains native metadata until it is joined to managed sessions.
                    if purpose == LocalSessionScan::Locate && self.supervised.contains(&r.id) {
                        continue;
                    }
                    let link = store
                        .as_ref()
                        .and_then(|s| crate::domain::link::get(s, r.runtime, &r.id));
                    if link.as_ref().is_some_and(|link| !link.is_active()) {
                        continue;
                    }
                    out.push(LocalSession {
                        title: r.title,
                        labels_withheld: None,
                        runtime_session_id: r.id.clone(),
                        runtime: r.runtime.to_string(),
                        cwd: r
                            .cwd
                            .clone()
                            .unwrap_or_else(|| root.to_string_lossy().to_string()),
                        modified_at: rfc3339(r.mtime),
                        // The codex index gives an opening prompt for free; Claude Code has
                        // no index, so leave None and fill it in below within the budget.
                        gist: r.gist,
                        adopted: link.is_some(),
                        agent: link.and_then(|l| l.agent),
                        likely_active: native_session_likely_active(r.runtime, &r.id, || {
                            recently_written(r.mtime)
                                && !std::fs::metadata(&r.path).is_ok_and(|metadata| {
                                    crate::rc::writer_release::unchanged(
                                        r.runtime, &r.id, &metadata,
                                    )
                                })
                        }),
                    });
                }
            }
        }

        #[cfg(unix)]
        for registration in crate::rc::native_claude::Client::registered_sessions() {
            if !policy::is_within(&registration.cwd, &roots)
                || (purpose == LocalSessionScan::Locate
                    && self.supervised.contains(&registration.session))
                || out.iter().any(|session| {
                    session.runtime == "claude-code"
                        && session.runtime_session_id == registration.session
                })
            {
                continue;
            }
            let link = store.as_ref().and_then(|store| {
                crate::domain::link::get(store, "claude-code", &registration.session)
            });
            if link.as_ref().is_some_and(|link| !link.is_active()) {
                continue;
            }
            out.push(LocalSession {
                title: None,
                labels_withheld: None,
                runtime_session_id: registration.session,
                runtime: "claude-code".into(),
                cwd: registration.cwd.to_string_lossy().into_owned(),
                modified_at: rfc3339(std::time::SystemTime::now()),
                gist: None,
                adopted: link.is_some(),
                agent: link.and_then(|link| link.agent),
                likely_active: true,
            });
        }

        times.enumerate = crate::rc::diagnostics::elapsed_ms(started);
        let sessions = finish_local_sessions_timed(out, purpose, local_gist_preview, &mut times);
        (sessions, times)
    }
}

const LOCAL_GIST_BYTES: u64 = 256 * 1024;

fn local_gist_preview(item: &LocalSession) -> Option<String> {
    // Path resolution can materialize database histories, so discovery only opens native files.
    if !matches!(item.runtime.as_str(), "claude-code" | "codex") {
        return None;
    }
    let adapter = crate::adapter::get(&item.runtime).ok()?;
    let path = adapter.resolve_present(
        &item.runtime_session_id,
        Some(std::path::Path::new(&item.cwd)),
    )?;
    let file = std::fs::File::open(path).ok()?;
    bounded_local_gist(file, adapter.as_ref())
}

/// Discovery previews have a byte budget independent of the transcript's total length.
fn bounded_local_gist(
    reader: impl std::io::Read,
    adapter: &dyn crate::adapter::Adapter,
) -> Option<String> {
    let mut prefix = Vec::new();
    reader
        .take(LOCAL_GIST_BYTES)
        .read_to_end(&mut prefix)
        .ok()?;
    if prefix.len() == LOCAL_GIST_BYTES as usize {
        let end = prefix.iter().rposition(|byte| *byte == b'\n')?;
        prefix.truncate(end + 1);
    }
    let parsed = adapter.parse(std::str::from_utf8(&prefix).ok()?).ok()?;
    parsed
        .events
        .into_iter()
        .find(|event| event.kind == crate::adapter::EventKind::UserPrompt)
        .and_then(|event| event.text)
}

#[cfg(test)]
mod discovery_preview_tests {
    use super::*;
    use std::io::{Cursor, Read};

    #[test]
    fn agy_remains_addressable_only_from_its_workspace_after_restart() {
        const CHILD: &str = "AGIT_RC_AGY_DISCOVERY_HOME";
        let Some(home) = std::env::var_os(CHILD).map(std::path::PathBuf::from) else {
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "rc::daemon::sessions::discovery_preview_tests::agy_remains_addressable_only_from_its_workspace_after_restart"])
                .env(CHILD, home.path())
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("AGIT_HOME", home.path().join("agit"))
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed;"));
            return;
        };
        let native = "00000000-0000-4000-8000-000000000001";
        let transcript = crate::adapter::antigravity_cli::transcript_path(native).unwrap();
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(transcript, []).unwrap();
        let project = home.join("project");
        let other = home.join("other");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&other).unwrap();
        let project = project.canonicalize().unwrap();
        let db = rusqlite::Connection::open(
            crate::adapter::antigravity_cli::home()
                .unwrap()
                .join("conversation_summaries.db"),
        )
        .unwrap();
        db.execute_batch("CREATE TABLE conversation_summaries(conversation_id TEXT, workspace_uris TEXT, parent_conversation_id TEXT, title TEXT, last_modified_time TEXT)").unwrap();
        let uri = url::Url::from_file_path(&project).unwrap();
        db.execute(
            "INSERT INTO conversation_summaries VALUES (?, ?, '', 'conversation', '')",
            [native, &serde_json::json!([uri.as_str()]).to_string()],
        )
        .unwrap();
        for (root, expected) in [(&project, true), (&other, false)] {
            let snapshot = LocalSessionSnapshot {
                roots: policy::CanonicalRoots::from_untrusted([root.clone()]),
                supervised: Default::default(),
            };
            for purpose in [LocalSessionScan::Listing, LocalSessionScan::Locate] {
                let rows = snapshot.clone().scan(purpose);
                let row = rows.iter().find(|row| {
                    row.runtime == "antigravity-cli" && row.runtime_session_id == native
                });
                assert_eq!(
                    row.map(|row| Path::new(&row.cwd)),
                    expected.then_some(project.as_path())
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn approval_sessions_cannot_displace_human_choices_but_remain_addressable() {
        const CHILD: &str = "AGIT_RC_INTERNAL_DISCOVERY_TEST_CHILD";
        let Some(root) = std::env::var_os(CHILD).map(std::path::PathBuf::from) else {
            let directory = tempfile::tempdir().unwrap();
            let bin = directory.path().join("bin");
            std::fs::create_dir(&bin).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "rc::daemon::sessions::discovery_preview_tests::approval_sessions_cannot_displace_human_choices_but_remain_addressable",
                    "--nocapture",
                ])
                .env(CHILD, directory.path())
                .env("CODEX_HOME", directory.path().join("codex"))
                .env("AGIT_HOME", directory.path().join("agit"))
                .env("HOME", directory.path().join("home"))
                .env("PATH", bin)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(directory.path().join("completed").exists());
            return;
        };
        let cwd = root.join("project");
        let native = root.join("codex/sessions");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        std::fs::create_dir_all(&native).unwrap();
        let index = root.join("codex/state_1.sqlite");
        let database = rusqlite::Connection::open(&index).unwrap();
        database.execute_batch(
            "CREATE TABLE threads (id TEXT, rollout_path TEXT, cwd TEXT, first_user_message TEXT, \
             thread_source TEXT, updated_at_ms INTEGER, archived INTEGER, source TEXT);",
        ).unwrap();
        for position in 0..PER_PROJECT_LIMIT + 2 {
            let id = format!("00000000-0000-4000-8000-{position:012}");
            let source = if position == 0 {
                serde_json::json!("cli")
            } else {
                serde_json::json!({"subagent": {"other": "guardian"}})
            };
            let file = native.join(format!("rollout-{id}.jsonl"));
            let header = serde_json::json!({"type": "session_meta", "payload": {"id": id, "cwd": cwd, "source": source}});
            std::fs::write(&file, format!("{header}\n")).unwrap();
            database.execute(
                "INSERT INTO threads VALUES (?1, ?2, ?3, 'guardian approval transcript', NULL, ?4, 0, ?5)",
                rusqlite::params![id, file.to_str().unwrap(), cwd.to_str().unwrap(), position, source.to_string()],
            ).unwrap();
        }
        drop(database);
        let snapshot = LocalSessionSnapshot {
            roots: policy::CanonicalRoots::from_untrusted([cwd.clone()]),
            supervised: Default::default(),
        };
        let human = "00000000-0000-4000-8000-000000000000";
        let internal = "00000000-0000-4000-8000-000000000001";
        for indexed in [true, false] {
            if !indexed {
                std::fs::rename(&index, index.with_extension("disabled")).unwrap();
            }
            let choices = snapshot.clone().scan(LocalSessionScan::Listing);
            assert_eq!(choices.len(), 1, "indexed={indexed}");
            assert_eq!(choices[0].runtime_session_id, human);
            let located = snapshot.clone().scan(LocalSessionScan::Locate);
            assert!(located.iter().any(|item| item.runtime_session_id != human));
            let adapter = crate::adapter::get("codex").unwrap();
            assert_eq!(
                adapter.sessions_for(&cwd).unwrap().len(),
                PER_PROJECT_LIMIT + 2
            );
            assert!(adapter.resolve(internal, Some(&cwd)).is_some());
        }
        std::fs::write(root.join("completed"), "verified").unwrap();
    }

    #[test]
    fn database_preview_does_not_materialize_native_history() {
        const CHILD: &str = "AGIT_RC_PREVIEW_TEST_CHILD";
        let Some(root) = std::env::var_os(CHILD).map(std::path::PathBuf::from) else {
            let directory = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "rc::daemon::sessions::discovery_preview_tests::database_preview_does_not_materialize_native_history",
                    "--nocapture",
                ])
                .env(CHILD, directory.path())
                .env("AGIT_HOME", directory.path().join("agit"))
                .env("XDG_DATA_HOME", directory.path().join("data"))
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(directory.path().join("completed").exists());
            return;
        };
        let native = root.join("data/opencode");
        std::fs::create_dir_all(&native).unwrap();
        let database = rusqlite::Connection::open(native.join("opencode.db")).unwrap();
        database.execute_batch(
            r#"CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT);
             CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT,
                 directory TEXT, time_created INTEGER, time_updated INTEGER, version TEXT);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
             INSERT INTO project VALUES ('project', '/preview');
             INSERT INTO session VALUES ('ses_preview', 'project', NULL, '/preview', 1, 2, 'fixture');
             INSERT INTO message VALUES ('message', 'ses_preview', 1, '{"role":"user"}');"#,
        ).unwrap();
        let content =
            serde_json::json!({"type":"text", "text":"prompt".repeat(LOCAL_GIST_BYTES as usize)})
                .to_string();
        database
            .execute(
                "INSERT INTO part VALUES ('part', 'message', 'ses_preview', 2, ?1)",
                [&content],
            )
            .unwrap();
        drop(database);
        let adapter = crate::adapter::get("opencode").unwrap();
        let refs = adapter
            .sessions_for(std::path::Path::new("/preview"))
            .unwrap();
        assert_eq!(refs.len(), 1);
        let item = LocalSession {
            title: None,
            labels_withheld: None,
            runtime_session_id: refs[0].id.clone(),
            runtime: refs[0].runtime.to_owned(),
            cwd: refs[0].cwd.clone().unwrap(),
            modified_at: rfc3339(refs[0].mtime),
            gist: refs[0].gist.clone(),
            adopted: false,
            agent: None,
            likely_active: false,
        };
        let discovered = finish_local_sessions(
            vec![item.clone()],
            LocalSessionScan::Listing,
            local_gist_preview,
        );
        assert_eq!(discovered.len(), 1);
        assert!(discovered[0].gist.is_none());
        let cache = &refs[0].path;
        assert!(!cache.exists());
        std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
        std::fs::write(cache, "saved export").unwrap();
        assert!(local_gist_preview(&item).is_none());
        assert_eq!(std::fs::read_to_string(cache).unwrap(), "saved export");
        assert_eq!(
            adapter.resolve(&item.runtime_session_id, None).as_ref(),
            Some(cache)
        );
        assert!(std::fs::metadata(cache).unwrap().len() > LOCAL_GIST_BYTES);
        std::fs::write(root.join("completed"), []).unwrap();
    }

    #[test]
    fn preview_reads_a_bounded_prefix_of_large_histories() {
        let prompt = serde_json::json!({"type":"user", "message":{"role":"user", "content":"Investigate the latency"}}).to_string();
        let history = format!("{prompt}\n{}", " ".repeat(LOCAL_GIST_BYTES as usize * 4));
        let mut input = Cursor::new(history.into_bytes());
        let adapter = crate::adapter::get("claude-code").unwrap();
        assert_eq!(
            bounded_local_gist(&mut input, adapter.as_ref()).as_deref(),
            Some("Investigate the latency")
        );
        assert_eq!(input.position(), LOCAL_GIST_BYTES);
        assert!(input.bytes().next().is_some());
    }

    #[test]
    fn oversized_first_record_does_not_expand_the_preview_budget() {
        let mut input = Cursor::new(vec![b'x'; LOCAL_GIST_BYTES as usize * 2]);
        let adapter = crate::adapter::get("claude-code").unwrap();
        assert!(bounded_local_gist(&mut input, adapter.as_ref()).is_none());
        assert_eq!(input.position(), LOCAL_GIST_BYTES);
    }

    #[test]
    fn discovery_previews_share_normalized_unicode_boundaries() {
        use crate::adapter::preview::SESSION_PREVIEW_CHARS;

        // CJK fixture pins character-based preview boundaries.
        let inputs = [
            "  Inspect\n  the latency  ".to_owned(),
            "界".repeat(SESSION_PREVIEW_CHARS + 1),
            "a".repeat(SESSION_PREVIEW_CHARS),
        ];
        let rows = inputs
            .into_iter()
            .enumerate()
            .map(|(index, gist)| LocalSession {
                title: None,
                labels_withheld: None,
                runtime_session_id: format!("native-{index}"),
                runtime: "codex".into(),
                cwd: "/fixture".into(),
                modified_at: "2026-09-14T00:00:00Z".into(),
                gist: Some(gist),
                adopted: false,
                agent: None,
                likely_active: false,
            })
            .collect();
        let listed = finish_local_sessions(rows, LocalSessionScan::Listing, |_| {
            panic!("Indexed previews must not reopen native transcripts")
        });
        let expected = [
            "Inspect the latency".to_owned(),
            format!("{}…", "界".repeat(SESSION_PREVIEW_CHARS)),
            "a".repeat(SESSION_PREVIEW_CHARS),
        ];
        assert_eq!(listed.len(), expected.len());
        for (row, expected) in listed.iter().zip(expected) {
            assert_eq!(row.gist.as_deref(), Some(expected.as_str()));
        }
    }
}

#[cfg(all(test, unix))]
#[path = "discovery_visibility_tests.rs"]
mod discovery_visibility_tests;
