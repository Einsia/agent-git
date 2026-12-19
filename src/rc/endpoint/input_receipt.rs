//! Inspect one existing native input claim without submitting an input. The
//! cloud guard supplies the same principal and controller actor used at admission.
use super::{ErrorCode, Frame, RequestId, RpcError, receipts};
use serde_json::{Value, json};

pub(super) fn key(frame: &Frame) -> Option<String> {
    let params = frame.params.as_ref()?;
    let method = params["input_method"].as_str()?;
    let session = params["session_id"].as_str()?;
    let client = params["client_msg_id"].as_str()?;
    if !matches!(method, "turn.start" | "turn.steer") || session.is_empty() || client.is_empty() {
        return None;
    }
    let key = json!([method, session, client]).to_string();
    (key.len() <= 1024).then_some(key)
}

// No content, caller metadata, diagnostic or error text crosses this boundary.
// A missing record can also mean a crash, another device, or a lost disk.
fn project(response: Option<Frame>) -> Value {
    if let Some(result) = response.and_then(|r| if r.error.is_none() { r.result } else { None })
        && result.is_object()
    {
        if result["accepted"] == false {
            return json!({"status":"refused"});
        }
        // A deferred input is waiting behind the active turn. Only its
        // later correlated event can identify the turn that actually ran.
        if result["delivery"] == "when_idle" {
            return json!({"status":"unknown"});
        }
        if let Some(turn) = ["turn_id", "native_turn_id"]
            .iter()
            .find_map(|k| result[*k].as_str().filter(|s| !s.is_empty()))
        {
            return json!({"status":"accepted","turn_id":turn});
        }
    }
    json!({"status":"unknown"})
}

pub(super) async fn inspect(
    frame: Frame,
    id: RequestId,
    store: Option<receipts::Store>,
    key: Option<String>,
) -> Frame {
    let Some(key) = key else {
        return Frame::error_response(
            id,
            RpcError::new(ErrorCode::MalformedFrame, "invalid input receipt query"),
        );
    };
    if let Err(error) = frame.authority.check() {
        return Frame::error_response(id, error);
    }
    let saved = match store {
        Some(store) => store
            .lookup(key)
            .await
            .ok()
            .flatten()
            .and_then(|r| r.response),
        None => None,
    };
    if let Err(error) = frame.authority.check() {
        return Frame::error_response(id, error);
    }
    Frame::response(id, project(saved))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_claims_are_not_refusals_and_details_stay_local() {
        assert_eq!(project(None)["status"], "unknown");
        for body in [
            json!({"private":"secret"}),
            json!({"accepted":true}),
            json!({"turn_id":""}),
            json!({"delivery":"when_idle","turn_id":"previous"}),
        ] {
            assert_eq!(
                project(Some(Frame::response(RequestId::fresh(), body))),
                json!({"status":"unknown"})
            )
        }
        assert_eq!(
            project(Some(Frame::response(
                RequestId::fresh(),
                json!({"native_turn_id":"t","private":"secret"})
            ))),
            json!({"status":"accepted","turn_id":"t"})
        );
        assert!(
            key(&Frame::request(
                "session.inputReceipt",
                json!({"session_id":"s","input_method":"session.enqueue","client_msg_id":"c"})
            ))
            .is_none()
        );
    }

    // The journal follows the authenticated author through controller handover.
    // A replacement cannot borrow another author's claim or expose the input.
    #[test]
    fn delegated_journal_survives_handover_only_for_the_original_author() {
        let home = tempfile::tempdir().unwrap();
        crate::rc::with_agit_home(home.path(), || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(check_handover(home.path()));
        });
    }

    async fn check_handover(root: &std::path::Path) {
        let (registry, mut grant) = crate::rc::cloud::ingress::tests::controller_fixture();
        let owner = registry.admitted(grant.clone()).await.unwrap();
        let params = |actor: &str| {
            json!({
                "session_id":"logical","client_msg_id":"lost","access_ceiling":"control",
                "controller_actor":{"issuer":"https://cloud.example","account_id":actor}
            })
        };
        let mut input = params("author");
        input["message"] = json!("private input");
        let original = owner
            .authorize(Frame::request("turn.start", input))
            .unwrap();
        let message = super::super::message_key(&original).unwrap();
        let journal = owner.receipt_key(message.clone(), &original);
        let direct = registry.client(grant.caller.clone(), grant.expires_at_ms);
        assert_ne!(direct.receipt_key(message, &original), journal);
        let path = root.join("receipts");
        let store = receipts::Store::at(path.clone());
        assert!(
            store
                .claim(journal.clone(), super::super::message_digest(&original))
                .await
                .unwrap()
                .1
        );
        store
            .finish(
                journal,
                Some(Frame::response(
                    original.id.clone().unwrap(),
                    json!({"turn_id":"native-turn","message":"private input"}),
                )),
            )
            .await
            .unwrap();
        let owner_id = grant.caller.account_id.clone();
        let personal = direct
            .authorize(Frame::request(
                "turn.start",
                json!({
                    "session_id":"logical","client_msg_id":"lost","message":"private direct input"
                }),
            ))
            .unwrap();
        let personal_key =
            direct.receipt_key(super::super::message_key(&personal).unwrap(), &personal);
        assert!(
            store
                .claim(
                    personal_key.clone(),
                    super::super::message_digest(&personal)
                )
                .await
                .unwrap()
                .1
        );
        store
            .finish(
                personal_key,
                Some(Frame::response(
                    personal.id.unwrap(),
                    json!({"turn_id":"owner-turn","message":"private direct input"}),
                )),
            )
            .await
            .unwrap();
        drop(store);
        grant.id = "replacement".into();
        grant.source.id = "other-router".into();
        grant.session_controller.as_mut().unwrap().generation += 1;
        let replacement = registry.admitted(grant).await.unwrap();
        assert!(original.authority.check().is_err());
        let query = |method: &str, actor: &str| {
            let mut fields = params(actor);
            fields["input_method"] = json!("turn.start");
            Frame::request(method, fields)
        };
        let owner_method = "session.ownerInputReceipt";
        assert!(direct.authorize(query(owner_method, &owner_id)).is_err());
        assert!(
            replacement
                .authorize(query(owner_method, "author"))
                .is_err()
        );
        for (rpc, actor, expected) in [
            ("session.inputReceipt", "other", json!({"status":"unknown"})),
            (
                "session.inputReceipt",
                &owner_id,
                json!({"status":"unknown"}),
            ),
            (
                "session.inputReceipt",
                "author",
                json!({"status":"accepted","turn_id":"native-turn"}),
            ),
            (
                owner_method,
                &owner_id,
                json!({"status":"accepted","turn_id":"owner-turn"}),
            ),
        ] {
            let probe = replacement.authorize(query(rpc, actor)).unwrap();
            let key = replacement.receipt_key(key(&probe).unwrap(), &probe);
            let id = probe.id.clone().unwrap();
            let response = inspect(
                probe,
                id,
                Some(receipts::Store::at(path.clone())),
                Some(key),
            )
            .await;
            let wire = replacement.project(&response.to_json()).unwrap().unwrap();
            let delivered: Frame = serde_json::from_str(&wire).unwrap();
            assert_eq!(delivered.result, Some(expected));
        }
    }
}
