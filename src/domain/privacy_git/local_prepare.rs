//! Offline preparation owns its source copy and never resolves or publishes a remote plan.

use super::*;
use crate::domain::session_privacy::{AccountIdentity, SessionPrivacy, SessionPrivacyConfig};
use crate::hub::{identity::RemoteIdentity, privacy::sessions::SessionPrivacyResponse};
use std::{ffi::OsString, time::Instant};

const ENTRY: &str = "__prepare-session-local-v1";
thread_local! { static REFERENCE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
thread_local! {
    static STAGES: std::cell::RefCell<Option<BTreeMap<&'static str, f64>>> = const { std::cell::RefCell::new(None) };
}
pub(crate) fn stage() -> Option<Instant> {
    STAGES.with(|stages| stages.borrow().as_ref().map(|_| Instant::now()))
}
pub(crate) fn record_stage(name: &'static str, started: Option<Instant>) {
    if let Some(started) = started {
        STAGES.with(|stages| {
            if let Some(stages) = stages.borrow_mut().as_mut() {
                *stages.entry(name).or_default() += started.elapsed().as_secs_f64();
            }
        });
    }
}

pub(crate) fn reference() -> bool {
    REFERENCE.with(std::cell::Cell::get)
}

pub fn entry(args: &[OsString]) -> Option<i32> {
    if args.get(1)?.to_str()? == "__record-pi-local-v1" {
        return Some(match record_pi(args) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("local capture failed: {error:#}");
                4
            }
        });
    }
    if args.get(1)?.to_str()? != ENTRY {
        return None;
    }
    let result = (|| -> Result<()> {
        ensure!(
            args.len() == 5 || (args.len() == 6 && args[5] == "--reference"),
            "usage: agit {ENTRY} LOCAL_REPOSITORY BRANCH NEW_OUTPUT_DIRECTORY [--reference]"
        );
        REFERENCE.with(|reference| reference.set(args.len() == 6));
        let (source, branch, output) = (&args[2], &args[3], &args[4]);
        let source = Path::new(source).canonicalize()?;
        ensure!(
            source.is_dir(),
            "source must be an existing local repository"
        );
        let branch = branch.to_str().context("branch must be UTF-8")?;
        ensure!(!branch.starts_with('-'), "invalid branch");
        let source_repo = Repo::at(&source).local_objects_only();
        source_repo.git(&["check-ref-format", &format!("refs/heads/{branch}")])?;
        source_repo.git(&[
            "rev-parse",
            "--verify",
            &format!("refs/heads/{branch}^{{commit}}"),
        ])?;
        let output = Path::new(output);
        fs::create_dir(output).context("output directory must not already exist")?;
        let output = output.canonicalize()?;
        let copy = output.join("source");
        let started = Instant::now();
        let cloned = crate::infra::git_runtime::command()
            .args([
                "clone",
                "--no-hardlinks",
                "--no-checkout",
                "--single-branch",
                "--no-tags",
                "--branch",
                branch,
                "--",
            ])
            .arg(&source)
            .arg(&copy)
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()?;
        ensure!(
            cloned.status.success(),
            "cannot copy local source repository"
        );
        let source_repo = Repo::at(&copy).local_objects_only();
        // Uncommitted repository policy is local authority, independent of the captured Git tree.
        PrivacyPolicy::load(&Repo::at(&source))?.save(&source_repo)?;
        let copied = started.elapsed().as_secs_f64();
        let branch = branch.to_owned();
        let plan = crate::domain::repo::publication::PublicationPlan::freeze_selected(
            &source_repo,
            std::slice::from_ref(&branch),
        )?;
        let identity = RemoteIdentity::new(
            "https://offline.invalid",
            "00000000-0000-0000-0000-000000000001",
        )?;
        let account = AccountIdentity::new(&identity.hub, "offline-measurement")?;
        let mut session_ids = BTreeSet::new();
        for oid in plan.commit_objects() {
            let metadata = crate::domain::storage::metadata_local(&copy, oid)?;
            if metadata.is_session_line() {
                ensure!(
                    metadata.session_privacy.as_ref().is_none_or(
                        |p| p.scheme == crate::domain::session_privacy::SessionScheme::Plain
                    ),
                    "offline delivery requires plain source sessions"
                );
                session_ids.insert(metadata.session);
            }
        }
        ensure!(session_ids.len() == 1, "select exactly one logical session");
        let delivery =
            delivery::Delivery::offline(identity.clone(), account.clone(), &session_ids)?;
        let mut configs = BTreeMap::new();
        for session in &session_ids {
            let target = delivery.session(session)?.to_owned();
            configs.insert(
                target.clone(),
                SessionPrivacyResponse {
                    config: SessionPrivacyConfig {
                        repository_id: identity.agent_id.clone(),
                        session_id: target,
                        privacy: SessionPrivacy::new(Some(account.clone()))?,
                        revision: 1,
                        created_at: "2000-01-01T00:00:00Z".into(),
                    },
                    owner_key: None,
                },
            );
        }
        let selected = sessions::SessionPublicationPlan {
            identity,
            remote: Default::default(),
            configs,
            delivery: Some(delivery),
            sources: None,
            pins: Default::default(),
            asking_again: Default::default(),
            fork_sources: Default::default(),
            pinned_source: None,
            switched: Vec::new(),
            carried_records_proof: true,
            to_register: Vec::new(),
        };
        eprintln!(
            "Local source copied in {copied:.3}s; preparing {} snapshots (no Hub lookup or upload).",
            plan.commit_objects().len()
        );
        STAGES.with(|stages| *stages.borrow_mut() = Some(BTreeMap::new()));
        let preparing = Instant::now();
        let prepared = ProjectedHistory::prepare_sessions(
            &source_repo,
            std::slice::from_ref(&branch),
            &selected,
            &[],
        )?;
        let seconds = preparing.elapsed().as_secs_f64();
        let heads = prepared
            .plan()
            .heads()
            .iter()
            .map(|head| json!({"name":head.name(),"oid":head.oid()}))
            .collect::<Vec<_>>();
        let report = json!({"schema_version":1,"operation":"local_session_preparation",
            "source_copy_seconds":copied,"preparation_seconds":seconds,
            "snapshots":plan.commit_objects().len(),"heads":heads,
            "reports":prepared.reports(),"manifest":prepared.session_manifest(),
            "stages":STAGES.with(|stages| stages.borrow().clone()), "reference":reference(),
            "published_repository":prepared.repo().root(),"uploaded":false});
        let bytes = serde_json::to_vec_pretty(&report)?;
        fs::write(output.join("result.json"), &bytes)?;
        println!("{}", serde_json::to_string(&report)?);
        Ok(())
    })();
    Some(match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("local preparation failed: {error:#}");
            4
        }
    })
}

fn record_pi(args: &[OsString]) -> Result<()> {
    use crate::domain::{storage, transcript};
    use sha2::{Digest, Sha256};
    use std::io::BufRead;
    let [_, _, input, output] = args else {
        anyhow::bail!("usage: agit __record-pi-local-v1 PI_JSONL NEW_REPOSITORY");
    };
    ensure!(
        std::fs::metadata(input)?.len() <= storage::MAX_MATERIALIZED_BYTES as u64,
        "capture input exceeds the session storage budget"
    );
    let output = Path::new(output);
    ensure!(
        !output.exists(),
        "capture repository must not already exist"
    );
    let repo = Repo::init(output)?;
    for (key, value) in [
        ("user.name", "Local preparation"),
        ("user.email", "local@offline.invalid"),
        ("commit.gpgsign", "false"),
        ("core.hooksPath", "/dev/null"),
    ] {
        repo.git(&["config", key, value])?;
    }
    repo.git(&["checkout", "-b", "session"])?;
    let session = format!(
        "agit-{}",
        &hex::encode(Sha256::digest(fs::read(input)?))[..40]
    );
    let metadata = Meta::new(session.clone(), "pi".into(), String::new());
    let mut sequence = String::new();
    let mut count = 0usize;
    let mut turns = 0u32;
    let mut dirty = false;
    let started = Instant::now();
    let settle = |sequence: &str, turn: u32| -> Result<()> {
        fs::write(output.join(meta::LOG_FILE), sequence)?;
        fs::write(output.join(meta::VIEW_FILE), sequence)?;
        let mut current = metadata.clone();
        current.turn = Some(turn);
        meta::write(output, &current)?;
        repo.add_all()?;
        repo.commit(&format!("Local captured turn {turn}"))?;
        Ok(())
    };
    for line in std::io::BufReader::new(fs::File::open(input)?).lines() {
        let line = line?;
        let content: serde_json::Value = serde_json::from_str(&line)?;
        let user = content["type"] == "message" && content["message"]["role"] == "user";
        if user && dirty && turns > 0 {
            settle(&sequence, turns)?;
        }
        if user {
            turns += 1;
        }
        let envelope = transcript::Envelope {
            source: "pi".into(),
            session_id: session.clone(),
            object_hash: transcript::object_hash(&content),
            content,
        };
        let line = storage::envelope_line(&envelope);
        let id = storage::canonical_event_id(&line);
        let path = output.join(meta::event_path(&id)?);
        fs::create_dir_all(path.parent().context("event path has no parent")?)?;
        fs::write(path, line)?;
        sequence.push_str(&id);
        sequence.push('\n');
        count += 1;
        dirty = true;
    }
    ensure!(turns > 0, "capture contains no user turns");
    settle(&sequence, turns)?;
    println!(
        "{}",
        json!({"operation":"local_pi_capture","records":count,"turns":turns,
        "session":session,"seconds":started.elapsed().as_secs_f64(),"repository":output})
    );
    Ok(())
}
