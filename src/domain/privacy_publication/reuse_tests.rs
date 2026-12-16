use super::*;
use crate::domain::redact::Persona;
use std::time::Instant;

fn history(turns: usize) -> String {
    let session = format!("agit-{}", "a".repeat(40));
    let mut rows = String::new();
    for index in 0..turns {
        let call = format!("tool-{index}");
        let block = json!({"type":"image","source":{"type":"base64","media_type":"image/png",
                "data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC"}});
        let values = [
            json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":format!("Request {index} fixture-manually-blocked-value /Users/test/work/src.rs")},block]}}),
            json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":call,"name":"Shell","input":{
                    "command":"printf synthetic","label":"same-value","access_token":"same-value","nested":{"session_id":"business-id","result":42}}}]}}),
            json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":call,"content":[
                    {"type":"text","text":format!("Output {index} {}", "synthetic log ".repeat(128))}],"is_error":index%2==0}]}}),
            json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Internal fixture reasoning"},{"type":"text","text":format!("Reply {index}")}]}}),
        ];
        for value in values {
            rows.push_str(&format!("{value}\n"));
        }
    }
    transcript::wrap_lines(&rows, "claude-code", &session)
}

fn compare(log: &str, redactor: &Redactor, policy: &PrivacyPolicy) -> (f64, f64) {
    let meta = Meta::new(
        format!("agit-{}", "a".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    let mut expected_aliases = PathAliasStore::default();
    let before = Instant::now();
    let mut expected = storage::without_validation_cache(|| {
        project_session(
            policy,
            &mut expected_aliases,
            Some("fixture"),
            log,
            log,
            &meta,
            redactor,
        )
    })
    .unwrap();
    let direct = before.elapsed().as_secs_f64();
    let mut actual_aliases = PathAliasStore::default();
    let before = Instant::now();
    let mut actual = project_session(
        policy,
        &mut actual_aliases,
        Some("fixture"),
        log,
        log,
        &meta,
        redactor,
    )
    .unwrap();
    let cached = before.elapsed().as_secs_f64();
    assert_eq!(expected.public_value(), actual.public_value());
    assert_eq!(
        expected.private.session_bytes().unwrap().0.as_str(),
        actual.private.session_bytes().unwrap().0.as_str()
    );
    assert_eq!(
        expected.private.session_bytes().unwrap().1.as_str(),
        actual.private.session_bytes().unwrap().1.as_str()
    );
    assert_eq!(expected.private.path_aliases, actual.private.path_aliases);
    assert_eq!(expected_aliases, actual_aliases);
    let session = format!("agit-{}", "b".repeat(40));
    assert_eq!(
        expected.prepare_git(&session).unwrap(),
        actual.prepare_git(&session).unwrap()
    );
    (direct, cached)
}

#[test]
fn validation_reuse_preserves_context_tools_images_reports_recovery_and_rule_changes() {
    let name = "domain::privacy_publication::reuse_tests::validation_reuse_preserves_context_tools_images_reports_recovery_and_rule_changes";
    if crate::rc::in_isolated_test(name) {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    // Namespace isolation keeps policy mutations local to this contract.
    unsafe {
        std::env::set_var("AGIT_HOME", home.path());
    }
    crate::domain::privacy::worker::check_in_process();
    let redactor = Redactor::new(Persona::default());
    let log = history(3);
    storage::clear_validation_cache();
    let clean = json!([{"label":"fixture-manually-blocked-value"}]);
    compare(&log, &redactor, &PrivacyPolicy::default());
    crate::domain::privacy::service::manage(
        None,
        crate::domain::privacy::management::Command {
            action: "add".into(),
            global: true,
            id: None,
            name: Some("validation-rule".into()),
            secret: Some("fixture-manually-blocked-value".into()),
        },
    )
    .unwrap();
    let blocked = redactor.try_scrub_json_durable(&clean).unwrap();
    assert!(
        !blocked
            .value
            .to_string()
            .contains("fixture-manually-blocked-value")
    );
    let mut policy = PrivacyPolicy::default();
    compare(&log, &redactor, &policy);
    compare(&log, &redactor, &policy);
    policy.attachments = crate::domain::privacy::AttachmentMode::Omit;
    compare(&log, &redactor, &policy);
    crate::domain::privacy::service::manage(
        None,
        crate::domain::privacy::management::Command {
            action: "add".into(),
            global: true,
            id: None,
            name: Some("validation-scalar".into()),
            secret: Some("42".into()),
        },
    )
    .unwrap();
    assert!(redactor.try_scrub_json_durable(&json!(42)).is_err());
}
#[test]
#[ignore = "local timing probe with a real privacy worker; not a required CI benchmark"]
fn measure_validation_reuse_against_direct_projection() {
    let home = tempfile::tempdir().unwrap();
    let dependency_home = std::env::var_os("AGIT_UPLOAD_PERF_HOME");
    // Run this probe alone with a matching worker and private copies of any supplied inputs.
    unsafe {
        std::env::set_var(
            "AGIT_HOME",
            dependency_home
                .as_deref()
                .unwrap_or(home.path().as_os_str()),
        );
    }
    let fixture = std::env::var_os("AGIT_UPLOAD_PERF_FIXTURE")
        .map(std::fs::read_to_string)
        .transpose()
        .unwrap();
    let redactor = Redactor::new(Persona::default());
    let policy = PrivacyPolicy::default();
    let mut samples = Vec::new();
    for run in 0..3 {
        crate::domain::privacy::service::invalidate();
        storage::clear_validation_cache();
        let mut direct = 0.;
        let mut cached = 0.;
        let logs: Vec<String> = if let Some(fixture) = &fixture {
            let lines: Vec<_> = fixture.split_inclusive('\n').collect();
            [1, 2, 3, 4]
                .into_iter()
                .map(|quarter| lines[..lines.len() * quarter / 4].concat())
                .collect()
        } else {
            (1..=16).map(history).collect()
        };
        for log in logs {
            let times = compare(&log, &redactor, &policy);
            direct += times.0;
            cached += times.1;
            eprintln!(
                "VALIDATION_REUSE_SNAPSHOT {run} {} {:.6} {:.6}",
                log.len(),
                times.0,
                times.1
            );
        }
        samples.push((direct, cached));
        eprintln!("VALIDATION_REUSE_RUN {run} {direct:.6} {cached:.6}");
    }
    eprintln!("VALIDATION_REUSE_SECONDS {samples:?}");
}
