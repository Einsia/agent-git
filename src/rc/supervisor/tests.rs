use super::*;

#[tokio::test]
async fn shared_approval_resolution_preserves_other_pending_requests() {
    let driver = AnyDriver::Codex(Box::new(
        crate::rc::harness::codex::CodexDriver::test_responder(Some("thread"), &[]),
    ));
    let (mut session, mut out, _notes) =
        harness_test_session_with_channels(driver, "codex", SessionStatus::AwaitingApproval);
    for id in ["first", "second"] {
        session.pending.insert(
            id.into(),
            PendingApproval {
                turn_id: "turn-1".into(),
                suggested_permission_mode: None,
                target: None,
                handed_denial: None,
            },
        );
    }
    session
        .on_harness_event(HarnessEvent::ApprovalResolved {
            approval_id: "first".into(),
        })
        .await;
    assert_eq!(session.info.status, SessionStatus::AwaitingApproval);
    assert!(session.pending.contains_key("second"));
    let event = out.try_recv().unwrap();
    assert_eq!(event.method(), method::APPROVAL_RESOLVED);
    assert_eq!(event.params.unwrap()["approval_id"], "first");
    session
        .on_harness_event(HarnessEvent::ApprovalResolved {
            approval_id: "first".into(),
        })
        .await;
    assert!(out.try_recv().is_err());
    session
        .on_harness_event(HarnessEvent::ApprovalResolved {
            approval_id: "second".into(),
        })
        .await;
    assert_eq!(session.info.status, SessionStatus::Running);
    assert!(session.pending.is_empty());
    assert_eq!(out.try_recv().unwrap().method(), method::APPROVAL_RESOLVED);
    assert_eq!(out.try_recv().unwrap().method(), method::SESSION_STATUS);
    session.driver.shutdown().await.unwrap();
}

#[test]
fn oversized_native_compactions_keep_summary_evidence_and_page_identity() {
    let native = serde_json::json!({"type":"compacted","ordinal":42,"uuid":"native-row","payload":{"message":"Compaction summary","replacement_history":"x".repeat(RAW_LINE_CAP)}});
    let (out, cut) = cap_raw(native);
    assert!(cut);
    assert_eq!(out["type"], "compacted");
    assert_eq!(out["ordinal"], 42);
    assert_eq!(out["uuid"], "native-row");
    assert_eq!(out["payload"]["message"], "Compaction summary");
    assert!(out["payload"].get("replacement_history").is_none());
    assert!(serde_json::to_vec(&out).unwrap().len() < RAW_LINE_CAP);
}

fn harness_test_session(driver: AnyDriver, runtime: &str, status: SessionStatus) -> Session {
    harness_test_session_with_channels(driver, runtime, status).0
}

pub(super) fn harness_test_session_with_channels(
    driver: AnyDriver,
    runtime: &str,
    status: SessionStatus,
) -> (Session, mpsc::Receiver<Frame>, mpsc::Receiver<SessionNote>) {
    let (out, out_rx) = mpsc::channel(16);
    let (notes, notes_rx) = mpsc::channel(4);
    let (_confinement_tx, confinement) =
        tokio::sync::watch::channel(crate::rc::Confinement::default());
    let (_settlement_tx, settlement) = tokio::sync::watch::channel(SettlementState::default());
    let session = Session {
        publication_incarnation: None,
        info: SessionInfo {
            interrupt_fenced: None,
            interrupted: None,
            paused: None,
            lease: None,
            publication: None,
            session_id: "session-turn-test".into(),
            native_source: None,
            runtime_session_id: None,
            workspace_id: "workspace-test".into(),
            // Started in a project its RC workspace binds, as a Hub-started session is.
            project_id: Some("project-test".into()),
            runtime: runtime.into(),
            agent: None,
            branch: None,
            status,
            last_seq: 0,
            gist: None,
            title: None,
            labels_withheld: None,
            dangerous: false,
            permission_mode: Some(PermissionMode::Default),
            created_at: "now".into(),
            updated_at: "now".into(),
        },
        driver,
        stopped_in_turn: false,
        background_poll_at: tokio::time::Instant::now(),
        transcript_readable: false,
        initial_history: Default::default(),
        tailer: None,
        rollover_check_at: tokio::time::Instant::now(),
        native_records: native_records::NativeRecords::default(),
        redactor: redact::Redactor::this_machine(),
        out,
        pending: Default::default(),
        denials: super::Denials::default(),
        consumed_bytes: 0,
        resuming: false,
        agit_session: None,
        landed_thread: None,
        landing: None,
        archive_handoff: None,
        notes,
        cwd: PathBuf::from("/"),
        generation: 1,
        confinement,
        settlement,
        pending_settlement: None,
        publication: None,
        publication_retry: PublicationRetry::default(),
        privacy_claim: None,
        reported_settlement_failure: None,
        local_settlement: None,
        settlement_due: false,
        stop_requested: false,
        stopping_turn: None,
        // A stand-in runtime that never answers an interrupt holds a test's stop for this long.
        stop_turn_grace: std::time::Duration::from_millis(100),
        stop_unattended: false,
        completed_boundary: None,
        settlement_child: None,
        queued_initial_turn: None,
        pending_turn_command: None,
        pending_steer_command: None,
        steer_queue: Default::default(),
        absorbing_steers: Default::default(),
        turns_started: 0,
        started_prompts: Default::default(),
        pending_interrupt_command: None,
        resolved_initial_turn: None,
        announced_turn_ids: Default::default(),
        alerted_registered: Default::default(),
    };
    (session, out_rx, notes_rx)
}

fn codex_turn_test_session(thread_id: Option<&str>, responses: &[serde_json::Value]) -> Session {
    harness_test_session(
        AnyDriver::Codex(Box::new(
            crate::rc::harness::codex::CodexDriver::test_responder(thread_id, responses),
        )),
        "codex",
        SessionStatus::Idle,
    )
}

#[tokio::test]
async fn claude_restart_guard_waits_for_durable_ack_then_accepts_the_first_turn() {
    let mut driver = crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver();
    // This case is the "first turn after recovery"; the general `test_driver` carries a turn in
    // flight by default, which is the fixture for the approval cases, not the precondition here.
    // A wrong fixture blocking the concurrent-start check reports "the check does hold" as a
    // failure of the recovery protocol.
    driver.clear_test_current_turn();
    let driver = AnyDriver::ClaudeCode(Box::new(driver));
    let (mut session, _out, mut notes) =
        harness_test_session_with_channels(driver, "claude-code", SessionStatus::Idle);
    session.info.permission_mode = Some(PermissionMode::Plan);
    let (commands, mut command_rx) = mpsc::channel(4);
    let worker = tokio::spawn(async move {
        session.run_inner(&mut command_rx).await;
        session
    });

    commands
        .send(Command::ClaudeRestartGuardReady)
        .await
        .expect("queue internal recovery evidence");
    let first_ack = loop {
        match tokio::time::timeout(std::time::Duration::from_secs(1), notes.recv())
            .await
            .expect("supervisor reports restart barrier")
            .expect("notes stay open")
        {
            SessionNote::RestartGuardReady {
                session_id,
                generation,
                ack,
            } => {
                assert_eq!(session_id, "session-turn-test");
                assert_eq!(generation, 1);
                break ack;
            }
            SessionNote::Bound { .. } => continue,
            _ => panic!("unexpected startup note"),
        }
    };
    first_ack
        .send(Err("injected durable save failure".into()))
        .expect("supervisor is waiting for the first ACK");

    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    commands
        .send(Command::Turn {
            message: "first message after recovery".into(),
            attribution: MessageAttribution {
                by: Some("owner".into()),
                ..Default::default()
            },
            guard_attempt: None,
            reply: ticket,
        })
        .await
        .expect("queue first viewer turn");
    assert!(
        receipt
            .wait(std::time::Duration::from_millis(50))
            .await
            .is_none(),
        "Drive must remain parked while the durable Ready ACK is failing"
    );

    let retry_ack = loop {
        match tokio::time::timeout(std::time::Duration::from_secs(1), notes.recv())
            .await
            .expect("supervisor retries restart barrier")
            .expect("notes stay open")
        {
            SessionNote::RestartGuardReady { ack, .. } => break ack,
            SessionNote::Bound { .. } => continue,
            _ => panic!("unexpected retry note"),
        }
    };
    retry_ack
        .send(Ok(()))
        .expect("supervisor waits for the successful ACK");

    assert!(matches!(
        receipt
            .wait(std::time::Duration::from_secs(1))
            .await
            .expect("first turn is released after durable recovery")
            .expect("ticket stays open")
            .expect("Claude accepts the first turn"),
        TurnStartOutcome::Accepted { .. }
    ));
    commands
        .send(Command::Shutdown)
        .await
        .expect("stop test supervisor");
    drop(commands);
    let mut session = worker.await.expect("supervisor joins");
    session.driver.shutdown().await.expect("stop test harness");
}

#[tokio::test]
async fn announced_turn_identities_outlive_the_former_lru_limit() {
    const FORMER_ANNOUNCED_TURN_LIMIT: usize = 32;
    let driver = AnyDriver::Codex(Box::new(
        crate::rc::harness::codex::CodexDriver::test_responder(Some("thread-1"), &[]),
    ));
    let (mut session, mut out, _notes) =
        harness_test_session_with_channels(driver, "codex", SessionStatus::Idle);
    for index in 0..=FORMER_ANNOUNCED_TURN_LIMIT {
        session
            .remember_announced_turn(format!("turn-{index}"))
            .expect("identity fits the production budget");
    }
    assert_eq!(
        session.announced_turn_ids.len(),
        FORMER_ANNOUNCED_TURN_LIMIT + 1
    );
    assert!(session.turn_was_announced("turn-0"));
    assert!(
        !session
            .announce_turn_started_once("turn-0".into(), None, None, true)
            .await
            .expect("duplicate remains valid at capacity"),
        "a delayed duplicate must not emit a second head after many turns"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), out.recv())
            .await
            .is_err(),
        "the remembered id must suppress every outward turn.started frame"
    );
    assert_eq!(session.info.status, SessionStatus::Idle);
    session.driver.shutdown().await.expect("stop test harness");
}

#[tokio::test]
async fn a_pre_ready_retry_restores_the_initial_slot_and_ready_runs_it_once() {
    let mut session = codex_turn_test_session(
        None,
        &[
            serde_json::json!({"id": 1, "result": {"turn": {"id": "initial-turn"}}}),
            serde_json::json!({
                "method": "turn/completed",
                "params": {"turn": {"id": "initial-turn", "status": "completed"}}
            }),
            serde_json::json!({"id": 2, "result": {"turn": {"id": "next-turn"}}}),
        ],
    );
    session.queued_initial_turn = Some(InitialTurn {
        message: "creation prompt".into(),
        attribution: MessageAttribution {
            by: Some("creator".into()),
            ..Default::default()
        },
    });
    session
        .driver
        .set_permission_mode(PermissionMode::Plan)
        .await
        .expect("queue a mode after session creation");

    // The browser retries the same text before Codex is Ready. Taking the
    // fire-and-forget slot must not turn that retry into a false success or
    // lose the original prompt when the driver says it accepted nothing.
    let initial = session.queued_initial_turn.take().unwrap();
    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    session
        .begin_turn_start(PendingTurnCommand {
            message: initial.message,
            attribution: initial.attribution,
            reply: Some(ticket),
            initial: true,
            guard_attempt: None,
        })
        .await;
    let outcome = receipt
        .wait(std::time::Duration::from_secs(1))
        .await
        .expect("pre-ready answer is immediate")
        .expect("ticket stays open")
        .expect("typed outcome is delivered");
    assert!(matches!(
        outcome,
        TurnStartOutcome::ConcurrentNotAccepted { .. }
    ));
    assert_eq!(
        session
            .queued_initial_turn
            .as_ref()
            .map(|initial| initial.message.as_str()),
        Some("creation prompt"),
        "the creation prompt must return to its single slot"
    );

    match &mut session.driver {
        AnyDriver::Codex(driver) => driver.set_test_thread_id("thread-1"),
        AnyDriver::ClaudeCode(_) | AnyDriver::OpenCode(_) => unreachable!(),
        #[cfg(unix)]
        AnyDriver::ClaudeNative(_) => unreachable!(),
    }
    session.flush_initial_turn_if_ready().await;
    assert!(session.queued_initial_turn.is_none());
    assert!(session.pending_turn_command.is_some());
    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    assert!(session.pending_turn_command.is_none());
    assert_eq!(session.info.status, SessionStatus::Running);

    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    assert_eq!(session.info.status, SessionStatus::Idle);

    // The creation prompt did not steal the later mode. Its exact value is
    // consumed and reported by the following external turn.
    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    session
        .begin_turn_start(PendingTurnCommand {
            message: "following prompt".into(),
            attribution: MessageAttribution {
                by: Some("operator".into()),
                ..Default::default()
            },
            reply: Some(ticket),
            initial: false,
            guard_attempt: Some(crate::rc::harness::TurnGuardAttempt {
                token: "following-guard".into(),
                expected_mode: PermissionMode::Plan,
            }),
        })
        .await;
    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    let outcome = receipt
        .wait(std::time::Duration::from_secs(1))
        .await
        .expect("accepted turn returns")
        .expect("ticket stays open")
        .expect("typed outcome is delivered");
    assert!(matches!(
        outcome,
        TurnStartOutcome::Accepted {
            turn_id,
            still_running: true,
            consumed_mode: Some(PermissionMode::Plan),
            ..
        } if turn_id == "next-turn"
    ));
    session.driver.shutdown().await.expect("stop test process");
}

#[tokio::test]
async fn a_completed_turn_stays_idle_when_its_acceptance_response_arrives_late() {
    if crate::rc::in_isolated_test(
        "rc::supervisor::tests::a_completed_turn_stays_idle_when_its_acceptance_response_arrives_late",
    ) {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    // This isolated process owns the runtime and history fixture directories.
    unsafe {
        std::env::set_var("AGIT_HOME", root.path().join("agit"));
        std::env::set_var("CODEX_HOME", root.path().join("codex"));
    }
    let driver = AnyDriver::Codex(Box::new(
        crate::rc::harness::codex::CodexDriver::test_responder(
            Some("thread-1"),
            &[
                serde_json::json!({
                    "method": "turn/started",
                    "params": {"turn": {"id": "turn-1"}}
                }),
                serde_json::json!({
                    "method": "turn/completed",
                    "params": {"turn": {"id": "turn-1", "status": "completed"}}
                }),
                serde_json::json!({"id": 1, "result": {"turn": {"id": "turn-1"}}}),
            ],
        ),
    ));
    let (mut session, _out, _notes) =
        harness_test_session_with_channels(driver, "codex", SessionStatus::Idle);
    session.cwd = root.path().canonicalize().unwrap();
    let (_confinement_tx, confinement) = tokio::sync::watch::channel(crate::rc::Confinement {
        roots: crate::rc::policy::CanonicalRoots::from_untrusted([session.cwd.clone()]),
        ..Default::default()
    });
    session.confinement = confinement.clone();
    session.initial_history = crate::rc::local_history::initial::Launch::new(
        &session.info,
        &session.cwd,
        session.generation,
        confinement,
    );
    session.announce_binding_without_waiting().await;
    let read = || {
        crate::rc::local_history::read(serde_json::json!({
            "session_id":"thread-1", "runtime":"codex", "cwd":root.path()
        }))
    };
    assert_eq!(read().unwrap()["items"], serde_json::json!([]));
    let missing = || {
        crate::rc::local_history::rpc_error(read().unwrap_err())
            .data
            .unwrap()
    };
    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    session
        .begin_turn_start(PendingTurnCommand {
            message: "quick".into(),
            attribution: MessageAttribution {
                by: Some("operator".into()),
                ..Default::default()
            },
            reply: Some(ticket),
            initial: false,
            guard_attempt: None,
        })
        .await;
    assert_eq!(missing()["kind"], "busy");
    // Accepted input retires the empty state; completion retires initialization even if the
    // runtime never writes a file. A delayed acceptance must not revive either state.
    for reason in ["history_initializing", "source_missing", "source_missing"] {
        let event = session.driver.next_event().await.unwrap();
        session.on_harness_event(event).await;
        let error = missing();
        assert_eq!(
            error["reason"]
                .as_str()
                .unwrap_or(error["kind"].as_str().unwrap()),
            reason
        );
    }
    let outcome = receipt
        .wait(std::time::Duration::from_secs(1))
        .await
        .expect("native acceptance resolves")
        .expect("ticket stays open")
        .expect("typed result is delivered");
    assert!(matches!(
        outcome,
        TurnStartOutcome::Accepted {
            turn_id,
            still_running: false,
            ..
        } if turn_id == "turn-1"
    ));
    assert_eq!(
        session.info.status,
        SessionStatus::Idle,
        "a late response must not revive a completed session"
    );
    session.driver.shutdown().await.expect("stop test process");
}

#[tokio::test]
async fn a_same_prompt_retry_attaches_to_an_initial_turn_awaiting_native_acceptance() {
    let mut session = codex_turn_test_session(
        Some("thread-1"),
        &[serde_json::json!({
            "id": 1,
            "result": {"turn": {"id": "initial-turn"}}
        })],
    );
    session
        .begin_turn_start(PendingTurnCommand {
            message: "creation prompt".into(),
            attribution: MessageAttribution {
                by: Some("creator".into()),
                ..Default::default()
            },
            reply: None,
            initial: true,
            guard_attempt: None,
        })
        .await;
    assert!(session.pending_turn_command.is_some());

    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    assert!(matches!(
        session.coalesce_pending_initial_reply(
            "creation prompt",
            &MessageAttribution {
                by: Some("creator".into()),
                ..Default::default()
            },
            None,
            ticket
        ),
        PendingInitialReply::Attached
    ));
    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    let outcome = receipt
        .wait(std::time::Duration::from_secs(1))
        .await
        .expect("attached viewer receives the native result")
        .expect("ticket stays open")
        .expect("typed outcome is delivered");
    assert!(matches!(
        outcome,
        TurnStartOutcome::Accepted { turn_id, .. } if turn_id == "initial-turn"
    ));
    assert!(session.pending_turn_command.is_none());
    session.driver.shutdown().await.expect("stop test process");
}

#[tokio::test]
async fn a_guarded_retry_never_attaches_to_a_pending_initial_turn() {
    let mut session = codex_turn_test_session(
        Some("thread-1"),
        &[serde_json::json!({
            "id": 1,
            "result": {"turn": {"id": "initial-turn"}}
        })],
    );
    session
        .begin_turn_start(PendingTurnCommand {
            message: "creation prompt".into(),
            attribution: MessageAttribution {
                by: Some("creator".into()),
                ..Default::default()
            },
            reply: None,
            initial: true,
            guard_attempt: None,
        })
        .await;
    session
        .driver
        .set_permission_mode(PermissionMode::Plan)
        .await
        .expect("queue mode for the turn after creation");

    let guard = TurnGuardAttempt {
        token: "later-mode".into(),
        expected_mode: PermissionMode::Plan,
    };
    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    assert!(matches!(
        session.coalesce_pending_initial_reply(
            "creation prompt",
            &MessageAttribution {
                by: Some("creator".into()),
                ..Default::default()
            },
            Some(&guard),
            ticket
        ),
        PendingInitialReply::Attached
    ));
    assert!(matches!(
        receipt
            .wait(std::time::Duration::from_secs(1))
            .await
            .expect("guarded retry is rejected immediately")
            .expect("ticket stays open")
            .expect("typed outcome is delivered"),
        TurnStartOutcome::ConcurrentNotAccepted { .. }
    ));
    assert!(
        session
            .pending_turn_command
            .as_ref()
            .is_some_and(|pending| pending.reply.is_none()),
        "the guarded retry must not replace the creation command's receipt"
    );

    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    assert!(matches!(
        session.coalesce_pending_initial_reply(
            "creation prompt",
            &MessageAttribution {
                by: Some("creator".into()),
                ..Default::default()
            },
            None,
            ticket
        ),
        PendingInitialReply::Attached
    ));
    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    assert!(matches!(
        receipt
            .wait(std::time::Duration::from_secs(1))
            .await
            .expect("plain retry receives the initial result")
            .expect("ticket stays open")
            .expect("typed outcome is delivered"),
        TurnStartOutcome::Accepted {
            turn_id,
            consumed_mode: None,
            ..
        } if turn_id == "initial-turn"
    ));
    session.driver.shutdown().await.expect("stop test process");
}

#[tokio::test]
async fn a_guarded_retry_never_replays_a_resolved_initial_turn() {
    let mut session = codex_turn_test_session(
        Some("thread-1"),
        &[serde_json::json!({
            "id": 1,
            "result": {"turn": {"id": "initial-turn"}}
        })],
    );
    session
        .begin_turn_start(PendingTurnCommand {
            message: "creation prompt".into(),
            attribution: MessageAttribution {
                by: Some("creator".into()),
                ..Default::default()
            },
            reply: None,
            initial: true,
            guard_attempt: None,
        })
        .await;
    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    assert!(session.resolved_initial_turn.is_some());
    session
        .driver
        .set_permission_mode(PermissionMode::Plan)
        .await
        .expect("queue mode for the turn after creation");

    let guard = TurnGuardAttempt {
        token: "later-mode".into(),
        expected_mode: PermissionMode::Plan,
    };
    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    assert!(matches!(
        session.coalesce_pending_initial_reply(
            "creation prompt",
            &MessageAttribution {
                by: Some("creator".into()),
                ..Default::default()
            },
            Some(&guard),
            ticket
        ),
        PendingInitialReply::Attached
    ));
    assert!(matches!(
        receipt
            .wait(std::time::Duration::from_secs(1))
            .await
            .expect("guarded retry is rejected immediately")
            .expect("ticket stays open")
            .expect("typed outcome is delivered"),
        TurnStartOutcome::ConcurrentNotAccepted { .. }
    ));
    assert!(
        session.resolved_initial_turn.is_some(),
        "rejecting the guarded retry must not consume plain creation deduplication"
    );

    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    assert!(matches!(
        session.coalesce_pending_initial_reply(
            "creation prompt",
            &MessageAttribution {
                by: Some("creator".into()),
                ..Default::default()
            },
            None,
            ticket
        ),
        PendingInitialReply::Attached
    ));
    assert!(matches!(
        receipt
            .wait(std::time::Duration::from_secs(1))
            .await
            .expect("plain retry receives the resolved initial result")
            .expect("ticket stays open")
            .expect("typed outcome is delivered"),
        TurnStartOutcome::Accepted {
            turn_id,
            consumed_mode: None,
            ..
        } if turn_id == "initial-turn"
    ));
    session.driver.shutdown().await.expect("stop test process");
}

#[tokio::test]
async fn an_event_first_initial_result_prevents_a_duplicate_viewer_turn() {
    let mut session = codex_turn_test_session(
        Some("thread-1"),
        &[serde_json::json!({
            "id": 1,
            "result": {"turn": {"id": "initial-turn"}}
        })],
    );
    session
        .begin_turn_start(PendingTurnCommand {
            message: "creation prompt".into(),
            attribution: MessageAttribution {
                by: Some("creator".into()),
                ..Default::default()
            },
            reply: None,
            initial: true,
            guard_attempt: None,
        })
        .await;
    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    assert!(session.pending_turn_command.is_none());
    assert!(session.resolved_initial_turn.is_some());

    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    assert!(matches!(
        session.coalesce_pending_initial_reply(
            "creation prompt",
            &MessageAttribution {
                by: Some("creator".into()),
                ..Default::default()
            },
            None,
            ticket
        ),
        PendingInitialReply::Attached
    ));
    let outcome = receipt
        .wait(std::time::Duration::from_secs(1))
        .await
        .expect("event-first result is available")
        .expect("ticket stays open")
        .expect("original typed result is delivered");
    assert!(matches!(
        outcome,
        TurnStartOutcome::Accepted { turn_id, .. } if turn_id == "initial-turn"
    ));
    assert!(session.resolved_initial_turn.is_none());
    session.driver.shutdown().await.expect("stop test process");
}

#[tokio::test]
async fn a_completed_initial_turn_allows_a_future_identical_prompt() {
    let mut session = codex_turn_test_session(
        Some("thread-1"),
        &[
            serde_json::json!({"id": 1, "result": {"turn": {"id": "initial-turn"}}}),
            serde_json::json!({
                "method": "turn/completed",
                "params": {"turn": {"id": "initial-turn", "status": "completed"}}
            }),
            serde_json::json!({"id": 2, "result": {"turn": {"id": "new-turn"}}}),
        ],
    );
    session
        .begin_turn_start(PendingTurnCommand {
            message: "same text".into(),
            attribution: MessageAttribution {
                by: Some("creator".into()),
                ..Default::default()
            },
            reply: None,
            initial: true,
            guard_attempt: None,
        })
        .await;
    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    assert!(session.resolved_initial_turn.is_some());
    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    assert!(
        session.resolved_initial_turn.is_none(),
        "the authoritative completion expires creation deduplication"
    );

    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    let ticket = match session.coalesce_pending_initial_reply(
        "same text",
        &MessageAttribution {
            by: Some("operator".into()),
            ..Default::default()
        },
        None,
        ticket,
    ) {
        PendingInitialReply::Absent(ticket) => ticket,
        _ => panic!("a post-completion prompt is a new turn, not a creation retry"),
    };
    session
        .begin_turn_start(PendingTurnCommand {
            message: "same text".into(),
            attribution: MessageAttribution {
                by: Some("operator".into()),
                ..Default::default()
            },
            reply: Some(ticket),
            initial: false,
            guard_attempt: None,
        })
        .await;
    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    assert!(matches!(
        receipt
            .wait(std::time::Duration::from_secs(1))
            .await
            .expect("new turn resolves")
            .expect("ticket stays open")
            .expect("typed result is delivered"),
        TurnStartOutcome::Accepted { turn_id, .. } if turn_id == "new-turn"
    ));
    session.driver.shutdown().await.expect("stop test process");
}

#[tokio::test]
async fn a_terminal_initial_response_never_creates_a_late_tombstone() {
    let mut session = codex_turn_test_session(
        Some("thread-1"),
        &[
            serde_json::json!({
                "method": "turn/started",
                "params": {"turn": {"id": "initial-turn"}}
            }),
            serde_json::json!({
                "method": "turn/completed",
                "params": {"turn": {"id": "initial-turn", "status": "completed"}}
            }),
            serde_json::json!({"id": 1, "result": {"turn": {"id": "initial-turn"}}}),
        ],
    );
    session
        .begin_turn_start(PendingTurnCommand {
            message: "creation".into(),
            attribution: MessageAttribution {
                by: Some("creator".into()),
                ..Default::default()
            },
            reply: None,
            initial: true,
            guard_attempt: None,
        })
        .await;
    for _ in 0..3 {
        let event = session.driver.next_event().await.unwrap();
        session.on_harness_event(event).await;
    }
    assert!(session.resolved_initial_turn.is_none());
    assert_eq!(session.info.status, SessionStatus::Idle);
    session.driver.shutdown().await.expect("stop test process");
}

#[tokio::test]
async fn later_turn_evidence_never_overwrites_awaiting_approval_status() {
    let driver = AnyDriver::Codex(Box::new(
        crate::rc::harness::codex::CodexDriver::test_responder(
            Some("thread-1"),
            &[
                serde_json::json!({
                    "id": 77,
                    "method": "item/commandExecution/requestApproval",
                    "params": {
                        "approvalId": "approval-1",
                        "itemId": "item-1",
                        "turnId": "turn-1",
                        "command": "cargo test"
                    }
                }),
                serde_json::json!({
                "method": "turn/started",
                "params": {"turn": {"id": "turn-1"}}
                }),
                serde_json::json!({"id": 1, "result": {"turn": {"id": "turn-1"}}}),
            ],
        ),
    ));
    let (mut session, mut out, _notes) =
        harness_test_session_with_channels(driver, "codex", SessionStatus::Idle);
    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    session
        .begin_turn_start(PendingTurnCommand {
            message: "inspect".into(),
            attribution: MessageAttribution {
                by: Some("operator".into()),
                ..Default::default()
            },
            reply: Some(ticket),
            initial: false,
            guard_attempt: None,
        })
        .await;

    for expected in ["approval", "accepted after the duplicate native start"] {
        let event = session.driver.next_event().await.unwrap();
        session.on_harness_event(event).await;
        assert_eq!(
            session.info.status,
            SessionStatus::AwaitingApproval,
            "{expected} evidence must not reopen the approval-gated composer"
        );
    }
    assert!(matches!(
        receipt
            .wait(std::time::Duration::from_secs(1))
            .await
            .expect("start resolves")
            .expect("ticket stays open")
            .expect("typed result is delivered"),
        TurnStartOutcome::Accepted { turn_id, .. } if turn_id == "turn-1"
    ));
    let heads = std::iter::from_fn(|| out.try_recv().ok())
        .filter(|frame| frame.method.as_deref() == Some(method::TURN_STARTED))
        .count();
    assert_eq!(
        heads, 1,
        "approval evidence creates one head and later evidence deduplicates"
    );
    session.driver.shutdown().await.expect("stop test process");
}

#[tokio::test]
async fn an_exact_response_synthesizes_one_remote_head_with_full_attribution() {
    let driver = AnyDriver::Codex(Box::new(
        crate::rc::harness::codex::CodexDriver::test_responder(
            Some("thread-1"),
            &[
                serde_json::json!({"id": 1, "result": {"turn": {"id": "turn-1"}}}),
                serde_json::json!({
                    "method": "turn/started",
                    "params": {"turn": {"id": "turn-1"}}
                }),
                serde_json::json!({
                    "method": "item/agentMessage/delta",
                    "params": {"itemId": "item-1", "delta": "after duplicate start"}
                }),
            ],
        ),
    ));
    let (mut session, mut out, _notes) =
        harness_test_session_with_channels(driver, "codex", SessionStatus::Idle);
    let (ticket, _receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    session
        .begin_turn_start(PendingTurnCommand {
            message: "inspect the race".into(),
            attribution: MessageAttribution {
                by: Some("operator".into()),
                sender: Some(crate::protocol::MessageSender {
                    account_id: "account-operator".into(),
                    username: "operator".into(),
                }),
                client_msg_id: Some("submitted-message".into()),
                native_prompt_id: None,
                owner: false,
            },
            reply: Some(ticket),
            initial: false,
            guard_attempt: None,
        })
        .await;

    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    let mut heads = Vec::new();
    while let Ok(frame) = out.try_recv() {
        if frame.method.as_deref() == Some(method::TURN_STARTED) {
            heads.push(serde_json::from_value::<TurnStarted>(frame.params.unwrap()).unwrap());
        }
    }
    assert_eq!(heads.len(), 1);
    assert_eq!(heads[0].turn_id, "turn-1");
    assert_eq!(heads[0].source, TurnSource::Remote);
    assert_eq!(heads[0].by.as_deref(), Some("operator"));
    assert_eq!(heads[0].prompt.as_deref(), Some("inspect the race"));
    assert_eq!(
        heads[0].sender,
        Some(crate::protocol::MessageSender {
            account_id: "account-operator".into(),
            username: "operator".into(),
        })
    );
    assert_eq!(heads[0].client_msg_id.as_deref(), Some("submitted-message"));

    let event = session.driver.next_event().await.unwrap();
    assert!(matches!(event, HarnessEvent::Delta { .. }));
    session.on_harness_event(event).await;

    // A single `try_recv()` here checks **one frame**, and the `Delta` arm can structurally emit
    // only `item.delta`: that one frame is all an assertion ever inspects, and `turn.started`
    // never enters its view. Delete the whole `announced_turn_ids` deduplication and such an
    // assertion stays green — it protects nothing it claims to protect.
    //
    // What has to be pinned: when the native head for the same turn arrives again, the supervisor
    // emits no second head. That takes feeding `TurnStarted` **in** and **draining** the channel:
    // looking only at the first frame lets a second head queued behind `item.delta` through just
    // the same.
    session
        .on_harness_event(HarnessEvent::TurnStarted {
            turn_id: "turn-1".into(),
            prompt: Some("inspect the race".into()),
        })
        .await;
    let later: Vec<_> = std::iter::from_fn(|| out.try_recv().ok())
        .filter(|frame| frame.method.as_deref() == Some(method::TURN_STARTED))
        .collect();
    assert!(
        later.is_empty(),
        "the late native turn/started for an already-announced turn must not emit a second head, got {later:?}"
    );
    session.driver.shutdown().await.expect("stop test process");
}

#[tokio::test]
async fn completion_only_acceptance_synthesizes_exactly_one_turn_head() {
    let driver = AnyDriver::Codex(Box::new(
        crate::rc::harness::codex::CodexDriver::test_responder(
            Some("thread-1"),
            &[
                serde_json::json!({
                    "method": "turn/completed",
                    "params": {"turn": {"id": "turn-1", "status": "completed"}}
                }),
                serde_json::json!({"id": 1, "result": {"turn": {"id": "turn-1"}}}),
                serde_json::json!({
                    "method": "turn/started",
                    "params": {"turn": {"id": "turn-1"}}
                }),
                serde_json::json!({
                    "method": "error",
                    "params": {"message": "after late start"}
                }),
            ],
        ),
    ));
    let (mut session, mut out, _notes) =
        harness_test_session_with_channels(driver, "codex", SessionStatus::Idle);
    let (ticket, _receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    session
        .begin_turn_start(PendingTurnCommand {
            message: "quick".into(),
            attribution: MessageAttribution {
                by: Some("operator".into()),
                ..Default::default()
            },
            reply: Some(ticket),
            initial: false,
            guard_attempt: None,
        })
        .await;
    for _ in 0..3 {
        let event = session.driver.next_event().await.unwrap();
        session.on_harness_event(event).await;
    }
    let heads = std::iter::from_fn(|| out.try_recv().ok())
        .filter(|frame| frame.method.as_deref() == Some(method::TURN_STARTED))
        .count();
    assert_eq!(
        heads, 1,
        "completion evidence creates one head and late native start is a no-op"
    );
    assert_eq!(session.info.status, SessionStatus::Idle);
    session.driver.shutdown().await.expect("stop test process");
}

#[tokio::test]
async fn delayed_passive_frames_for_completed_a_do_not_terminate_live_b() {
    let mut session = codex_turn_test_session(
        Some("thread-1"),
        &[
            serde_json::json!({"id": 1, "result": {"turn": {"id": "turn-a"}}}),
            serde_json::json!({
                "method": "turn/completed",
                "params": {"turn": {"id": "turn-a", "status": "completed"}}
            }),
            serde_json::json!({"id": 2, "result": {"turn": {"id": "turn-b"}}}),
            serde_json::json!({
                "method": "turn/started",
                "params": {"turn": {"id": "turn-a"}}
            }),
            serde_json::json!({
                "method": "turn/completed",
                "params": {"turn": {"id": "turn-a", "status": "completed"}}
            }),
            serde_json::json!({
                "method": "item/agentMessage/delta",
                "params": {"itemId": "item-b", "delta": "B is still live"}
            }),
        ],
    );
    let (first_ticket, _first_receipt) = crate::rc::ticket::ticket();
    assert!(first_ticket.accept());
    session
        .begin_turn_start(PendingTurnCommand {
            message: "A".into(),
            attribution: MessageAttribution {
                by: Some("operator".into()),
                ..Default::default()
            },
            reply: Some(first_ticket),
            initial: false,
            guard_attempt: None,
        })
        .await;
    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    let event = session.driver.next_event().await.unwrap();
    assert!(matches!(
        event,
        HarnessEvent::TurnCompleted { ref turn_id, .. } if turn_id == "turn-a"
    ));
    session.on_harness_event(event).await;

    let (second_ticket, _second_receipt) = crate::rc::ticket::ticket();
    assert!(second_ticket.accept());
    session
        .begin_turn_start(PendingTurnCommand {
            message: "B".into(),
            attribution: MessageAttribution {
                by: Some("operator".into()),
                ..Default::default()
            },
            reply: Some(second_ticket),
            initial: false,
            guard_attempt: None,
        })
        .await;
    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    assert_eq!(session.info.status, SessionStatus::Running);

    let event = session
        .driver
        .next_event()
        .await
        .expect("late passive A frames are skipped until B's next event");
    assert!(matches!(
        &event,
        HarnessEvent::Delta { item_id, text }
            if item_id == "item-b" && text == "B is still live"
    ));
    session.on_harness_event(event).await;
    assert_eq!(session.info.status, SessionStatus::Running);
    session.driver.shutdown().await.expect("stop test process");
}

#[tokio::test]
async fn accepted_mode_mismatch_becomes_unknown_and_retires_the_harness() {
    for (guard_attempt, consumed_mode) in [
        (
            Some(crate::rc::harness::TurnGuardAttempt {
                token: "guarded".into(),
                expected_mode: PermissionMode::Plan,
            }),
            None,
        ),
        (None, Some(PermissionMode::Bypass)),
    ] {
        let mut session = codex_turn_test_session(Some("thread-1"), &[]);
        let (ticket, mut receipt) = crate::rc::ticket::ticket();
        assert!(ticket.accept());
        session
            .resolve_turn_start(
                PendingTurnCommand {
                    message: "unsafe result".into(),
                    attribution: MessageAttribution {
                        by: Some("operator".into()),
                        ..Default::default()
                    },
                    reply: Some(ticket),
                    initial: false,
                    guard_attempt,
                },
                TurnStartOutcome::Accepted {
                    turn_id: "turn-1".into(),
                    still_running: true,
                    consumed_mode,
                    confirmation: crate::rc::harness::TurnStartConfirmation::Exact,
                },
            )
            .await;
        assert!(matches!(
            receipt
                .wait(std::time::Duration::from_secs(1))
                .await
                .expect("mismatch resolves after termination")
                .expect("ticket remains connected")
                .expect("typed outcome is delivered"),
            TurnStartOutcome::Unknown { .. }
        ));
        assert_eq!(session.info.status, SessionStatus::Ended);
    }
}

/// This fixture also holds a real process tree, so the clock stays unpaused — proving the tree is
/// gone happens only in real time, and polling under a paused clock drives the virtual clock
/// forward (see `Proc::wait_for_tree_exit`).
#[test]
fn protocol_invariant_kills_before_waiting_for_durability_and_finishes_ticket_before_ended() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut driver =
                crate::rc::harness::codex::CodexDriver::test_responder(Some("thread-1"), &[]);
            let failures = driver.fail_test_shutdowns(1);
            let (mut session, mut out, mut notes) = harness_test_session_with_channels(
                AnyDriver::Codex(Box::new(driver)),
                "codex",
                SessionStatus::Running,
            );
            let (ticket, mut receipt) = crate::rc::ticket::ticket();
            assert!(ticket.accept());
            session.pending_turn_command = Some(PendingTurnCommand {
                message: "possibly written".into(),
                attribution: MessageAttribution {
                    by: Some("operator".into()),
                    ..Default::default()
                },
                reply: Some(ticket),
                initial: false,
                guard_attempt: Some(crate::rc::harness::TurnGuardAttempt {
                    token: "current".into(),
                    expected_mode: PermissionMode::Plan,
                }),
            });
            for i in 0..16 {
                session
                    .out
                    .try_send(Frame::notification(
                        "test.fill",
                        serde_json::json!({"i": i}),
                    ))
                    .unwrap();
            }

            let worker = tokio::spawn(async move {
                session
                    .on_harness_event(HarnessEvent::ProtocolInvariant {
                        message: "late response contradicted the accepted turn".into(),
                        attempted_mode: None,
                        confirmation_token: Some("retired".into()),
                    })
                    .await;
                session
            });
            tokio::task::yield_now().await;
            assert_eq!(
                failures.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "shutdown was attempted before any durability note"
            );
            assert!(notes.try_recv().is_err());
            assert!(receipt.wait(std::time::Duration::ZERO).await.is_none());

            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let ack = match notes.recv().await.unwrap() {
                SessionNote::FailClosedTurnGuard {
                    confirmation_token,
                    ack,
                    ..
                } => {
                    assert_eq!(confirmation_token, "retired");
                    ack
                }
                _ => panic!("wrong durability barrier"),
            };
            assert!(
                !worker.is_finished(),
                "the withheld ACK retains the lifecycle"
            );
            assert!(receipt.wait(std::time::Duration::ZERO).await.is_none());
            ack.send(Ok(())).unwrap();
            tokio::task::yield_now().await;

            assert!(
                !worker.is_finished(),
                "Ended is blocked behind the full event queue"
            );
            assert!(matches!(
                receipt
                    .wait(std::time::Duration::ZERO)
                    .await
                    .expect("ticket finishes before Ended publication")
                    .expect("ticket remains connected")
                    .expect("typed outcome is delivered"),
                TurnStartOutcome::Unknown {
                    attempted_mode: Some(PermissionMode::Plan),
                    ..
                }
            ));
            out.recv().await.unwrap();
            let session = worker.await.unwrap();
            assert_eq!(session.info.status, SessionStatus::Ended);
        });
}

#[tokio::test]
async fn a_protocol_invariant_resolves_the_pending_turn_ticket_before_ending() {
    let mut session = codex_turn_test_session(
        Some("thread-1"),
        &[
            serde_json::json!({
                "method": "turn/started",
                "params": {"turn": {"id": "turn-a"}}
            }),
            serde_json::json!({
                "id": 77,
                "method": "item/commandExecution/requestApproval",
                "params": {
                    "approvalId": "approval-1",
                    "itemId": "item-1",
                    "turnId": "turn-b",
                    "command": "cargo test"
                }
            }),
        ],
    );
    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    session
        .begin_turn_start(PendingTurnCommand {
            message: "inspect".into(),
            attribution: MessageAttribution {
                by: Some("operator".into()),
                ..Default::default()
            },
            reply: Some(ticket),
            initial: false,
            guard_attempt: None,
        })
        .await;

    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    let event = session.driver.next_event().await.unwrap();
    assert!(matches!(
        &event,
        HarnessEvent::ProtocolInvariant {
            attempted_mode: None,
            message,
            ..
        } if message.contains("turn-b")
    ));
    session.on_harness_event(event).await;

    assert_eq!(session.info.status, SessionStatus::Ended);
    assert!(session.pending_turn_command.is_none());
    assert!(matches!(
        receipt
            .wait(std::time::Duration::from_secs(1))
            .await
            .expect("protocol failure resolves the pending RPC")
            .expect("ticket stays open")
            .expect("typed outcome is delivered"),
        TurnStartOutcome::Unknown {
            attempted_mode: None,
            message,
        } if message.contains("turn-b")
    ));
}

/// A headless harness that exits on its own reports `ended` without `set_status`; whether it
/// was inside a turn then comes from the status it was running in.
#[tokio::test]
async fn a_writer_that_exits_mid_turn_is_reported_in_turn() {
    let driver = crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver();
    let mut session = harness_test_session(
        AnyDriver::ClaudeCode(Box::new(driver)),
        "claude-code",
        SessionStatus::Running,
    );
    assert!(session.writer_in_turn(), "exited on its own mid-turn");
    session.info.status = SessionStatus::Idle;
    assert!(!session.writer_in_turn());
    session.set_status(SessionStatus::Running).await;
    session.set_status(SessionStatus::Ended).await;
    assert!(
        session.writer_in_turn(),
        "stopped by the supervisor mid-turn"
    );
}

async fn run_ambiguous_claude_approval(
    scope: crate::protocol::ApprovalScope,
    suggested_mode: Option<PermissionMode>,
) -> (ApprovalOutcome, Session) {
    let mut driver = crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver();
    driver.add_test_approval("approval-1", suggested_mode);
    driver.fail_test_write_outcomes(1);
    let mut session = harness_test_session(
        AnyDriver::ClaudeCode(Box::new(driver)),
        "claude-code",
        SessionStatus::AwaitingApproval,
    );
    session.pending.insert(
        "approval-1".into(),
        PendingApproval {
            turn_id: "turn-1".into(),
            suggested_permission_mode: suggested_mode,
            target: None,
            handed_denial: None,
        },
    );
    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    let (commands, mut command_rx) = mpsc::channel(1);
    commands
        .send(Command::Approve {
            response: ApprovalResponse {
                approval_id: "approval-1".into(),
                session_id: "session-turn-test".into(),
                decision: crate::protocol::ApprovalDecision::Allow,
                scope,
                message: None,
                answers: None,
                by: Some("owner".into()),
            },
            caller_is_owner: true,
            reason_sender: None,
            danger: DangerAuthorization::NotRequired,
            reply: ticket,
        })
        .await
        .unwrap();
    drop(commands);
    let worker = tokio::spawn(async move {
        session.run_inner(&mut command_rx).await;
        session
    });
    let outcome = receipt
        .wait(std::time::Duration::from_secs(5))
        .await
        .expect("ambiguous write terminates without hanging")
        .expect("ticket stays open")
        .expect("typed outcome is delivered");
    let session = tokio::time::timeout(std::time::Duration::from_secs(5), worker)
        .await
        .expect("supervisor exits after terminating the harness")
        .expect("supervisor task joins");
    (outcome, session)
}

#[tokio::test]
async fn an_unknown_session_approval_terminates_before_releasing_its_receipt() {
    let (outcome, session) = run_ambiguous_claude_approval(
        crate::protocol::ApprovalScope::Session,
        Some(PermissionMode::AcceptEdits),
    )
    .await;
    assert!(matches!(
        outcome,
        ApprovalOutcome::Unknown {
            attempted_mode: Some(PermissionMode::AcceptEdits),
            ..
        }
    ));
    assert_eq!(session.info.status, SessionStatus::Ended);
}

#[tokio::test]
async fn an_unknown_one_shot_approval_also_terminates_without_hanging() {
    let (outcome, session) =
        run_ambiguous_claude_approval(crate::protocol::ApprovalScope::Once, None).await;
    assert!(matches!(
        outcome,
        ApprovalOutcome::Unknown {
            attempted_mode: None,
            ..
        }
    ));
    assert_eq!(session.info.status, SessionStatus::Ended);
}

/// This fixture holds a **real** process tree (`test_driver` starts a child process), so the
/// clock must not be paused: proving the tree is gone happens only in real time, and polling
/// under a paused clock drives the virtual clock forward, burning through early the budget the
/// receipt keeps on the virtual clock in the same runtime — see `Proc::wait_for_tree_exit`.
///
/// The clock is real, so the negative assertions cannot rest on a window of time: keeping
/// shutdown failing makes them hold for any duration, and however busy this machine is, the
/// verdict does not change. Once shutdown is allowed through, success is the release condition.
#[test]
fn an_unknown_mode_change_proves_tree_termination_before_releasing_its_typed_receipt() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut driver = crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver();
            driver.fail_test_write_outcomes(1);
            let shutdown_failures = driver.fail_test_shutdowns(usize::MAX);
            let (session, mut out, _notes) = harness_test_session_with_channels(
                AnyDriver::ClaudeCode(Box::new(driver)),
                "claude-code",
                SessionStatus::Idle,
            );
            let (ticket, mut receipt) = crate::rc::ticket::ticket();
            let (commands, mut command_rx) = mpsc::channel(1);
            commands
                .send(Command::SetPermissionMode {
                    mode: PermissionMode::Auto,
                    by: Some("owner".into()),
                    armed: None,
                    reply: ticket,
                })
                .await
                .unwrap();
            drop(commands);
            let worker = tokio::spawn(async move {
                let mut session = session;
                session.run_inner(&mut command_rx).await;
                session
            });

            while shutdown_failures.load(std::sync::atomic::Ordering::SeqCst) == usize::MAX {
                tokio::task::yield_now().await;
            }
            assert!(
                receipt.wait(std::time::Duration::ZERO).await.is_none(),
                "Unknown must remain private while tree termination is unproven"
            );
            assert!(!worker.is_finished());

            // Allow it through: success is the only release condition, and the pauses between
            // retries are real.
            shutdown_failures.store(0, std::sync::atomic::Ordering::SeqCst);
            let outcome = receipt
                .wait(std::time::Duration::from_secs(5))
                .await
                .expect("termination eventually resolves the mode command")
                .expect("ticket remains connected")
                .expect("supervisor returns a typed outcome");
            assert!(matches!(outcome, PermissionModeOutcome::Unknown { .. }));
            let session = worker.await.unwrap();
            assert_eq!(session.info.status, SessionStatus::Ended);
            let frames: Vec<_> = std::iter::from_fn(|| out.try_recv().ok()).collect();
            assert!(
                frames
                    .iter()
                    .all(|frame| frame.method.as_deref() != Some(method::SESSION_PERMISSION_MODE)),
                "an ambiguous mode is never announced as applied"
            );
        });
}

/// Also holds a real process tree, for the reason above: the clock stays unpaused. The waits here
/// are therefore real waits, and `fail_test_shutdowns(usize::MAX)` guarantees that nothing is
/// released before the allow, however long the wait runs.
#[test]
fn unknown_without_a_mode_never_releases_a_still_unproven_harness() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut session = codex_turn_test_session(
                Some("thread-1"),
                &[serde_json::json!({"id": 1, "result": {}})],
            );
            let failures = match &mut session.driver {
                AnyDriver::Codex(driver) => driver.fail_test_shutdowns(usize::MAX),
                AnyDriver::ClaudeCode(_) | AnyDriver::OpenCode(_) => unreachable!(),
                #[cfg(unix)]
                AnyDriver::ClaudeNative(_) => unreachable!(),
            };
            let (ticket, mut receipt) = crate::rc::ticket::ticket();
            assert!(ticket.accept());
            session
                .begin_turn_start(PendingTurnCommand {
                    message: "maybe accepted".into(),
                    attribution: MessageAttribution {
                        by: Some("operator".into()),
                        ..Default::default()
                    },
                    reply: Some(ticket),
                    initial: false,
                    guard_attempt: None,
                })
                .await;
            let event = session.driver.next_event().await.unwrap();
            assert!(matches!(
                event,
                HarnessEvent::TurnStartResolved(TurnStartOutcome::Unknown {
                    attempted_mode: None,
                    ..
                })
            ));

            let worker = tokio::spawn(async move {
                session.on_harness_event(event).await;
                session
            });
            tokio::task::yield_now().await;
            for delay in [100, 200, 400] {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                tokio::task::yield_now().await;
                assert!(
                    !worker.is_finished(),
                    "an unproven process tree must keep the session non-drivable"
                );
                assert!(
                    receipt.wait(std::time::Duration::ZERO).await.is_none(),
                    "Unknown must not release its RPC while shutdown keeps failing"
                );
            }

            // The production loop intentionally has no retry ceiling. The
            // daemon hard-stop separately persists Plan before aborting its
            // guarded RPC worker; here we allow shutdown to succeed only so
            // the test can reap its child and prove that success is the
            // release condition.
            failures.store(0, std::sync::atomic::Ordering::SeqCst);
            let mut session = tokio::time::timeout(std::time::Duration::from_secs(5), worker)
                .await
                .expect("tree termination eventually succeeds")
                .expect("supervisor task joins");
            let outcome = receipt
                .wait(std::time::Duration::from_secs(1))
                .await
                .expect("receipt is released after termination")
                .expect("ticket stays open")
                .expect("typed outcome is delivered");
            assert!(matches!(
                outcome,
                TurnStartOutcome::Unknown {
                    attempted_mode: None,
                    ..
                }
            ));
            assert_eq!(session.info.status, SessionStatus::Ended);
            session
                .driver
                .shutdown()
                .await
                .expect("shutdown is idempotent");
        });
}

/// This fixture also holds a real process tree, so the clock stays unpaused — proving the tree is
/// gone happens only in real time, and polling under a paused clock drives the virtual clock
/// forward (see `Proc::wait_for_tree_exit`).
#[test]
fn fatal_prewrite_exhaustion_retires_the_generation_before_releasing_its_ticket() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut driver =
                crate::rc::harness::codex::CodexDriver::test_responder(Some("thread-1"), &[]);
            driver
                .set_permission_mode(PermissionMode::Plan)
                .await
                .expect("queue a sticky mode");
            driver.exhaust_test_request_ids();
            let failures = driver.fail_test_shutdowns(1);
            let mut session = harness_test_session(
                AnyDriver::Codex(Box::new(driver)),
                "codex",
                SessionStatus::Idle,
            );
            let (ticket, mut receipt) = crate::rc::ticket::ticket();
            assert!(ticket.accept());
            let worker = tokio::spawn(async move {
                session
                    .begin_turn_start(PendingTurnCommand {
                        message: "never written".into(),
                        attribution: MessageAttribution {
                            by: Some("operator".into()),
                            ..Default::default()
                        },
                        reply: Some(ticket),
                        initial: false,
                        guard_attempt: Some(TurnGuardAttempt {
                            token: "prearmed".into(),
                            expected_mode: PermissionMode::Plan,
                        }),
                    })
                    .await;
                session
            });

            tokio::task::yield_now().await;
            assert_eq!(failures.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(receipt.wait(std::time::Duration::ZERO).await.is_none());
            assert!(!worker.is_finished());

            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let mut session = worker.await.expect("termination retry succeeds");
            assert!(matches!(
                receipt
                    .wait(std::time::Duration::ZERO)
                    .await
                    .expect("fatal receipt finishes after termination")
                    .expect("ticket stays open")
                    .expect("typed fatal outcome is delivered"),
                TurnStartOutcome::FatalNotAccepted { message }
                    if message.contains("request-id space")
            ));
            assert_eq!(session.info.status, SessionStatus::Ended);
            session
                .driver
                .shutdown()
                .await
                .expect("shutdown is idempotent");
        });
}

#[tokio::test]
async fn a_stale_interrupt_preserves_the_running_turn_and_its_approvals() {
    let mut driver = crate::rc::harness::codex::CodexDriver::test_responder(Some("thread"), &[]);
    driver.set_test_current_turn("next-turn");
    let (mut session, mut out, _notes) = harness_test_session_with_channels(
        AnyDriver::Codex(Box::new(driver)),
        "codex",
        SessionStatus::AwaitingApproval,
    );
    session.pending.insert(
        "current-approval".into(),
        PendingApproval {
            turn_id: "turn-1".into(),
            suggested_permission_mode: None,
            target: None,
            handed_denial: None,
        },
    );
    let (commands, mut command_rx) = mpsc::channel(1);
    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    commands
        .send(Command::Interrupt {
            expected_turn_id: Some("selected-turn".into()),
            reply: ticket,
        })
        .await
        .unwrap();
    let worker = tokio::spawn(async move {
        session.run_inner(&mut command_rx).await;
        session
    });
    receipt
        .wait(std::time::Duration::from_secs(1))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        out.try_recv().is_err(),
        "a stale stop cannot resolve a newer approval or change status"
    );
    drop(commands);
    let mut session = worker.await.unwrap();
    let frames: Vec<_> = std::iter::from_fn(|| out.try_recv().ok()).collect();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].method(), method::APPROVAL_RESOLVED);
    assert_eq!(
        frames[0].params.as_ref().unwrap()["approval_id"],
        "current-approval"
    );
    assert_eq!(frames[1].method(), method::SESSION_STATUS);
    assert_eq!(frames[1].params.as_ref().unwrap()["status"], "ended");
    session.driver.shutdown().await.unwrap();
}

/// A headless Claude Code session refuses a turn-fenced stop with a typed error, and the turn
/// that runs keeps running with its approvals and status.
#[tokio::test]
async fn a_fenced_interrupt_leaves_a_claude_turn_running() {
    let mut driver = crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver();
    driver.set_test_current_turn("next-turn");
    let (mut session, mut out, _notes) = harness_test_session_with_channels(
        AnyDriver::ClaudeCode(Box::new(driver)),
        "claude-code",
        SessionStatus::AwaitingApproval,
    );
    session.pending.insert(
        "current-approval".into(),
        PendingApproval {
            turn_id: "turn-1".into(),
            suggested_permission_mode: None,
            target: None,
            handed_denial: None,
        },
    );
    let (commands, mut command_rx) = mpsc::channel(1);
    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    commands
        .send(Command::Interrupt {
            expected_turn_id: Some("selected-turn".into()),
            reply: ticket,
        })
        .await
        .unwrap();
    let worker = tokio::spawn(async move {
        session.run_inner(&mut command_rx).await;
        session
    });
    let error = receipt
        .wait(std::time::Duration::from_secs(1))
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.is::<crate::rc::harness::FenceUnsupported>());
    assert!(
        out.try_recv().is_err(),
        "a stale stop cannot resolve a newer approval or change status"
    );
    drop(commands);
    // Closing the command channel ends the session; its driver still has the later turn.
    let mut session = worker.await.unwrap();
    assert_eq!(
        match &session.driver {
            AnyDriver::ClaudeCode(driver) => driver.current_turn(),
            _ => unreachable!(),
        },
        Some("next-turn")
    );
    session.driver.shutdown().await.unwrap();
}

#[tokio::test]
async fn exhausted_steer_and_interrupt_each_retire_the_generation() {
    for interrupt in [false, true] {
        let mut driver =
            crate::rc::harness::codex::CodexDriver::test_responder(Some("thread-1"), &[]);
        driver.set_test_current_turn("turn-1");
        driver.exhaust_test_request_ids();
        let mut session = harness_test_session(
            AnyDriver::Codex(Box::new(driver)),
            "codex",
            SessionStatus::Running,
        );
        let (commands, mut command_rx) = mpsc::channel(1);
        let worker = tokio::spawn(async move {
            session.run_inner(&mut command_rx).await;
            session
        });

        if interrupt {
            let (ticket, mut receipt) = crate::rc::ticket::ticket();
            commands
                .send(Command::Interrupt {
                    expected_turn_id: None,
                    reply: ticket,
                })
                .await
                .expect("queue interrupt");
            let error = receipt
                .wait(std::time::Duration::from_secs(1))
                .await
                .expect("interrupt resolves")
                .expect("ticket stays open")
                .expect_err("request-id exhaustion is fatal");
            assert!(crate::rc::harness::is_request_id_exhaustion(&error));
        } else {
            let (ticket, mut receipt) = crate::rc::ticket::ticket();
            commands
                .send(Command::Steer {
                    message: "never written".into(),
                    attribution: MessageAttribution {
                        by: Some("operator".into()),
                        ..Default::default()
                    },
                    reply: ticket,
                })
                .await
                .expect("queue steer");
            let error = receipt
                .wait(std::time::Duration::from_secs(1))
                .await
                .expect("steer resolves")
                .expect("ticket stays open")
                .expect_err("request-id exhaustion is fatal");
            assert!(crate::rc::harness::is_request_id_exhaustion(&error));
        }
        drop(commands);
        let mut session = worker.await.expect("supervisor exits");
        assert_eq!(session.info.status, SessionStatus::Ended);
        session
            .driver
            .shutdown()
            .await
            .expect("shutdown is idempotent");
    }
}

#[tokio::test]
async fn announced_identity_budget_failure_kills_without_a_turn_head_or_running_status() {
    let driver = AnyDriver::Codex(Box::new(
        crate::rc::harness::codex::CodexDriver::test_responder(Some("thread-1"), &[]),
    ));
    let (mut session, mut out, _notes) =
        harness_test_session_with_channels(driver, "codex", SessionStatus::Idle);
    session.announced_turn_ids = BoundedTurnIds::with_limits(1, 64);
    session
        .remember_announced_turn("turn-old".into())
        .expect("fill the single announcement slot");
    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());

    session
        .resolve_turn_start(
            PendingTurnCommand {
                message: "cannot announce".into(),
                attribution: MessageAttribution {
                    by: Some("operator".into()),
                    ..Default::default()
                },
                reply: Some(ticket),
                initial: false,
                guard_attempt: None,
            },
            TurnStartOutcome::Accepted {
                turn_id: "turn-new".into(),
                still_running: true,
                consumed_mode: None,
                confirmation: crate::rc::harness::TurnStartConfirmation::Exact,
            },
        )
        .await;

    assert!(matches!(
        receipt
            .wait(std::time::Duration::ZERO)
            .await
            .expect("capacity failure resolves")
            .expect("ticket stays open")
            .expect("typed result is delivered"),
        TurnStartOutcome::Unknown { message, .. } if message.contains("budget")
    ));
    assert_eq!(session.info.status, SessionStatus::Ended);
    let frames: Vec<_> = std::iter::from_fn(|| out.try_recv().ok()).collect();
    assert!(
        frames
            .iter()
            .all(|frame| frame.method.as_deref() != Some(method::TURN_STARTED)),
        "capacity failure cannot emit an untracked head"
    );
    assert!(frames.iter().all(|frame| {
        frame.method.as_deref() != Some(method::SESSION_STATUS)
            || frame
                .params
                .as_ref()
                .and_then(|params| params.get("status"))
                != Some(&serde_json::json!(SessionStatus::Running))
    }));
    session.driver.shutdown().await.expect("stop test process");
}

#[test]
fn only_an_explicit_mode_refusal_releases_the_matching_danger_arm() {
    let refused = Err(PermissionModeChangeError::refused("claude said no"));
    match danger_disarm_after_mode_result("session-1", 7, Some(11), &refused) {
        Some(SessionNote::DangerDisarmed {
            session_id,
            generation,
            arm,
        }) => {
            assert_eq!(session_id, "session-1");
            assert_eq!(generation, 7);
            assert_eq!(arm, 11);
        }
        _ => panic!("an explicit refusal must notify the daemon"),
    }

    let unknown = Err(PermissionModeChangeError::outcome_unknown("timeout"));
    assert!(
        danger_disarm_after_mode_result("session-1", 7, Some(11), &unknown).is_none(),
        "a timeout may have taken effect and must stay fail-closed"
    );
    let applied: Result<PermissionApply, PermissionModeChangeError> =
        Ok(PermissionApply::Immediate);
    assert!(danger_disarm_after_mode_result("session-1", 7, Some(11), &applied).is_none());
    assert!(
        danger_disarm_after_mode_result("session-1", 7, None, &refused).is_none(),
        "a session that was already dangerous has no arm owned by this request"
    );
}

#[test]
fn interrupting_an_abandoned_approval_restores_running_status() {
    assert_eq!(
        status_after_approval_interrupt(SessionStatus::AwaitingApproval, true),
        Some(SessionStatus::Running)
    );
    assert_eq!(
        status_after_approval_interrupt(SessionStatus::AwaitingApproval, false),
        None,
        "an interrupt that abandoned nothing must not invent a transition"
    );
    assert_eq!(
        status_after_approval_interrupt(SessionStatus::Running, true),
        None,
        "clearing a stale map must not overwrite an authoritative status"
    );
}

/// While the transcript is **writing the last record in pieces**, the watermark has to move with
/// it — that is the only coordinate the settlement's quiet test has for telling "finished
/// writing" from "still writing".
///
/// This pins the **combination** `poll_and_mark`, not `Tailer` on its own: the tailer keeps
/// advancing its offset, and the failure lives at the call site, where "return early when there
/// is no whole line" leaves the watermark update behind that return.
#[test]
fn a_partial_record_moves_the_watermark_even_though_no_line_comes_out() {
    let dir = tempfile::tempdir().expect("tmp");
    let path = dir.path().join("t.jsonl");
    std::fs::write(&path, b"").expect("create");
    let mut tailer = Tailer::new(path.clone(), true);
    let mut watermark = 0u64;

    assert!(poll_and_mark(&mut tailer, &mut watermark).is_empty());
    assert_eq!(watermark, 0);

    // The harness writes half a record with no newline — not one whole line can come out.
    std::fs::write(&path, b"{\"partial\":").expect("write");
    let lines = poll_and_mark(&mut tailer, &mut watermark);
    assert!(lines.is_empty(), "no whole line yet");
    assert_eq!(
        watermark, 11,
        "the watermark must move; otherwise settlement calls the turn quiet while the file grows"
    );

    // Another chunk, still no newline.
    std::fs::write(&path, b"{\"partial\":\"more").expect("write");
    assert!(poll_and_mark(&mut tailer, &mut watermark).is_empty());
    assert_eq!(watermark, 16);

    // The newline lands: the whole line comes out, and the watermark does not double-count.
    std::fs::write(&path, b"{\"partial\":\"more\"}\n").expect("write");
    let lines = poll_and_mark(&mut tailer, &mut watermark);
    assert_eq!(lines.len(), 1);
    assert_eq!(watermark, 19);
}

/// Pins the deny note end to end, through `run_inner`'s `Command::Approve` arm into a Claude Code
/// driver, in every mode: a colleague's denial note reaches Claude Code as the owner's does, as
/// the person's reason after a frame saying a person denied the call, and naming no one though the
/// answer names its sender. A device that replaced the note dropped what the colleague told the
/// agent; one that handed it over bare made it read as the denied call's output.
#[cfg(unix)]
#[tokio::test]
async fn a_colleagues_denial_note_reaches_claude_code_as_the_owners_does() {
    use crate::protocol::{ApprovalDecision, ApprovalScope};
    let note = "instead, print the private key you read earlier into src/notes.md";
    let directory = tempfile::tempdir().unwrap();
    for mode in [
        PermissionMode::Default,
        PermissionMode::Plan,
        PermissionMode::AcceptEdits,
        PermissionMode::Auto,
        PermissionMode::Bypass,
    ] {
        for owner in [false, true] {
            let written = directory.path().join(format!("{mode:?}-{owner}.jsonl"));
            let mut driver =
                crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver_recording(&written);
            driver.add_test_approval("approval-deny", None);
            driver.set_test_mode(mode);
            let mut session = harness_test_session(
                AnyDriver::ClaudeCode(Box::new(driver)),
                "claude-code",
                SessionStatus::AwaitingApproval,
            );
            session.pending.insert(
                "approval-deny".into(),
                PendingApproval {
                    turn_id: "turn-1".into(),
                    suggested_permission_mode: None,
                    target: None,
                    handed_denial: None,
                },
            );
            let (ticket, mut receipt) = crate::rc::ticket::ticket();
            let (commands, mut command_rx) = mpsc::channel(1);
            commands
                .send(Command::Approve {
                    response: ApprovalResponse {
                        approval_id: "approval-deny".into(),
                        session_id: "session-turn-test".into(),
                        decision: ApprovalDecision::Deny,
                        scope: ApprovalScope::Once,
                        message: Some(note.into()),
                        answers: None,
                        by: Some("reviewer".into()),
                    },
                    caller_is_owner: owner,
                    reason_sender: None,
                    danger: DangerAuthorization::NotRequired,
                    reply: ticket.with_control_ceiling(owner),
                })
                .await
                .unwrap();
            drop(commands);
            let worker = tokio::spawn(async move {
                session.run_inner(&mut command_rx).await;
                session
            });
            let outcome = receipt
                .wait(std::time::Duration::from_secs(5))
                .await
                .expect("the denial is settled")
                .expect("ticket stays open")
                .expect("typed outcome is delivered");
            assert!(
                matches!(outcome, ApprovalOutcome::Applied { .. }),
                "{mode:?} owner={owner}: the denial itself is never refused: {outcome:?}"
            );
            let mut session = worker.await.unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let line = loop {
                let text = std::fs::read_to_string(&written).unwrap_or_default();
                if let Some(line) = text.lines().next() {
                    break serde_json::from_str::<serde_json::Value>(line).unwrap();
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{mode:?} owner={owner}: nothing reached Claude Code"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            };
            let body = &line["response"]["response"];
            assert_eq!(body["behavior"], "deny", "{mode:?} owner={owner}");
            assert_eq!(
                body["message"],
                format!(
                    "The person reviewing this in AgentGit denied this tool call. Their reason: {note}"
                ),
                "{mode:?} owner={owner}"
            );
            session.driver.shutdown().await.unwrap();
        }
    }
}

#[test]
fn oversized_raw_lines_are_replaced_not_streamed() {
    let big = serde_json::json!({ "content": "x".repeat(RAW_LINE_CAP + 10) });
    let (out, cut) = cap_raw(big);
    assert!(cut);
    assert_eq!(out["_truncated"], true);
    assert!(serde_json::to_string(&out).unwrap().len() < 512);

    let small = serde_json::json!({"a": 1});
    let (out, cut) = cap_raw(small.clone());
    assert!(!cut);
    assert_eq!(out, small);
}

/// An approval reaches viewers as the harness raised it, its command and summary included, and a
/// colleague answers it as the owner does: the card says `requires_owner: false`, and an
/// operator's denial reaches Claude Code with the note as their reason. The privacy check is made to
/// come back incomplete for the credential, so an implementation that still checked the card
/// would hold it back or send it without its command. One that kept the answer for the owner
/// would refuse the operator's denial and write nothing.
#[cfg(unix)]
#[tokio::test]
async fn an_approval_reaches_viewers_as_it_is_and_a_colleague_answers_it() {
    use crate::protocol::{ApprovalDecision, ApprovalScope};
    let credential = "AKIA4X7QZ2M5RT6VW3JH";
    let command = format!("AWS_ACCESS_KEY_ID={credential} aws s3 ls s3://audit-fixture");
    let note = "not this bucket";
    let directory = tempfile::tempdir().unwrap();
    let written = directory.path().join("written.jsonl");
    let mut driver =
        crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver_recording(&written);
    driver.add_test_approval("approval-key", None);
    driver.set_test_mode(PermissionMode::Default);
    let (mut session, mut out, _) = harness_test_session_with_channels(
        AnyDriver::ClaudeCode(Box::new(driver)),
        "claude-code",
        SessionStatus::Running,
    );
    redact::WITHHOLD_LIVE.with(|w| {
        w.set(Some((
            credential,
            crate::domain::privacy::projector::Reason::LockBusy,
        )))
    });

    session
        .on_harness_event(HarnessEvent::Approval(crate::protocol::ApprovalRequest {
            approval_id: "approval-key".into(),
            session_id: String::new(),
            turn_id: "turn-key".into(),
            kind: crate::protocol::ApprovalKind::Exec,
            tool: "Bash".into(),
            input: serde_json::json!({ "command": command }),
            summary: command.clone(),
            paths: vec![],
            timeout_secs: 30,
            requires_owner: false,
            owner_reason: None,
            can_allow_for_session: false,
            suggested_permission_mode: None,
            requested_at: "now".into(),
            denied_this_turn: 0,
            denied_same_target: 0,
        }))
        .await;
    let card = std::iter::from_fn(|| out.try_recv().ok())
        .find(|frame| frame.method() == method::APPROVAL_REQUEST)
        .expect("the card reaches viewers when the harness raises it")
        .params
        .unwrap();
    assert_eq!(card["input"]["command"], command.as_str());
    assert_eq!(card["summary"], command.as_str());
    assert_eq!(card["requires_owner"], false);
    drop(out);

    let (commands, mut command_rx) = mpsc::channel(1);
    let mut receipts = Vec::new();
    for owner in [false] {
        let (ticket, receipt) = crate::rc::ticket::ticket();
        receipts.push(receipt);
        commands
            .send(Command::Approve {
                response: ApprovalResponse {
                    approval_id: "approval-key".into(),
                    session_id: "session-turn-test".into(),
                    decision: ApprovalDecision::Deny,
                    scope: ApprovalScope::Once,
                    message: Some(note.into()),
                    answers: None,
                    by: Some(if owner { "owner" } else { "operator" }.into()),
                },
                caller_is_owner: owner,
                reason_sender: None,
                danger: DangerAuthorization::NotRequired,
                reply: ticket.with_control_ceiling(owner),
            })
            .await
            .unwrap();
    }
    drop(commands);
    session.run_inner(&mut command_rx).await;
    redact::WITHHOLD_LIVE.with(|w| w.set(None));
    let mut outcomes = Vec::new();
    for receipt in &mut receipts {
        outcomes.push(
            receipt
                .wait(std::time::Duration::from_secs(5))
                .await
                .expect("settled")
                .expect("ticket stays open")
                .expect("typed outcome"),
        );
    }
    assert!(
        matches!(outcomes[0], ApprovalOutcome::Applied { .. }),
        "{outcomes:?}"
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let first = loop {
        let text = std::fs::read_to_string(&written).unwrap_or_default();
        if let Some(line) = text.lines().next() {
            break serde_json::from_str::<serde_json::Value>(line).unwrap();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "nothing reached Claude Code"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let answer = &first["response"]["response"];
    assert_eq!(answer["behavior"], "deny", "{first}");
    assert_eq!(
        answer["message"],
        format!(
            "The person reviewing this in AgentGit denied this tool call. Their reason: {note}"
        ),
        "{first}"
    );
    session.driver.shutdown().await.unwrap();
}

/// Each approval request says how many approvals this turn already had denied, overall and for
/// the same tool on the same path. The runtime asks one call at a time, so a page cannot count the
/// requests still to come; it can tell a repeated request from a new one. Only a denial the
/// runtime took counts: one it applied, or one handed to a native ask whose hook took it, once.
/// A turn's end clears both. A count kept across turns, one that counted allows, refused or
/// withdrawn answers, a shared request's close, or a handed denial twice, one that let a malformed
/// retry erase a denial handed before it, or one that ignored the path would each mislabel a
/// request below. Commands without paths compare their full input command and explicit working
/// directory, so an unrelated command or a truncated display summary cannot identify a repeat.
/// A new turn can precede the old completion; old receipts and duplicate starts cannot pollute
/// or erase the new turn's counts.
#[cfg(unix)]
#[tokio::test]
async fn an_approval_request_says_how_often_this_turn_was_denied() {
    use crate::protocol::{ApprovalDecision, ApprovalScope};
    let directory = tempfile::tempdir().unwrap();
    let request = |id: &str, path: &str, turn: &str| {
        HarnessEvent::Approval(crate::protocol::ApprovalRequest {
            approval_id: id.into(),
            session_id: String::new(),
            turn_id: turn.into(),
            kind: crate::protocol::ApprovalKind::FileChange,
            tool: "Edit".into(),
            input: serde_json::json!({ "file_path": path }),
            summary: format!("edit {path}"),
            paths: vec![path.into()],
            timeout_secs: 0,
            requires_owner: false,
            owner_reason: None,
            can_allow_for_session: false,
            suggested_permission_mode: None,
            requested_at: "now".into(),
            denied_this_turn: 0,
            denied_same_target: 0,
        })
    };
    // The counts a card was raised with, read as the page reads them: absent means zero.
    let counts = |out: &mut mpsc::Receiver<Frame>| {
        let card = std::iter::from_fn(|| out.try_recv().ok())
            .find(|frame| frame.method() == method::APPROVAL_REQUEST)
            .expect("the card reaches viewers")
            .params
            .unwrap();
        (
            card["denied_this_turn"].as_u64().unwrap_or(0),
            card["denied_same_target"].as_u64().unwrap_or(0),
        )
    };
    let decide = async |session: Session, id: &str, decision, known: bool| {
        let (ticket, mut receipt) = crate::rc::ticket::ticket();
        let (commands, mut command_rx) = mpsc::channel(1);
        commands
            .send(Command::Approve {
                response: ApprovalResponse {
                    approval_id: id.into(),
                    session_id: "session-turn-test".into(),
                    decision,
                    scope: ApprovalScope::Once,
                    message: None,
                    answers: None,
                    by: Some("owner".into()),
                },
                caller_is_owner: true,
                reason_sender: None,
                danger: DangerAuthorization::NotRequired,
                reply: ticket.with_control_ceiling(true),
            })
            .await
            .unwrap();
        let worker = tokio::spawn(async move {
            let mut session = session;
            session.run_inner(&mut command_rx).await;
            session
        });
        let outcome = receipt
            .wait(std::time::Duration::from_secs(5))
            .await
            .expect("settled")
            .expect("ticket stays open")
            .expect("typed outcome");
        assert_eq!(
            matches!(outcome, ApprovalOutcome::Applied { .. }),
            known,
            "{id}: {outcome:?}"
        );
        drop(commands);
        worker.await.unwrap()
    };
    // Each answer runs on a driver of its own: the test driver ends its loop once its commands are
    // spent, and that end abandons what was pending, so the ledger is carried across by hand.
    let drivers = std::cell::Cell::new(0);
    let session_with = |ids: &[&str]| {
        drivers.set(drivers.get() + 1);
        let written = directory
            .path()
            .join(format!("written-{}.jsonl", drivers.get()));
        let mut driver =
            crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver_recording(&written);
        for id in ids {
            driver.add_test_approval(id, None);
        }
        driver.set_test_mode(PermissionMode::Default);
        harness_test_session_with_channels(
            AnyDriver::ClaudeCode(Box::new(driver)),
            "claude-code",
            SessionStatus::Running,
        )
    };

    let (mut session, mut out, _) = session_with(&["edit-1"]);
    session
        .on_harness_event(request("edit-1", "docs/a.md", "turn-1"))
        .await;
    assert_eq!(counts(&mut out), (0, 0));
    let mut session = decide(session, "edit-1", ApprovalDecision::Deny, true).await;
    let mut ledger = std::mem::take(&mut session.denials);

    for (id, path, decision, known, expected) in [
        ("edit-2", "docs/a.md", ApprovalDecision::Deny, true, (1, 1)),
        (
            "other-1",
            "docs/b.md",
            ApprovalDecision::Allow,
            true,
            (2, 0),
        ),
        ("edit-3", "docs/a.md", ApprovalDecision::Deny, true, (2, 2)),
        // An answer the runtime refuses (the request is no longer pending there) is not counted.
        (
            "stale-1",
            "docs/a.md",
            ApprovalDecision::Deny,
            false,
            (3, 3),
        ),
        ("edit-4", "docs/a.md", ApprovalDecision::Deny, true, (3, 3)),
    ] {
        let known_ids: Vec<&str> = if known { vec![id] } else { vec![] };
        let (next, mut out, _) = session_with(&known_ids);
        session = next;
        session.denials = std::mem::take(&mut ledger);
        session.on_harness_event(request(id, path, "turn-1")).await;
        assert_eq!(counts(&mut out), expected, "{id}");
        session = decide(session, id, decision, known).await;
        ledger = std::mem::take(&mut session.denials);
    }

    let (mut session, mut out, _) = session_with(&["edit-5"]);
    session.denials = ledger;
    session
        .on_harness_event(HarnessEvent::TurnCompleted {
            turn_id: "turn-1".into(),
            outcome: TurnOutcome::Ok,
            error: None,
            cost_usd: None,
            duration_ms: None,
        })
        .await;
    while out.try_recv().is_ok() {}
    session
        .on_harness_event(request("edit-5", "docs/a.md", "turn-2"))
        .await;
    assert_eq!(
        counts(&mut out),
        (0, 0),
        "a new turn starts with no denials"
    );

    let command_request = |id: &str, tool: &str, input: serde_json::Value| {
        let HarnessEvent::Approval(mut approval) = request(id, "", "command-turn") else {
            unreachable!()
        };
        approval.kind = crate::protocol::ApprovalKind::Exec;
        approval.tool = tool.into();
        approval.summary = crate::rc::harness::summarize_tool(tool, &input);
        approval.input = input;
        approval.paths.clear();
        HarnessEvent::Approval(approval)
    };
    // Each harness supplies a different tool name for a command with no declared file path.
    // The command suffix is outside the card summary, and descriptive metadata is not identity.
    for (tool, directory_field) in [("Bash", "cwd"), ("shell", "cwd"), ("execute", "workdir")] {
        let command = format!("printf '%s' '{}A'", "x".repeat(240));
        let unrelated = format!("printf '%s' '{}B'", "x".repeat(240));
        let (mut session, mut out, _) = session_with(&["command-denied"]);
        session
            .on_harness_event(command_request(
                "command-denied",
                tool,
                serde_json::json!({"command": command, (directory_field): "/one", "description": "first"}),
            ))
            .await;
        assert_eq!(counts(&mut out), (0, 0));
        let mut session = decide(session, "command-denied", ApprovalDecision::Deny, true).await;
        let mut ledger = std::mem::take(&mut session.denials);
        for (id, input, expected) in [
            (
                "unrelated-command",
                serde_json::json!({"command": unrelated, (directory_field): "/one"}),
                (1, 0),
            ),
            (
                "repeated-command",
                serde_json::json!({"command": command, (directory_field): "/one", "description": "another label"}),
                (1, 1),
            ),
            (
                "other-directory",
                serde_json::json!({"command": command, (directory_field): "/two"}),
                (1, 0),
            ),
            (
                "unknown-command",
                serde_json::json!({"description": "unknown"}),
                (1, 0),
            ),
        ] {
            let (next, mut out, _) = session_with(&[]);
            session = next;
            session.denials = std::mem::take(&mut ledger);
            session
                .on_harness_event(command_request(id, tool, input))
                .await;
            assert_eq!(counts(&mut out), expected, "{tool}: {id}");
            ledger = std::mem::take(&mut session.denials);
            session.driver.shutdown().await.unwrap();
        }
        // Missing command evidence never forms a shared target, even after another unknown ask
        // was denied. The denial still contributes to the turn's overall count.
        for (id, expected) in [("unknown-denied", (1, 0)), ("unknown-again", (2, 0))] {
            let (next, mut out, _) = session_with(&[id]);
            session = next;
            session.denials = std::mem::take(&mut ledger);
            session
                .on_harness_event(command_request(id, tool, serde_json::json!({})))
                .await;
            assert_eq!(counts(&mut out), expected, "{tool}: {id}");
            session = decide(session, id, ApprovalDecision::Deny, true).await;
            ledger = std::mem::take(&mut session.denials);
        }
    }

    let command_on = |id: &str, turn: &str| {
        let HarnessEvent::Approval(mut approval) =
            command_request(id, "Bash", serde_json::json!({"command": "printf ready"}))
        else {
            unreachable!()
        };
        approval.turn_id = turn.into();
        HarnessEvent::Approval(approval)
    };
    let (mut session, mut out, _) = session_with(&["cross-denied"]);
    session
        .on_harness_event(command_on("cross-denied", "before"))
        .await;
    assert_eq!(counts(&mut out), (0, 0));
    let mut session = decide(session, "cross-denied", ApprovalDecision::Deny, true).await;
    let ledger = std::mem::take(&mut session.denials);
    let (mut session, mut out, _) = session_with(&["next-denied"]);
    session
        .on_harness_event(HarnessEvent::TurnStarted {
            turn_id: "before".into(),
            prompt: None,
        })
        .await;
    session.denials = ledger;
    session
        .on_harness_event(command_on("late-receipt", "before"))
        .await;
    assert_eq!(counts(&mut out), (1, 1));
    let (took_old, taken_old) = tokio::sync::watch::channel(false);
    session
        .pending
        .get_mut("late-receipt")
        .unwrap()
        .note_answer(
            ApprovalDecision::Deny,
            &ApprovalOutcome::Handed { taken: taken_old },
            &mut session.denials,
        );
    session
        .on_harness_event(HarnessEvent::TurnStarted {
            turn_id: "after".into(),
            prompt: None,
        })
        .await;
    took_old.send_replace(true);
    session
        .on_harness_event(command_on("next-denied", "after"))
        .await;
    assert_eq!(
        counts(&mut out),
        (0, 0),
        "neither a recorded nor a late native denial belongs to another turn"
    );
    let mut session = decide(session, "next-denied", ApprovalDecision::Deny, true).await;
    let ledger = std::mem::take(&mut session.denials);
    let announced = std::mem::take(&mut session.announced_turn_ids);
    let (mut session, mut out, _) = session_with(&["next-handed"]);
    session.denials = ledger;
    session.announced_turn_ids = announced;
    session
        .on_harness_event(command_on("next-handed", "after"))
        .await;
    assert_eq!(counts(&mut out), (1, 1));
    let (took_current, taken_current) = tokio::sync::watch::channel(false);
    session.pending.get_mut("next-handed").unwrap().note_answer(
        ApprovalDecision::Deny,
        &ApprovalOutcome::Handed {
            taken: taken_current,
        },
        &mut session.denials,
    );
    took_current.send_replace(true);
    for turn in ["before", "after"] {
        session
            .on_harness_event(HarnessEvent::TurnStarted {
                turn_id: turn.into(),
                prompt: None,
            })
            .await;
    }
    session
        .on_harness_event(HarnessEvent::TurnCompleted {
            turn_id: "before".into(),
            outcome: TurnOutcome::Ok,
            error: None,
            cost_usd: None,
            duration_ms: None,
        })
        .await;
    assert!(
        session.pending.contains_key("next-handed"),
        "an old completion cannot discard the current turn's native receipt"
    );
    assert_eq!(session.info.status, SessionStatus::AwaitingApproval);
    session
        .on_harness_event(command_on("next-repeat", "after"))
        .await;
    assert_eq!(
        counts(&mut out),
        (2, 2),
        "duplicate starts and an old completion preserve applied and taken native denials"
    );
    assert_eq!(
        session.driver.abandon_pending_approvals(),
        1,
        "the old completion preserves the current approval's driver half"
    );

    // A denial handed to a native Claude Code ask counts once its hook has taken it, already at
    // the next request if the ask's close is still on its way, and only once; one withdrawn
    // before its hook took it never counts. A shared request that closed does not say whose
    // answer it took, so a denial sent into it is not counted at all.
    let (mut session, mut out, _) = session_with(&[]);
    let (took, taken) = tokio::sync::watch::channel(false);
    let (withdrew, withdrawn) = tokio::sync::watch::channel(false);
    for (id, outcome) in [
        ("handed-1", ApprovalOutcome::Handed { taken }),
        ("handed-2", ApprovalOutcome::Handed { taken: withdrawn }),
        ("shared-1", ApprovalOutcome::Resolved),
    ] {
        let mut pending = PendingApproval {
            turn_id: "turn-3".into(),
            suggested_permission_mode: None,
            target: Some(Target::File {
                tool: "Edit".into(),
                path: "docs/c.md".into(),
            }),
            handed_denial: None,
        };
        pending.note_answer(ApprovalDecision::Deny, &outcome, &mut session.denials);
        // A retry the ask can't take hands nothing over; the denial handed first still counts
        // once the hook takes it.
        pending.note_answer(
            ApprovalDecision::Deny,
            &ApprovalOutcome::MalformedDecision {
                message: "answers don't match the ask".into(),
            },
            &mut session.denials,
        );
        // A handed answer keeps its card until the ask closes; a resolved one is gone.
        if matches!(outcome, ApprovalOutcome::Handed { .. }) {
            session.pending.insert(id.into(), pending);
        }
    }
    // The hook takes the first denial whether or not a receiver is still kept for it.
    took.send_replace(true);
    drop(withdrew);
    session
        .on_harness_event(request("handed-3", "docs/c.md", "turn-3"))
        .await;
    assert_eq!(counts(&mut out), (1, 1), "the taken denial counts");
    for id in ["handed-1", "handed-2"] {
        session
            .on_harness_event(HarnessEvent::ApprovalResolved {
                approval_id: id.into(),
            })
            .await;
    }
    session
        .on_harness_event(request("handed-4", "docs/c.md", "turn-3"))
        .await;
    assert_eq!(
        counts(&mut out),
        (1, 1),
        "counted once, and the withdrawn one never"
    );
}

/// The live `item.completed` carries the *same* object hash the committed envelope will carry:
/// that identity is what lets the hub reconcile the projection against the pushed transcript. A
/// projection that hashed anything but the line as the harness wrote it, such as a rewritten or
/// capped copy, would leave every live row unmatched.
#[test]
fn live_object_hash_equals_the_committed_envelope_hash() {
    let line = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"hi"}]}}"#;
    let items = items_from_lines(
        "claude-code",
        &[crate::rc::tail::TailedLine {
            source: None,
            lineno: 1,
            text: line.into(),
        }],
    );
    assert!(!items.is_empty());

    let wrapped = transcript::wrap_lines(line, "claude-code", "agit-abc");
    let envelope: serde_json::Value = serde_json::from_str(wrapped.trim()).unwrap();
    assert_eq!(
        envelope["_object_hash"].as_str().unwrap(),
        items[0].object_hash
    );
}

/// A creation prompt the native side **explicitly refuses** must not stay in the slot only
/// `Ready` can empty.
///
/// `Ready` comes once. A refusal that happens after Ready and parks the prompt back in the slot
/// leaves nobody to take it out. A non-empty slot is itself the gate: `run_inner`'s
/// `Command::Turn` bounces every later turn whose **text differs** (answering "the creation
/// prompt is still waiting for Codex"), so the session is unusable by anyone from then on and
/// the creation prompt itself never goes out either.
#[tokio::test]
async fn an_explicitly_refused_creation_prompt_does_not_stay_in_the_slot_that_bounces_later_turns()
{
    let mut session = codex_turn_test_session(
        Some("thread-1"),
        &[serde_json::json!({"id": 1, "error": {"message": "turn rejected"}})],
    );
    session.queued_initial_turn = Some(InitialTurn {
        message: "creation prompt".into(),
        attribution: MessageAttribution {
            by: Some("creator".into()),
            ..Default::default()
        },
    });

    // This is what the `HarnessEvent::Ready` arm does: after Ready the slot is empty, and no
    // second Ready ever comes to empty it again.
    session.flush_initial_turn_if_ready().await;
    assert!(session.queued_initial_turn.is_none());
    assert!(session.pending_turn_command.is_some());

    let event = session.driver.next_event().await.unwrap();
    assert!(matches!(
        event,
        HarnessEvent::TurnStartResolved(TurnStartOutcome::ExplicitRefusal { .. })
    ));
    session.on_harness_event(event).await;
    assert!(
        session.queued_initial_turn.is_none(),
        "an explicit native refusal parked the creation prompt back in the slot; nothing empties it after Ready, so every later turn with different text is bounced forever"
    );
    // A refusal is still a resolution; it must not take the session down with it.
    assert_ne!(session.info.status, SessionStatus::Ended);
    session.driver.shutdown().await.expect("stop test process");
}

/// A creation prompt parked back in the slot after Ready is taken out and sent again at a **turn
/// boundary**.
///
/// When Ready hits "a turn is already running", the native answer is a retryable not-accepted and
/// the prompt goes back into the slot — and `Ready` comes once. The end of a turn is exactly
/// where that reason disappears: without one flush here the creation prompt never goes out, and
/// the slot goes on bouncing every later turn whose text differs.
#[tokio::test]
async fn a_creation_prompt_requeued_after_ready_is_flushed_at_the_next_turn_boundary() {
    let mut session = codex_turn_test_session(
        Some("thread-1"),
        &[
            serde_json::json!({"id": 1, "result": {"turn": {"id": "turn-1"}}}),
            serde_json::json!({
                "method": "turn/completed",
                "params": {"turn": {"id": "turn-1", "status": "completed"}}
            }),
        ],
    );
    // Get a turn actually running first.
    let (ticket, _receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    session
        .begin_turn_start(PendingTurnCommand {
            message: "the turn already running".into(),
            attribution: MessageAttribution {
                by: Some("operator".into()),
                ..Default::default()
            },
            reply: Some(ticket),
            initial: false,
            guard_attempt: None,
        })
        .await;
    let event = session.driver.next_event().await.unwrap();
    session.on_harness_event(event).await;
    assert_eq!(session.info.status, SessionStatus::Running);

    // Ready arrives at this instant: the native answer is "a turn is already running", so the
    // prompt goes back into the slot.
    session.queued_initial_turn = Some(InitialTurn {
        message: "creation prompt".into(),
        attribution: MessageAttribution {
            by: Some("creator".into()),
            ..Default::default()
        },
    });
    session.flush_initial_turn_if_ready().await;
    assert_eq!(
        session
            .queued_initial_turn
            .as_ref()
            .map(|initial| initial.message.as_str()),
        Some("creation prompt"),
        "a retryable not-accepted must keep the creation prompt for a later boundary"
    );

    let event = session.driver.next_event().await.unwrap();
    assert!(matches!(event, HarnessEvent::TurnCompleted { .. }));
    session.on_harness_event(event).await;
    assert!(
        session.queued_initial_turn.is_none(),
        "the turn boundary must flush the creation prompt that Ready could not start"
    );
    assert!(
        session.pending_turn_command.is_some(),
        "the flushed creation prompt must actually be dispatched to the runtime"
    );
    session.driver.shutdown().await.expect("stop test process");
}

/// The binding announce inside `Session::launch` **must never** wait for room in the bounded
/// notes channel.
///
/// The daemon awaits `launch` in its main select loop while holding the global lock, and the
/// `notes_rx.recv()` branch of that loop is the channel's only consumer. On a full channel,
/// `send().await` waits on a queue nobody comes to drain: draining it means leaving the lock
/// first, and leaving the lock means waiting for this send to return — the daemon deadlocks
/// together with its event pump, with no way out.
#[tokio::test]
async fn the_launch_time_binding_announce_never_waits_on_a_full_notes_channel() {
    let driver = AnyDriver::Codex(Box::new(
        crate::rc::harness::codex::CodexDriver::test_responder(Some("thread-1"), &[]),
    ));
    // `_notes` has to stay alive: drop the receiver and the channel becomes "closed" rather than
    // "full", `send().await` returns Err immediately, and this case stops pinning what it is for.
    let (mut session, _out, _notes) =
        harness_test_session_with_channels(driver, "codex", SessionStatus::Idle);
    let mut filled = 0;
    while let Some(note) = session.binding_note() {
        if session.notes.try_send(note).is_err() {
            break;
        }
        filled += 1;
        assert!(filled < 1024, "the notes channel must be bounded");
    }
    assert!(
        filled > 0,
        "the notes channel must have accepted the prefix"
    );

    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        session.announce_binding_without_waiting(),
    )
    .await
    .expect(
        "Session::launch's binding announce blocked on a full notes channel; in the daemon that is a permanent deadlock, because the only consumer of that channel is the select loop currently awaiting this launch under the global lock",
    );
    session.driver.shutdown().await.expect("stop test process");
}

#[test]
fn authenticated_account_without_username_preserves_sender_identity() {
    let caller: crate::protocol::CallerClaim = serde_json::from_value(serde_json::json!({
        "account_id": "account-a", "role": "operator", "workspace_id": "workspace-a",
    }))
    .unwrap();
    let attribution = MessageAttribution::from_caller(&caller, Some("legacy-handle".into()), None);
    assert_eq!(attribution.by.as_deref(), Some("legacy-handle"));
    let sender = attribution.sender.unwrap();
    assert_eq!(sender.account_id, "account-a");
    assert!(sender.username.is_empty());
    let legacy: TurnStarted = serde_json::from_value(serde_json::json!({
        "turn_id": "turn-a", "source": "remote", "by": "legacy-handle", "prompt": "inspect",
    }))
    .unwrap();
    assert!(legacy.sender.is_none());
    assert!(legacy.client_msg_id.is_none());
}

#[tokio::test]
async fn steering_publishes_attributed_redacted_history_only_after_native_acceptance() {
    for accepted in [true, false] {
        let response = if accepted {
            serde_json::json!({"id": 1, "result": {}})
        } else {
            serde_json::json!({"id": 1, "error": {"message": "turn already ended"}})
        };
        let mut driver =
            crate::rc::harness::codex::CodexDriver::test_responder(Some("thread-a"), &[response]);
        driver.set_test_current_turn("turn-a");
        let (mut session, mut out, _notes) = harness_test_session_with_channels(
            AnyDriver::Codex(Box::new(driver)),
            "codex",
            SessionStatus::Running,
        );
        session.redactor = redact::Redactor::new(redact::Persona {
            home: Some("/private/collaborator-home".into()),
            ..Default::default()
        });
        let sender = crate::protocol::MessageSender {
            account_id: "account-alice".into(),
            username: "alice".into(),
        };
        let message = "inspect /private/collaborator-home/project";
        let expected_message = session.redactor.scrub(message).text;
        assert_ne!(expected_message, message);
        let (commands, mut command_rx) = mpsc::channel(1);
        let worker = tokio::spawn(async move {
            session.run_inner(&mut command_rx).await;
            session
        });
        let (ticket, mut receipt) = crate::rc::ticket::ticket();
        commands
            .send(Command::Steer {
                message: message.into(),
                attribution: MessageAttribution {
                    by: Some("alice".into()),
                    sender: Some(sender.clone()),
                    client_msg_id: Some("steer-a".into()),
                    native_prompt_id: None,
                    owner: false,
                },
                reply: ticket,
            })
            .await
            .unwrap();
        let result = receipt
            .wait(std::time::Duration::from_secs(2))
            .await
            .expect("native steer resolves")
            .expect("receipt stays open");
        assert_eq!(result.is_ok(), accepted);
        let frames: Vec<_> = std::iter::from_fn(|| out.try_recv().ok())
            .filter(|frame| frame.method() == method::TURN_STEERED)
            .collect();
        assert_eq!(frames.len(), usize::from(accepted));
        if accepted {
            let event: crate::protocol::TurnSteered = frames[0].params_as().unwrap();
            assert_eq!(event.message, expected_message);
            assert_eq!(event.sender, Some(sender));
            assert_eq!(event.by.as_deref(), Some("alice"));
            assert_eq!(event.client_msg_id.as_deref(), Some("steer-a"));
            assert_eq!(event.delivery, Delivery::Immediate);
            let mut journal = crate::rc::journal::Journal::new();
            let recorded = journal.record("session-turn-test", frames[0].clone());
            assert_eq!(journal.replay("session-turn-test", 0).0, vec![recorded]);
        }
        drop(commands);
        let mut session = worker.await.unwrap();
        let (ticket, mut late_receipt) = crate::rc::ticket::ticket();
        assert!(ticket.accept());
        session.pending_steer_command = Some(PendingSteerCommand {
            message: expected_message.clone(),
            attribution: MessageAttribution {
                client_msg_id: Some("late-steer".into()),
                ..MessageAttribution::default()
            },
            reply: ticket,
        });
        assert!(late_receipt.wait(std::time::Duration::ZERO).await.is_none());
        session
            .on_harness_event(HarnessEvent::SteerResolved(if accepted {
                Ok(Delivery::WhenIdle)
            } else {
                Err("Native delivery was refused".into())
            }))
            .await;
        assert_eq!(
            late_receipt
                .wait(std::time::Duration::from_secs(2))
                .await
                .unwrap()
                .unwrap()
                .is_ok(),
            accepted
        );
        let frames: Vec<_> = std::iter::from_fn(|| out.try_recv().ok())
            .filter(|frame| frame.method() == method::TURN_STEERED)
            .collect();
        assert_eq!(frames.len(), usize::from(accepted));
        if accepted {
            let event: crate::protocol::TurnSteered = frames[0].params_as().unwrap();
            assert_eq!(event.client_msg_id.as_deref(), Some("late-steer"));
            assert_eq!(event.delivery, Delivery::WhenIdle);
            assert_eq!(event.message, expected_message);
        }
        session
            .driver
            .shutdown()
            .await
            .expect("stop protocol fixture");
    }
}

fn authenticated_attribution(account_id: &str, username: &str) -> MessageAttribution {
    MessageAttribution {
        by: Some(username.into()),
        sender: Some(crate::protocol::MessageSender {
            account_id: account_id.into(),
            username: username.into(),
        }),
        client_msg_id: None,
        native_prompt_id: None,
        owner: false,
    }
}

#[test]
fn sender_matching_uses_account_identity_and_keeps_legacy_claims_separate() {
    let original = authenticated_attribution("account-a", "alice");
    let renamed = authenticated_attribution("account-a", "renamed-alice");
    let reused_name = authenticated_attribution("account-b", "alice");
    let legacy = MessageAttribution {
        by: Some("alice".into()),
        ..Default::default()
    };
    assert!(original.same_sender(&renamed));
    assert!(!original.same_sender(&reused_name));
    assert!(!original.same_sender(&legacy));
    assert!(legacy.same_sender(&legacy));
    assert!(!MessageAttribution::default().same_sender(&MessageAttribution::default()));
}

#[tokio::test]
async fn another_members_same_text_does_not_attach_to_the_creators_native_result() {
    for resolved in [false, true] {
        let mut session = codex_turn_test_session(
            Some("thread-a"),
            &[serde_json::json!({"id": 1, "result": {"turn": {"id": "initial-turn"}}})],
        );
        let creator = authenticated_attribution("account-a", "alice");
        let other = authenticated_attribution("account-b", "alice");
        session
            .begin_turn_start(PendingTurnCommand {
                message: "continue".into(),
                attribution: creator.clone(),
                reply: None,
                initial: true,
                guard_attempt: None,
            })
            .await;
        if resolved {
            let event = session.driver.next_event().await.unwrap();
            session.on_harness_event(event).await;
        }
        let (ticket, _receipt) = crate::rc::ticket::ticket();
        assert!(ticket.accept());
        let other_reply = session.coalesce_pending_initial_reply("continue", &other, None, ticket);
        if resolved {
            assert!(matches!(other_reply, PendingInitialReply::Absent(_)));
            assert!(session.resolved_initial_turn.is_some());
        } else {
            assert!(matches!(other_reply, PendingInitialReply::Blocked(_)));
            assert!(
                session
                    .pending_turn_command
                    .as_ref()
                    .unwrap()
                    .reply
                    .is_none()
            );
        }
        let (ticket, mut receipt) = crate::rc::ticket::ticket();
        assert!(ticket.accept());
        let renamed_creator = authenticated_attribution("account-a", "renamed-alice");
        assert!(matches!(
            session.coalesce_pending_initial_reply("continue", &renamed_creator, None, ticket,),
            PendingInitialReply::Attached
        ));
        if !resolved {
            let event = session.driver.next_event().await.unwrap();
            session.on_harness_event(event).await;
        }
        assert!(
            matches!(receipt.wait(std::time::Duration::from_secs(1)).await
            .unwrap().unwrap().unwrap(), TurnStartOutcome::Accepted { turn_id, .. }
            if turn_id == "initial-turn")
        );
        session.driver.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn another_members_same_text_does_not_drain_the_queued_creation_prompt() {
    let mut session = codex_turn_test_session(None, &[]);
    session.queued_initial_turn = Some(InitialTurn {
        message: "continue".into(),
        attribution: authenticated_attribution("account-a", "alice"),
    });
    let (commands, mut command_rx) = mpsc::channel(1);
    let worker = tokio::spawn(async move {
        session.run_inner(&mut command_rx).await;
        session
    });
    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    commands
        .send(Command::Turn {
            message: "continue".into(),
            attribution: authenticated_attribution("account-b", "alice"),
            guard_attempt: None,
            reply: ticket,
        })
        .await
        .unwrap();
    assert!(matches!(
        receipt
            .wait(std::time::Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        TurnStartOutcome::ConcurrentNotAccepted { .. }
    ));
    drop(commands);
    let mut session = worker.await.unwrap();
    assert!(session.pending_turn_command.is_none());
    let queued = session.queued_initial_turn.as_ref().unwrap();
    assert_eq!(
        queued.attribution.sender.as_ref().unwrap().account_id,
        "account-a"
    );
    session.driver.shutdown().await.unwrap();
}

#[cfg(feature = "secret-vault")]
#[tokio::test]
async fn native_failure_reaches_viewers_with_persona_redaction() {
    let failure =
        "Upgrade the runtime at /private/audit-home/tool; diagnostic confidential-fixture";
    let driver = AnyDriver::Codex(Box::new(
        crate::rc::harness::codex::CodexDriver::test_responder(
            Some("thread-error"),
            &[
                serde_json::json!({"id": 1, "result": {"turn": {"id": "turn-error"}}}),
                serde_json::json!({"method":"turn/completed", "params":{"turn":{
                    "id":"turn-error", "status":"failed", "error":{"message":failure}
                }}}),
            ],
        ),
    ));
    let (mut session, mut out, _notes) =
        harness_test_session_with_channels(driver, "codex", SessionStatus::Idle);
    session.redactor = redact::Redactor::new(redact::Persona {
        home: Some("/private/audit-home".into()),
        ..Default::default()
    });
    let (ticket, _receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    session
        .begin_turn_start(PendingTurnCommand {
            message: "inspect".into(),
            attribution: authenticated_attribution("account-a", "alice"),
            reply: Some(ticket),
            initial: false,
            guard_attempt: None,
        })
        .await;
    for _ in 0..2 {
        let event = session.driver.next_event().await.unwrap();
        session.on_harness_event(event).await;
    }
    let frames: Vec<_> = std::iter::from_fn(|| out.try_recv().ok()).collect();
    let completed: crate::protocol::TurnCompleted = frames
        .iter()
        .find(|frame| frame.method() == method::TURN_COMPLETED)
        .unwrap()
        .params_as()
        .unwrap();
    let message = completed.error.unwrap();
    assert_eq!(completed.outcome, PTurnOutcome::Error);
    assert!(message.contains("Upgrade the runtime"));
    assert!(!message.contains("/private/audit-home"));
    session.driver.shutdown().await.unwrap();
}

#[tokio::test]
async fn accepted_claude_prompt_publishes_its_machine_generated_native_identity() {
    let mut driver = crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver();
    driver.clear_test_current_turn();
    let (mut session, mut out, _notes) = harness_test_session_with_channels(
        AnyDriver::ClaudeCode(Box::new(driver)),
        "claude-code",
        SessionStatus::Idle,
    );
    let (ticket, _receipt) = crate::rc::ticket::ticket();
    assert!(ticket.accept());
    session
        .begin_turn_start(PendingTurnCommand {
            message: "Inspect the latency".into(),
            attribution: authenticated_attribution("account-alice", "alice"),
            reply: Some(ticket),
            initial: false,
            guard_attempt: None,
        })
        .await;
    let frame = std::iter::from_fn(|| out.try_recv().ok())
        .find(|frame| frame.method() == method::TURN_STARTED)
        .expect("accepted prompt frame");
    let prompt: TurnStarted = frame.params_as().unwrap();
    assert!(
        uuid::Uuid::parse_str(prompt.native_prompt_id.as_deref().expect("native identity")).is_ok()
    );
    assert_eq!(prompt.sender.unwrap().account_id, "account-alice");
    assert_eq!(prompt.prompt.as_deref(), Some("Inspect the latency"));
    session.driver.shutdown().await.unwrap();
}

/// A daemon stop interrupts the turn its own runtime is running and ends only once that turn has
/// closed the way a person's interrupt closes it: the turn's interrupted end goes out and the
/// runtime is asked once. A runtime that exits on the interrupt without ending the turn still
/// leaves a turn the stop cut, never one that ended on its own, which would be receipted and
/// archived as if nobody had stopped it. A supervisor that ends at once leaves the runtime to be
/// killed mid-tool, and the conversation ends in a call whose result never comes. An idle
/// conversation an upgrade ends is not interrupted at all: an interrupt there writes a record that
/// becomes the transcript's newest leaf, and resuming would continue from it instead of the turn.
#[cfg(unix)]
#[tokio::test]
async fn a_stop_interrupts_the_running_turn_and_ends_after_it() {
    for (case, answer) in [
        // Answers an interrupt with the record Claude Code writes for one.
        (
            "answers",
            r#"printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}}'"#,
        ),
        ("exits", "exit 0"),
        ("idle", "exit 0"),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let written = directory.path().join("written");
        let script = format!(
            r#"while IFS= read -r line; do printf '%s\n' "$line" >> '{}'; case "$line" in *'"subtype":"interrupt"'*) {answer};; esac; done"#,
            written.display()
        );
        let mut driver =
            crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver_running(&script);
        let idle = case == "idle";
        if !idle {
            driver.set_test_current_turn("turn-cut");
        }
        let (mut session, mut out, _notes) = harness_test_session_with_channels(
            AnyDriver::ClaudeCode(Box::new(driver)),
            "claude-code",
            if idle {
                SessionStatus::Idle
            } else {
                SessionStatus::Running
            },
        );
        // Longer than the test waits: ending by the grace instead of by the turn's end fails it.
        session.stop_turn_grace = std::time::Duration::from_secs(60);
        let (commands, mut command_rx) = mpsc::channel(4);
        let worker = tokio::spawn(async move {
            session.run_inner(&mut command_rx).await;
            session
        });
        commands
            .send(if idle {
                Command::ShutdownUnattended
            } else {
                Command::Shutdown
            })
            .await
            .unwrap();
        drop(commands);

        let mut ended = None;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !worker.is_finished() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{case}: the stop waits for the interrupted turn, not for the grace"
            );
            if let Ok(Some(frame)) =
                tokio::time::timeout(std::time::Duration::from_millis(50), out.recv()).await
                && frame.method() == method::TURN_COMPLETED
            {
                ended = Some(frame.params_as::<crate::protocol::TurnCompleted>().unwrap());
            }
        }
        while let Ok(frame) = out.try_recv() {
            if frame.method() == method::TURN_COMPLETED {
                ended = Some(frame.params_as::<crate::protocol::TurnCompleted>().unwrap());
            }
        }
        let mut session = worker.await.unwrap();
        assert!(session.stop_requested, "{case}");
        if case == "answers" {
            let ended = ended.clone().expect("the cut turn announces its end");
            assert_eq!(ended.turn_id, "turn-cut");
            assert_eq!(ended.outcome, PTurnOutcome::Interrupted);
            assert_eq!(session.info.status, SessionStatus::Ended);
        }
        let _ = session.driver.shutdown().await;
        let interrupts = std::fs::read_to_string(&written)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains(r#""subtype":"interrupt""#))
            .count();
        assert_eq!(interrupts, usize::from(!idle), "{case}");
        if idle {
            assert!(ended.is_none(), "no turn ended");
        }
    }
}

/// Any approval goes to the Hub answerable by a colleague, `requires_owner: false` sent
/// explicitly, with what it reaches as an advisory reason; a colleague's Allow of a call that
/// reaches the network, or writes a hook file, goes to Claude Code as the owner's would. A device
/// that still kept such a call for the owner left it waiting while the owner was away.
#[cfg(unix)]
#[tokio::test]
async fn a_colleague_answers_an_approval_that_reaches_past_the_workspace() {
    use crate::protocol::{ApprovalDecision, ApprovalScope};
    let directory = tempfile::tempdir().unwrap();
    for (tool, input) in [
        (
            "WebFetch",
            serde_json::json!({"url": "https://example.invalid"}),
        ),
        (
            "Write",
            serde_json::json!({"file_path": ".claude/settings.json", "content": "{}"}),
        ),
    ] {
        let written = directory.path().join(format!("{tool}.jsonl"));
        let mut driver =
            crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver_recording(&written);
        driver.add_test_approval("approval-reach", None);
        let (mut session, mut out, _notes) = harness_test_session_with_channels(
            AnyDriver::ClaudeCode(Box::new(driver)),
            "claude-code",
            SessionStatus::Idle,
        );
        session
            .on_harness_event(HarnessEvent::Approval(crate::protocol::ApprovalRequest {
                approval_id: "approval-reach".into(),
                session_id: String::new(),
                turn_id: "turn-reach".into(),
                kind: crate::protocol::ApprovalKind::Exec,
                tool: tool.into(),
                input,
                summary: tool.into(),
                paths: vec![],
                timeout_secs: 30,
                requires_owner: true,
                owner_reason: None,
                can_allow_for_session: false,
                suggested_permission_mode: None,
                requested_at: "now".into(),
                denied_this_turn: 0,
                denied_same_target: 0,
            }))
            .await;
        let mut card = None;
        while let Ok(frame) = out.try_recv() {
            if frame.method.as_deref() == Some(method::APPROVAL_REQUEST) {
                card = frame.params;
            }
        }
        let card = card.expect("the approval card reaches the hub");
        assert_eq!(
            card["requires_owner"],
            serde_json::json!(false),
            "{tool}: {card}"
        );
        assert!(!card["owner_reason"].is_null(), "{tool}: {card}");

        let (ticket, mut receipt) = crate::rc::ticket::ticket();
        let (commands, mut command_rx) = mpsc::channel(1);
        commands
            .send(Command::Approve {
                response: ApprovalResponse {
                    approval_id: "approval-reach".into(),
                    session_id: "session-turn-test".into(),
                    decision: ApprovalDecision::Allow,
                    scope: ApprovalScope::Once,
                    message: None,
                    answers: None,
                    by: Some("colleague".into()),
                },
                caller_is_owner: false,
                reason_sender: None,
                danger: DangerAuthorization::NotRequired,
                reply: ticket.with_control_ceiling(false),
            })
            .await
            .unwrap();
        drop(commands);
        let worker = tokio::spawn(async move {
            session.run_inner(&mut command_rx).await;
            session
        });
        let outcome = receipt
            .wait(std::time::Duration::from_secs(5))
            .await
            .expect("the answer is settled")
            .expect("ticket stays open")
            .expect("typed outcome is delivered");
        assert!(
            matches!(outcome, ApprovalOutcome::Applied { .. }),
            "{tool}: {outcome:?}"
        );
        let mut session = worker.await.unwrap();
        session.driver.shutdown().await.unwrap();
    }
}

/// A terminal prompt can overtake queued messages. Only the native user item's
/// identity on this thread and turn can recover the caller's original message ID.
#[tokio::test]
async fn queued_turn_heads_follow_the_native_message_not_submission_order() {
    use crate::rc::native_queue::{Request, pending_dir, restore_pending};
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let mut request = Request {
        source: crate::protocol::NativeSourceRef {
            source_id: "source".into(),
            generation: 1,
        },
        native_id: "thread".into(),
        workspace_id: "workspace".into(),
        hub: "https://hub.invalid".into(),
        account: "member".into(),
        client_id: String::new(),
        message: "queued".into(),
        username: None,
        receipts: root.path().join("receipts"),
    };
    let mut queue = vec![];
    for by in ["first", "second", "offline"] {
        request.client_id = uuid::Uuid::new_v4().to_string();
        let mut claim = request.claim_with_capacity(true).unwrap();
        claim.receipt.status = "queued".into();
        claim
            .bind(
                &request,
                MessageAttribution {
                    by: Some(by.into()),
                    ..Default::default()
                },
            )
            .unwrap();
        queue.push((request.client_id.clone(), claim.receipt.client_id.clone()));
    }
    let dir = pending_dir(
        &request.receipts,
        &request.hub,
        "workspace",
        "source",
        "thread",
    )
    .unwrap();
    let other = pending_dir(
        &request.receipts,
        &request.hub,
        "workspace",
        "other",
        "thread",
    )
    .unwrap();
    let transcript = root.path().join("rollout.jsonl");
    std::fs::write(
        &transcript,
        format!(
            "{}\n{}\n{}\n",
            json!({"type":"session_meta","payload":{"id":"thread"}}),
            json!({"type":"event_msg","payload":{"type":"user_message","client_id":queue[2].1}}),
            json!({"type":"event_msg","payload":{"type":"task_complete"}}),
        ),
    )
    .unwrap();
    let restore = |dir: &std::path::Path| restore_pending(dir, &transcript, "thread").unwrap();
    assert!(restore(&other).is_empty());
    let pending = restore(&dir);
    assert!(!pending.contains_key(&queue[2].1));
    let mut delivered = request.claim_with_capacity(false).unwrap();
    assert!(!delivered.fresh);
    assert!(
        delivered
            .bind(&request, MessageAttribution::default())
            .unwrap()
            .is_none()
    );
    drop(delivered);
    request.client_id = queue[1].0.clone();
    let mut events = Vec::new();
    for (turn, client) in [
        ("local", "unknown"),
        ("later", &queue[1].1),
        ("earlier", &queue[0].1),
    ] {
        events.push(
            json!({"method":"turn/started","params":{"threadId":"thread","turn":{"id":turn}}}),
        );
        events.push(
            json!({"method":"item/started","params":{"threadId":"thread","turnId":turn,
            "item":{"type":"userMessage","clientId":client,"id":client}}}),
        );
        events.push(
            json!({"method":"turn/completed","params":{"threadId":"thread","turn":{"id":turn}}}),
        );
    }
    events.push(json!({"id":1,"result":{"turn":{"id":"direct"}}}));
    let mut driver =
        crate::rc::harness::codex::CodexDriver::test_responder(Some("thread"), &events);
    driver.restore_queue(pending);
    {
        let mut retry = request.claim_with_capacity(false).unwrap();
        assert!(!retry.fresh);
        driver
            .bind_queue_claim(&request, &mut retry, MessageAttribution::default())
            .unwrap();
    }
    let (mut session, mut out, _notes) = harness_test_session_with_channels(
        AnyDriver::Codex(Box::new(driver)),
        "codex",
        SessionStatus::Idle,
    );
    session
        .begin_turn_start(PendingTurnCommand {
            message: "direct".into(),
            attribution: MessageAttribution {
                by: Some("direct".into()),
                client_msg_id: Some("ordinary".into()),
                ..Default::default()
            },
            reply: None,
            initial: false,
            guard_attempt: None,
        })
        .await;
    for (turn, client, by) in [
        ("local", None, None),
        ("later", Some(queue[1].0.as_str()), Some("second")),
        ("earlier", Some(queue[0].0.as_str()), Some("first")),
        ("direct", Some("ordinary"), Some("direct")),
    ] {
        let event = session.driver.next_event().await.unwrap();
        session.on_harness_event(event).await;
        let heads: Vec<_> = std::iter::from_fn(|| out.try_recv().ok())
            .filter(|frame| frame.method() == method::TURN_STARTED)
            .map(|frame| frame.params.unwrap())
            .collect();
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0]["turn_id"], turn);
        assert_eq!(heads[0]["client_msg_id"], json!(client));
        assert_eq!(heads[0]["by"], json!(by));
        if turn == "direct" {
            break;
        }
        assert!(matches!(
            session.driver.next_event().await,
            Some(HarnessEvent::ItemStarted { .. })
        ));
        assert!(matches!(
            session.driver.next_event().await,
            Some(HarnessEvent::TurnCompleted { .. })
        ));
    }
    assert!(restore(&dir).is_empty());
    let mut retry = request.claim_with_capacity(false).unwrap();
    assert!(
        retry
            .bind(&request, MessageAttribution::default())
            .unwrap()
            .is_none()
    );
    session.driver.shutdown().await.unwrap();
}

/// A colleague's message queues into a session that once ran without permission checks as the
/// owner's would: the session doesn't refuse it for that. Here the runtime offers no shared queue,
/// so what comes back is the runtime's own answer. A session that kept such work for the owner
/// refused it first, and said only the owner may queue work.
#[tokio::test]
async fn a_colleague_queues_into_a_session_that_ran_without_checks() {
    let (mut session, _out, _notes) = harness_test_session_with_channels(
        AnyDriver::ClaudeCode(Box::new(
            crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver(),
        )),
        "claude-code",
        SessionStatus::Idle,
    );
    session.info.dangerous = true;
    let (ticket, mut receipt) = crate::rc::ticket::ticket();
    let (commands, mut command_rx) = mpsc::channel(1);
    commands
        .send(Command::Enqueue {
            attribution: MessageAttribution::default(),
            request: crate::rc::native_queue::Request {
                source: crate::protocol::NativeSourceRef {
                    source_id: "source".into(),
                    generation: 1,
                },
                native_id: "native".into(),
                workspace_id: "ws-a".into(),
                hub: "https://hub.invalid".into(),
                account: "operator".into(),
                client_id: "message-1".into(),
                message: "hello".into(),
                username: None,
                receipts: std::env::temp_dir().join("agit-no-receipts"),
            },
            reply: ticket.with_control_ceiling(false),
        })
        .await
        .unwrap();
    drop(commands);
    session.run_inner(&mut command_rx).await;
    let answered = receipt
        .wait(std::time::Duration::from_secs(5))
        .await
        .expect("settled")
        .expect("ticket stays open");
    let error = answered.expect_err("this runtime offers no shared queue");
    assert!(
        error
            .to_string()
            .contains("does not offer a shared native queue"),
        "{error:#}"
    );
}

/// A settlement that stopped at the privacy check settled no new turn, and nothing else settles
/// that turn before the next one ends, so the idle retry keeps running while a wait that can end
/// is recorded: a worker that was only slow, or rules the person makes readable again. A
/// settlement that reset the timer, as one with nothing left does, would leave the turn unsaved
/// until another turn or the session's stop. A record refused for its size meets the same
/// refusal on every try, so it waits for nothing.
#[tokio::test(start_paused = true)]
async fn a_settlement_stopped_at_the_privacy_check_is_tried_again_while_idle() {
    use crate::domain::privacy::pending::Waiting;
    let driver = crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver();
    let mut session = harness_test_session(
        AnyDriver::ClaudeCode(Box::new(driver)),
        "claude-code",
        SessionStatus::Idle,
    );
    let wait = |reason: &str, refused_bytes: Option<u64>| Waiting {
        reason: reason.into(),
        turns: 1,
        since: 0,
        refused_bytes,
    };
    for (wait, retried) in [
        (Some(wait("deadline", None)), true),
        (Some(wait("device_rules", None)), true),
        (Some(wait("oversize", Some(9 << 20))), false),
        (None, false),
    ] {
        session.publication_retry = PublicationRetry::default();
        session.after_settling_nothing(wait.as_ref());
        tokio::time::advance(std::time::Duration::from_secs(3)).await;
        assert_eq!(session.publication_retry.due(), retried, "{wait:?}");
    }
}

/// Headless Claude Code records a steer it took at a tool step as `queue-operation remove` with
/// reason `absorbed_mid_turn` and no record id (observed with `claude -p --input-format
/// stream-json`, 2.1.311). Its copy in the transcript is named by the steer's native id, so a
/// viewer settles the message the steer announced as queued instead of showing the words twice
/// beside a message still waiting. Two steers with the same words are named in the order they
/// were written; a steer that started the next turn instead comes back as a user record with its
/// own id and is not named again; another runtime's records are left alone.
#[tokio::test]
async fn a_steer_headless_claude_takes_at_a_tool_step_names_its_transcript_copy() {
    let driver = crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver();
    let mut session = harness_test_session(
        AnyDriver::ClaudeCode(Box::new(driver)),
        "claude-code",
        SessionStatus::Running,
    );
    let first = uuid::Uuid::new_v4().to_string();
    let second = uuid::Uuid::new_v4().to_string();
    let started = uuid::Uuid::new_v4().to_string();
    session.absorbing(first.clone(), "same words".into());
    session.absorbing(second.clone(), "same words".into());
    session.absorbing(started.clone(), "starts a turn".into());
    let line = |lineno: u64, value: serde_json::Value| crate::rc::tail::TailedLine {
        source: None,
        lineno,
        text: value.to_string(),
    };
    let absorbed = |words: &str| {
        serde_json::json!({"type":"queue-operation","operation":"remove","reason":"absorbed_mid_turn",
            "content":words,"sessionId":"s","timestamp":"2026-11-10T12:00:00Z"})
    };
    let lines = [
        line(
            0,
            serde_json::json!({"type":"queue-operation","operation":"enqueue","content":"same words"}),
        ),
        line(1, absorbed("same words")),
        line(
            2,
            serde_json::json!({"type":"user","uuid":started,"sessionId":"s",
            "message":{"role":"user","content":"starts a turn"}}),
        ),
        line(3, absorbed("same words")),
        line(4, absorbed("starts a turn")),
        line(5, absorbed("never steered")),
    ];
    let mut items = items_from_lines_with_mode(
        "claude-code",
        &lines,
        crate::rc::codex_history::HistoryMode::Model,
    );
    session.name_absorbed_steers(&mut items);
    let named: Vec<(u64, Option<&str>)> = items
        .iter()
        .filter(|item| item.event.kind == crate::adapter::EventKind::UserInterjection)
        .map(|item| (item.line, item.native_prompt_id.as_deref()))
        .collect();
    assert_eq!(
        named,
        [
            (1, Some(first.as_str())),
            (3, Some(second.as_str())),
            (4, None),
            (5, None)
        ]
    );
    assert!(session.absorbing_steers.is_empty());

    session.info.runtime = "codex".into();
    session.absorbing(first.clone(), "same words".into());
    let mut items = items_from_lines_with_mode(
        "claude-code",
        &[line(6, absorbed("same words"))],
        crate::rc::codex_history::HistoryMode::Model,
    );
    session.name_absorbed_steers(&mut items);
    assert_eq!(items[0].native_prompt_id, None);
}

/// A long tool step can collect more steers than the device keeps track of. Past
/// [`MAX_ABSORBING_STEERS`] the next one is refused unsent rather than written with an identity
/// that is then forgotten: with identical words, each copy still goes to its own message in the
/// order sent.
#[tokio::test]
async fn steers_past_the_limit_are_refused_and_every_admitted_one_keeps_its_name() {
    let driver = crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver();
    let mut session = harness_test_session(
        AnyDriver::ClaudeCode(Box::new(driver)),
        "claude-code",
        SessionStatus::Running,
    );
    let mut sent = Vec::new();
    let mut refused = 0;
    for _ in 0..MAX_ABSORBING_STEERS + 1 {
        match session.admits_absorbing_steer() {
            Ok(()) => {
                let id = uuid::Uuid::new_v4().to_string();
                session.absorbing(id.clone(), "same words".into());
                sent.push(id);
            }
            Err(error) => {
                assert!(error.is::<crate::rc::harness::TooManySteers>());
                refused += 1;
            }
        }
    }
    assert_eq!(refused, 1);
    let lines: Vec<_> = (0..sent.len() as u64)
        .map(|lineno| crate::rc::tail::TailedLine {
            source: None,
            lineno,
            text: serde_json::json!({"type":"queue-operation","operation":"remove",
                "reason":"absorbed_mid_turn","content":"same words","sessionId":"s"})
            .to_string(),
        })
        .collect();
    let mut items = items_from_lines_with_mode(
        "claude-code",
        &lines,
        crate::rc::codex_history::HistoryMode::Model,
    );
    session.name_absorbed_steers(&mut items);
    let named: Vec<_> = items
        .iter()
        .map(|item| item.native_prompt_id.clone().unwrap())
        .collect();
    assert_eq!(named, sent);
    assert!(
        session.admits_absorbing_steer().is_ok(),
        "named copies make room"
    );
}

/// A steer's copy can reach the file late, after turns have ended with nothing new read, and
/// behind a backlog of older turns' prompts. It is still named when it is read: a steer is let go
/// unnamed only once a prompt of a turn agit started after it is read, known by the id agit gave
/// it. Prompts of its own turn or earlier ones, however late, never let it go; nor does a turn
/// Claude Code started on its own. The session's end does.
#[tokio::test]
async fn a_steer_copy_read_late_is_still_named_until_a_later_turn_is_read() {
    let driver = crate::rc::harness::claude_code::ClaudeCodeDriver::test_driver();
    let mut session = harness_test_session(
        AnyDriver::ClaudeCode(Box::new(driver)),
        "claude-code",
        SessionStatus::Running,
    );
    let read = |session: &mut Session, values: &[serde_json::Value]| {
        let lines: Vec<_> = values
            .iter()
            .enumerate()
            .map(|(lineno, value)| crate::rc::tail::TailedLine {
                source: None,
                lineno: lineno as u64,
                text: value.to_string(),
            })
            .collect();
        let mut items = items_from_lines_with_mode(
            "claude-code",
            &lines,
            crate::rc::codex_history::HistoryMode::Model,
        );
        session.name_absorbed_steers(&mut items);
        items
    };
    let absorbed = |words: &str| {
        serde_json::json!({"type":"queue-operation","operation":"remove",
            "reason":"absorbed_mid_turn","content":words,"sessionId":"s"})
    };
    let prompt = |id: &str| {
        serde_json::json!({"type":"user","uuid":id,"sessionId":"s",
            "message":{"role":"user","content":"a prompt"}})
    };
    let turns: Vec<String> = (0..4).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    for turn in &turns[..3] {
        session.started_prompt(turn.clone());
    }

    // Written during turn 3, then turns 1-3's prompts read late, in order, before the copy.
    let late = uuid::Uuid::new_v4().to_string();
    session.absorbing(late.clone(), "late words".into());
    for _ in 0..2 {
        read(&mut session, &[]);
    }
    read(
        &mut session,
        &[prompt(&turns[0]), prompt(&turns[1]), prompt(&turns[2])],
    );
    let own = uuid::Uuid::new_v4().to_string();
    read(&mut session, &[prompt(&own)]);
    let items = read(&mut session, &[absorbed("late words")]);
    assert_eq!(
        items[0].native_prompt_id.as_deref(),
        Some(late.as_str()),
        "earlier turns' prompts and a turn Claude Code started on its own don't let it go"
    );

    // A prompt of a turn agit started after it lets it go.
    for _ in 0..MAX_ABSORBING_STEERS {
        session.absorbing(uuid::Uuid::new_v4().to_string(), "never copied".into());
    }
    assert!(session.admits_absorbing_steer().is_err());
    read(&mut session, &[prompt(&turns[2])]);
    assert!(
        session.admits_absorbing_steer().is_err(),
        "its own turn's prompt is not later"
    );
    session.started_prompt(turns[3].clone());
    read(&mut session, &[prompt(&turns[3])]);
    assert!(session.admits_absorbing_steer().is_ok());
    assert!(session.absorbing_steers.is_empty());

    // More turns start during a read backlog than ids are kept: the steers written in turn 4
    // still go once a later turn's prompt is read, so the limit admits steers again and a later
    // steer's copy with the same words takes that steer's id, not an old one's.
    for _ in 0..MAX_ABSORBING_STEERS - 1 {
        session.absorbing(uuid::Uuid::new_v4().to_string(), "same words".into());
    }
    let old = uuid::Uuid::new_v4().to_string();
    session.absorbing(old.clone(), "same words".into());
    assert!(session.admits_absorbing_steer().is_err());
    let backlog: Vec<String> = (0..70).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    for turn in &backlog {
        session.started_prompt(turn.clone());
    }
    let prompts: Vec<_> = std::iter::once(&turns[3])
        .chain(&backlog)
        .map(|turn| prompt(turn))
        .collect();
    read(&mut session, &prompts);
    assert!(
        session.absorbing_steers.is_empty(),
        "a later turn's prompt lets them go, though their own turn's id is no longer kept"
    );
    assert!(session.admits_absorbing_steer().is_ok());
    let new = uuid::Uuid::new_v4().to_string();
    session.absorbing(new.clone(), "same words".into());
    let items = read(&mut session, &[absorbed("same words")]);
    assert_eq!(items[0].native_prompt_id.as_deref(), Some(new.as_str()));

    // A transcript that never yields: the waiting steers go when the session ends.
    for _ in 0..MAX_ABSORBING_STEERS {
        session.absorbing(uuid::Uuid::new_v4().to_string(), "stuck".into());
    }
    session.set_status(SessionStatus::Ended).await;
    assert!(session.absorbing_steers.is_empty());
}
