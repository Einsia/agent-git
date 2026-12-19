//! Read the original native queue claim under the current controller authority.
//! No submission, claim creation, or lookup in another source on a miss.
use super::{Frame, RequestId, WORKSPACE};
use crate::rc::{native_inbox, native_queue};
use anyhow::{Context, ensure};
use serde_json::{Value, json};
use std::path::Path;

fn read(root: &Path, frame: &Frame) -> crate::Result<Value> {
    let params = frame.params.as_ref().context("missing queue query")?;
    let caller = frame.caller.as_ref().context("missing controller")?;
    let account = caller.account_id.as_deref().context("missing author")?;
    let client = params["client_msg_id"].as_str().context("missing client")?;
    let native = params["native_session_id"]
        .as_str()
        .context("missing native id")?;
    let source = params["source_id"].as_str();
    ensure!(
        !account.is_empty()
            && !native.is_empty()
            && caller.workspace_id == WORKSPACE
            && native_inbox::valid_id(client),
        "invalid queue receipt query"
    );
    // The local endpoint and daemon use the same local workspace namespace.
    // Cloud caller IDs already include the actor's issuer.
    match params["queue"].as_str() {
        Some("shared") => {
            let source = source.context("shared queue requires an enrolled source")?;
            let key =
                native_queue::receipt_key(WORKSPACE, WORKSPACE, source, native, account, client)?;
            native_queue::Receipt::inspect(
                &root.join("shared-native-queue").join(format!("{key}.json")),
                native,
            )
        }
        Some("inbox") => {
            let key =
                native_inbox::receipt_key(WORKSPACE, WORKSPACE, source, native, account, client)?;
            let path = root.join("native-inbox").join(format!("{key}.json"));
            Ok(if native_inbox::queued(&path)? {
                json!({"status":"queued"})
            } else {
                json!({"status":"unknown"})
            })
        }
        _ => anyhow::bail!("unknown queue"),
    }
}

pub(super) async fn inspect(frame: Frame, id: RequestId) -> Frame {
    if let Err(error) = frame.authority.check() {
        return Frame::error_response(id, error);
    }
    let authority = frame.authority.clone();
    let result = tokio::task::spawn_blocking(move || read(&crate::rc::rc_dir()?, &frame)).await;
    if let Err(error) = authority.check() {
        return Frame::error_response(id, error);
    }
    Frame::response(
        id,
        result
            .ok()
            .and_then(Result::ok)
            .unwrap_or_else(|| json!({"status":"unknown"})),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::NativeSourceRef;
    #[test]
    fn inbox_claim_follows_the_authenticated_author_across_handover() {
        let tmp = tempfile::tempdir().unwrap();
        crate::rc::with_agit_home(tmp.path(), || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async{
                let (registry,mut grant)=crate::rc::cloud::ingress::tests::controller_fixture();
                let old=registry.admitted(grant.clone()).await.unwrap();
                let client=uuid::Uuid::new_v4().to_string();
                let query=|actor:&str|Frame::request("session.enqueueReceipt",json!({
                    "controller_actor":{"issuer":"https://cloud.example","account_id":actor},
                    "session_id":"native","native_session_id":"forged","source_id":"forged",
                    "client_msg_id":client,"queue":"inbox","access_ceiling":"control"
                }));
                let direct=registry.client(grant.caller.clone(),grant.expires_at_ms);
                assert!(direct.authorize(query("author")).is_err());
                let original=old.authorize(query("author")).unwrap();
                assert_eq!(original.params.as_ref().unwrap()["native_session_id"],"native");
                assert_eq!(original.params.as_ref().unwrap()["source_id"],Value::Null);
                let account=json!(["https://cloud.example","author"]).to_string();
                let key=native_inbox::receipt_key(WORKSPACE,WORKSPACE,None,"native",&account,&client).unwrap();
                let dir=tmp.path().join("native-inbox");
                std::fs::create_dir_all(&dir).unwrap();
                let file=dir.join(format!("{key}.json"));
                std::fs::write(&file,br#"{"digest":"private","status":"queued"}"#).unwrap();
                grant.id="replacement".into();
                grant.source.id="other".into();
                grant.session_controller.as_mut().unwrap().generation+=1;
                let current=registry.admitted(grant).await.unwrap();
                assert!(original.authority.check().is_err());
                let fresh=current.authorize(query("author")).unwrap();
                fresh.authority.check().unwrap();
                assert_eq!(read(tmp.path(),&fresh).unwrap(),json!({"status":"queued"}));
                assert!(read(tmp.path(),&current.authorize(query("other")).unwrap()).is_err());
                assert_eq!(std::fs::read_dir(dir).unwrap().count(),1);
            });
        });
    }

    #[test]
    fn shared_queue_reads_a_durable_claim_and_matches_the_native_message_without_resubmission()
    -> crate::Result<()> {
        let tmp = tempfile::tempdir()?;
        let request = native_queue::Request {
            source: NativeSourceRef {
                source_id: "home".into(),
                generation: 1,
            },
            native_id: uuid::Uuid::new_v4().to_string(),
            account: "author".into(),
            hub: WORKSPACE.into(),
            workspace_id: WORKSPACE.into(),
            client_id: uuid::Uuid::new_v4().to_string(),
            message: "private".into(),
            username: None,
            receipts: tmp.path().join("shared-native-queue"),
        };
        let mut probe = Frame::request(
            "session.enqueueReceipt",
            json!({"queue":"shared","client_msg_id":request.client_id,
            "source_id":"home","native_session_id":request.native_id}),
        );
        probe.caller = Some(crate::protocol::CallerClaim {
            workspace_id: WORKSPACE.into(),
            account_id: Some(request.account.clone()),
            username: None,
            role: "operator".into(),
        });
        assert!(read(tmp.path(), &probe).is_err());
        assert!(!request.receipts.exists());
        let mut claim = request.claim_with_capacity(true)?;
        assert_eq!(read(tmp.path(), &probe)?, json!({"status":"unknown"}));
        claim.receipt.status = "rejected".into();
        claim.save()?;
        assert_eq!(read(tmp.path(), &probe)?, json!({"status":"refused"}));
        let log = tmp.path().join("rollout.jsonl");
        let id = claim.receipt.client_id.clone();
        claim.receipt.status = "queued".into();
        claim.receipt.log_path = Some(log.clone());
        claim.save()?;
        drop(claim);
        assert_eq!(read(tmp.path(), &probe)?, json!({"status":"queued"}));
        let lines = [
            json!({"type":"session_meta","payload":{"id":request.native_id}}),
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"other"}}),
            json!({"type":"event_msg","payload":{"type":"user_message","client_id":request.client_id}}),
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"matched"}}),
            json!({"type":"event_msg","payload":{"type":"user_message","client_id":id,"text":"private"}}),
        ];
        let mut transcript = format!("{}\n{}\n{}\n{}\n", lines[0], lines[1], lines[2], lines[3]);
        transcript.push_str(&"x".repeat(5 * 1024 * 1024));
        transcript.push_str(&format!("\n{}\n", lines[4]));
        std::fs::write(&log, transcript)?;
        assert_eq!(read(tmp.path(), &probe)?, json!({"status":"queued"}));
        for _ in 0..2 {
            assert_eq!(
                read(tmp.path(), &probe)?,
                json!({"status":"accepted","turn_id":"matched"})
            );
        }
        let original = request.claim_with_capacity(true)?;
        assert_eq!(original.receipt.status, "queued");
        assert_eq!(original.receipt.log_cursor, 0);
        std::fs::write(&log, format!("{}\n", lines[0]))?;
        assert_eq!(read(tmp.path(), &probe)?, json!({"status":"queued"}));
        probe.params.as_mut().unwrap()["source_id"] = json!("copy");
        assert!(read(tmp.path(), &probe).is_err());
        Ok(())
    }
}
