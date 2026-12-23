use super::*;
use crate::domain::repo::Repo;
use crate::domain::{
    meta::{self, Meta},
    storage, transcript,
};
use serde_json::json;

fn save(
    repo: &Repo,
    log: &str,
    sid: &str,
    author: &str,
    date: &str,
    layout: meta::LayoutVersion,
    turn: u32,
) -> String {
    save_runtime(repo, log, sid, "claude-code", author, date, layout, turn)
}

#[allow(clippy::too_many_arguments)]
fn save_runtime(
    repo: &Repo,
    log: &str,
    sid: &str,
    runtime: &str,
    author: &str,
    date: &str,
    layout: meta::LayoutVersion,
    turn: u32,
) -> String {
    let mut metadata = Meta::new(sid.into(), runtime.into(), "/fixture".into());
    metadata.layout = layout;
    metadata.turn = Some(turn);
    // Every version carries the largest metadata agit writes: a reader with a smaller cap fails
    // each of these reads instead of attributing the save.
    metadata.milestone = Some(String::new());
    let unpadded = meta::to_text(&metadata).unwrap().len();
    metadata.milestone = Some("x".repeat(meta::MAX_BYTES - unpadded));
    let text = meta::to_text(&metadata).unwrap();
    assert_eq!(text.len(), meta::MAX_BYTES);
    std::fs::create_dir_all(repo.root().join("session")).unwrap();
    std::fs::write(repo.root().join(meta::FILE), text).unwrap();
    match layout {
        meta::LayoutVersion::V0 => {
            std::fs::write(repo.root().join(meta::LEGACY_LOG_FILE), log).unwrap()
        }
        meta::LayoutVersion::V1 => storage::write_snapshot(repo.root(), log, log).unwrap(),
    }
    commit(repo, author, date)
}

fn commit(repo: &Repo, author: &str, date: &str) -> String {
    repo.add_all().unwrap();
    let out = std::process::Command::new("git")
        .current_dir(repo.root())
        .args(["commit", "-qm", "Save conversation"])
        .env("GIT_AUTHOR_NAME", author)
        .env("GIT_AUTHOR_EMAIL", format!("{author}@example.com"))
        .env("GIT_COMMITTER_NAME", "Recorder")
        .env("GIT_COMMITTER_EMAIL", "recorder@example.com")
        .env("GIT_AUTHOR_DATE", "2020-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", date)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    repo.git(&["rev-parse", "HEAD"]).unwrap().trim().into()
}

fn record(sid: &str, role: &str, text: &str) -> String {
    transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":role,"message":{"role":role,"content":text}})
        ),
        "claude-code",
        sid,
    )
}

fn sent(sid: &str, role: &str, text: &str, at: &str) -> String {
    transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":role,"message":{"role":role,"content":text},"timestamp":at})
        ),
        "claude-code",
        sid,
    )
}

fn query() -> Query {
    Query {
        author: "ALICE".into(),
        since: "2026-10-01".into(),
        before: "2026-10-03".into(),
        session: None,
        cursor: None,
        limit: Some(1),
        assistant: Assistant::All,
        select_by: SelectBy::Sent,
    }
}

/// Hub attribution as a fixture: the supplied facts, filtered the way the Hub filters them.
#[derive(Default)]
struct Fixed {
    facts: Facts,
    aliases: Vec<Alias>,
    accepted: BTreeSet<String>,
}

impl Attribution for Fixed {
    fn aliases(&mut self, sessions: &[String]) -> Result<Vec<Alias>> {
        Ok(self
            .aliases
            .iter()
            .filter(|alias| sessions.contains(&alias.logical) || sessions.contains(&alias.public))
            .cloned()
            .collect())
    }

    fn facts(&mut self, request: &FactsRequest) -> Result<Facts> {
        let (from, before) = (instant(&request.from)?, instant(&request.before)?);
        let mut facts = self.facts.clone();
        facts.publications.retain(|publication| {
            let at = reported(&publication.published_at).unwrap();
            at >= from
                && at < before
                && (request.sessions.is_empty()
                    || request.sessions.contains(&publication.session)
                    || request.sessions.contains(&publication.public_session))
        });
        Ok(facts)
    }

    fn missing(&mut self, commits: &[String]) -> Result<Reason> {
        let mut missing = Reason::default();
        for commit in commits.iter().filter(|c| !self.accepted.contains(*c)) {
            missing.note(commit);
        }
        Ok(missing)
    }
}

fn read(repo: &Repo, attribution: &mut impl Attribution, query: &Query) -> Result<Page> {
    page(
        &mut local::LocalStore::new(repo),
        attribution,
        "alice/work",
        "local-fixture",
        query,
    )
}

pub(crate) fn saved_user_messages(repo: &Repo) -> Vec<(String, String)> {
    let mut query = query();
    query.author = repo
        .git(&["show", "-s", "--format=%ae", "HEAD"])
        .unwrap()
        .trim()
        .into();
    let saved = repo.git(&["show", "-s", "--format=%ct", "HEAD"]).unwrap();
    let saved = chrono::DateTime::from_timestamp(saved.trim().parse().unwrap(), 0).unwrap();
    query.since = (saved - chrono::Duration::hours(1)).to_rfc3339();
    query.before = (saved + chrono::Duration::hours(1)).to_rfc3339();
    let mut result = Vec::new();
    loop {
        let page = read(repo, &mut Fixed::default(), &query).unwrap();
        assert!(!page.incomplete, "{:?}", page.reasons);
        for entry in page.contributions {
            for message in entry
                .messages
                .into_iter()
                .filter(|message| message.role == "user")
            {
                result.push((entry.commit.clone(), message.text));
            }
        }
        query.cursor = page.next_cursor;
        if !page.has_more {
            return result;
        }
        assert!(query.cursor.is_some());
    }
}

/// Every page of a query; `between` runs after the first page.
fn pages(
    repo: &Repo,
    attribution: &mut impl Attribution,
    mut query: Query,
    mut between: impl FnMut(),
) -> Vec<Page> {
    let mut result = Vec::new();
    loop {
        let page = read(repo, attribution, &query).unwrap();
        assert_eq!(page.has_more, page.next_cursor.is_some());
        let next = page.next_cursor.clone();
        if next.is_some() {
            assert_ne!(query.cursor, next, "every continuation makes progress");
        }
        result.push(page);
        if next.is_none() {
            return result;
        }
        if result.len() == 1 {
            between();
        }
        query.cursor = next;
    }
}

fn texts(pages: &[Page]) -> Vec<(String, String)> {
    pages
        .iter()
        .flat_map(|page| &page.contributions)
        .flat_map(|c| {
            c.messages
                .iter()
                .map(|m| (c.commit.clone(), m.text.clone()))
        })
        .collect()
}

#[test]
#[ignore = "builds a long Git history; run explicitly for activity acceptance"]
fn long_history_pages_cover_every_commit_reproducibly() {
    use std::io::{BufWriter, Write};
    use std::process::{Command, Stdio};

    struct Inventory(BTreeSet<String>);
    impl Attribution for Inventory {
        fn facts(&mut self, _: &FactsRequest) -> Result<Facts> {
            Ok(Facts::default())
        }
        fn aliases(&mut self, _: &[String]) -> Result<Vec<Alias>> {
            unreachable!("no session filter")
        }
        fn missing(&mut self, commits: &[String]) -> Result<Reason> {
            assert!(commits.len() <= COVERAGE_CHUNK);
            for commit in commits {
                assert!(self.0.remove(commit), "unexpected coverage for {commit}");
            }
            Ok(Reason::default())
        }
    }

    const PROJECTED: usize = (1 << 18) + 1;
    let temp = tempfile::tempdir().unwrap();
    let repo = Repo::init(temp.path()).unwrap();
    let mut import = Command::new("git")
        .current_dir(repo.root())
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = BufWriter::new(import.stdin.take().unwrap());
    for index in 0..PROJECTED {
        writeln!(input, "commit refs/heads/projected\ncommitter Other <other@example.com> 1790812800 +0000\ndata 0").unwrap();
        if index == 0 {
            writeln!(input, "M 100644 inline privacy/envelope.json\ndata 2\n{{}}").unwrap();
        }
        writeln!(input).unwrap();
    }
    input.flush().unwrap();
    drop(input);
    assert!(import.wait().unwrap().success());
    let sid = format!("agit-{}", "a".repeat(40));
    let mut log = record(&sid, "user", "first");
    let first = save(
        &repo,
        &log,
        &sid,
        "alice",
        "2026-10-01T01:00:00Z",
        meta::LayoutVersion::V0,
        1,
    );
    log += &record(&sid, "user", "last");
    let last = save(
        &repo,
        &log,
        &sid,
        "alice",
        "2026-10-02T01:00:00Z",
        meta::LayoutVersion::V0,
        2,
    );
    let expected = [(first, "first".to_owned()), (last, "last".to_owned())];
    let run = || {
        let mut inventory = Inventory(
            repo.git(&["rev-list", "refs/heads/projected"])
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect(),
        );
        assert_eq!(inventory.0.len(), PROJECTED);
        let result = pages(&repo, &mut inventory, query(), || {});
        assert!(inventory.0.is_empty(), "unchecked projected commits");
        assert!(result.iter().all(|page| !page.incomplete));
        assert_eq!(texts(&result), expected);
        serde_json::to_value(result).unwrap()
    };
    assert_eq!(run(), run());
}

/// Pins the selection contract: committer time inside `[since, before)`, the author's own
/// commits, only text appended since the first parent, and no tool, thinking, synthetic or
/// foreign-session records. A reader that returned cumulative LOGs would repeat earlier turns; one
/// that filtered by raw `role` would leak tool results stored as user records.
///
/// Pagination is keyset-based: a save that lands after the cursor extends the result. A cursor
/// bound to a snapshot fingerprint would reject the continuation instead.
#[test]
fn saved_contributions_use_committer_time_and_continue_across_later_saves() {
    let temp = tempfile::tempdir().unwrap();
    let repo = Repo::init(temp.path()).unwrap();
    let sid = format!("agit-{}", "a".repeat(40));
    let foreign = format!("agit-{}", "b".repeat(40));
    let mut log = record(&sid, "user", "before range");
    save(
        &repo,
        &log,
        &sid,
        "alice",
        "2026-09-30T12:00:00Z",
        meta::LayoutVersion::V0,
        1,
    );
    log += &record(&sid, "user", "repeated request");
    log += &record(&sid, "assistant", "answer one");
    let first = save(
        &repo,
        &log,
        &sid,
        "alice",
        "2026-10-01T00:00:00Z",
        meta::LayoutVersion::V1,
        2,
    );
    log += &record(&sid, "user", "bob's request");
    save(
        &repo,
        &log,
        &sid,
        "bob",
        "2026-10-01T01:00:00Z",
        meta::LayoutVersion::V1,
        3,
    );
    log += &record(&sid, "user", "repeated request");
    log += &record(&foreign, "user", "foreign inherited prompt");
    log += &transcript::wrap_lines(
        &format!(
            "{}\n{}\n{}\n",
            json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"private thinking"},{"type":"text","text":"answer two"},{"type":"tool_use","id":"t1","name":"shell","input":{"command":"tool secret"}}]}}),
            json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"tool output"}]}}),
            json!({"type":"user","agit":"merge_summary","message":{"role":"user","content":"synthetic summary"}})
        ),
        "claude-code",
        &sid,
    );
    // Shares the first save's time; turn order keeps the batch in conversation order.
    let latest = save(
        &repo,
        &log,
        &sid,
        "alice",
        "2026-10-01T00:00:00Z",
        meta::LayoutVersion::V1,
        4,
    );
    log += &record(&sid, "user", "at exclusive end");
    save(
        &repo,
        &log,
        &sid,
        "alice",
        "2026-10-03T00:00:00Z",
        meta::LayoutVersion::V1,
        5,
    );
    let mut late = String::new();
    let pages = pages(&repo, &mut Fixed::default(), query(), || {
        log += &record(&sid, "user", "saved while paginating");
        late = save(
            &repo,
            &log,
            &sid,
            "alice",
            "2026-10-02T00:00:00Z",
            meta::LayoutVersion::V1,
            6,
        );
    });
    assert!(pages.iter().all(|page| !page.incomplete));
    assert_eq!(
        texts(&pages),
        [
            (first.clone(), "repeated request".into()),
            (first.clone(), "answer one".into()),
            (latest.clone(), "repeated request".into()),
            (latest.clone(), "answer two".into()),
            (late, "saved while paginating".into()),
        ]
    );
    let contribution = &pages[0].contributions[0];
    assert_eq!(contribution.saved_at, "2026-10-01T00:00:00Z");
    assert_eq!(contribution.time_basis, TimeBasis::CommittedAt);
    assert_eq!(contribution.turn, Some(2));
    assert_eq!(contribution.messages[0].role, "user");

    repo.git(&["checkout", "-qb", "forked-session"]).unwrap();
    let forked_sid = format!("agit-{}", "d".repeat(40));
    log += &record(&forked_sid, "user", "fork contribution");
    save(
        &repo,
        &log,
        &forked_sid,
        "alice",
        "2026-10-02T12:00:00Z",
        meta::LayoutVersion::V1,
        1,
    );
    let mut fork = query();
    fork.session = Some("forked-session".into());
    fork.limit = Some(200);
    let fork = read(&repo, &mut Fixed::default(), &fork).unwrap();
    assert!(!fork.incomplete);
    assert_eq!(fork.contributions.len(), 1);
    assert_eq!(fork.contributions[0].messages[0].text, "fork contribution");

    let mut by_email = query();
    by_email.author = "alice@example.com".into();
    by_email.session = Some(sid);
    let page = read(&repo, &mut Fixed::default(), &by_email).unwrap();
    by_email.cursor = page.next_cursor;
    by_email.author = "bob".into();
    assert!(
        read(&repo, &mut Fixed::default(), &by_email)
            .unwrap_err()
            .is::<RequestError>(),
        "a cursor cannot change its filters"
    );
}

#[test]
fn rewritten_snapshot_returns_its_own_records_across_pages_and_reports_the_commit_once() {
    let temp = tempfile::tempdir().unwrap();
    let repo = Repo::init(temp.path()).unwrap();
    let sid = format!("agit-{}", "a".repeat(40));
    let original = record(&sid, "user", "original question");
    let retained = record(&sid, "assistant", "retained answer");
    let removed = record(&sid, "user", "removed question");
    let parent = format!("{original}{removed}{retained}");
    save(
        &repo,
        &parent,
        &sid,
        "alice",
        "2026-09-30T00:00:00Z",
        meta::LayoutVersion::V1,
        1,
    );
    let rewritten = format!("{retained}{original}");
    let commit = save(
        &repo,
        &rewritten,
        &sid,
        "alice",
        "2026-10-01T00:00:00Z",
        meta::LayoutVersion::V1,
        2,
    );
    let result = pages(&repo, &mut Fixed::default(), query(), || {});
    assert!(result.len() > 1);
    assert_eq!(
        texts(&result),
        [
            (commit.clone(), "retained answer".into()),
            (commit.clone(), "original question".into())
        ]
    );
    let reasons = &result.last().unwrap().reasons;
    assert_eq!(reasons.len(), 1);
    assert_eq!(reasons["rewritten_log"].count, 1);
    let examples: Vec<_> = result
        .iter()
        .filter_map(|page| page.reasons.get("rewritten_log"))
        .flat_map(|reason| &reason.examples)
        .collect();
    assert_eq!(examples, [&commit]);
}

/// Pins chunking and completeness across pages: long text splits on UTF-8 boundaries with byte
/// offsets that concatenate back to the message, and an unreadable contribution on an earlier
/// page keeps `incomplete` set on the last one. A per-page flag would let a reader that only
/// inspects the final page report a partial result as complete.
#[test]
fn message_chunks_preserve_utf8_and_incompleteness_spans_pages() {
    let temp = tempfile::tempdir().unwrap();
    let repo = Repo::init(temp.path()).unwrap();
    let broken = format!("agit-{}", "e".repeat(40));
    let mut metadata = Meta::new(broken, "claude-code".into(), "/fixture".into());
    metadata.turn = Some(1);
    std::fs::create_dir_all(repo.root().join("session")).unwrap();
    std::fs::write(
        repo.root().join(meta::FILE),
        serde_json::to_vec(&metadata).unwrap(),
    )
    .unwrap();
    std::fs::write(repo.root().join(meta::LOG_FILE), "broken\n").unwrap();
    let unreadable = commit(&repo, "alice", "2026-10-01T00:00:00Z");
    let sid = format!("agit-{}", "c".repeat(40));
    // Fixture data exercises UTF-8 chunk boundaries.
    let text = "你好".repeat(60_000);
    save(
        &repo,
        &record(&sid, "assistant", &text),
        &sid,
        "alice",
        "2026-10-01T01:00:00Z",
        meta::LayoutVersion::V1,
        1,
    );
    let pages = pages(&repo, &mut Fixed::default(), query(), || {
        repo.git(&["branch", "another-session"]).unwrap();
    });
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0].reasons["unreadable_commit"].examples, [unreadable]);
    let last = pages.last().unwrap();
    assert!(last.incomplete);
    assert_eq!(last.reasons["unreadable_commit"].count, 1);
    let chunks: Vec<_> = pages
        .iter()
        .flat_map(|page| &page.contributions)
        .flat_map(|c| &c.messages)
        .collect();
    assert_eq!(chunks.len(), 2);
    assert!(!chunks[0].text_complete);
    assert!(chunks[1].text_complete);
    assert_eq!(chunks[1].text_offset, chunks[0].text.len());
    assert_eq!(format!("{}{}", chunks[0].text, chunks[1].text), text);
}

pub(crate) fn assert_unattributed_projection(repo: &Repo, commit: &str) {
    let missing = read(repo, &mut Fixed::default(), &query()).unwrap();
    assert!(missing.incomplete);
    assert!(
        missing.reasons["missing_publication_metadata"]
            .examples
            .iter()
            .any(|id| id == commit)
    );
    assert!(missing.contributions.is_empty());
}

/// Real publication output retains source Git headers and a separate logical session identity.
/// Attribution must come from accepted Hub records: without them the projected commits make the
/// result incomplete rather than empty-and-complete, and with them the message reports the
/// logical session, the saving account and the acceptance time.
pub(crate) fn assert_encrypted_publication_activity(
    repo: &Repo,
    manifest: &crate::domain::session_privacy::SessionPublicationManifest,
) {
    use crate::domain::session_privacy::{CommitterAttribution, PublishedSnapshot};
    let mut attribution = Fixed {
        facts: Facts {
            account: Some(Account {
                id: "writer-bob".into(),
                username: "bob".into(),
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut accepted = BTreeSet::new();
    for entry in &manifest.snapshots {
        if let PublishedSnapshot::SessionOwnerV2 { snapshot, .. } = entry {
            let binding = &snapshot.binding;
            accepted.insert(snapshot.published_commit.clone());
            attribution.aliases.push(Alias {
                logical: binding.session_id.clone(),
                public: binding.published_session_id.clone(),
            });
            if let CommitterAttribution::Account { account_id } = &binding.committer
                && account_id == "writer-bob"
            {
                attribution.facts.publications.push(Publication {
                    commit: snapshot.published_commit.clone(),
                    session: binding.session_id.clone(),
                    public_session: binding.published_session_id.clone(),
                    source_commit: binding.source_commit.clone(),
                    account_id: account_id.clone(),
                    username: Some("bob".into()),
                    published_at: "2026-10-01T12:00:00+00:00".into(),
                });
            }
        }
    }
    attribution
        .facts
        .publications
        .sort_by(|a, b| a.commit.cmp(&b.commit));
    let mut query = query();
    query.author = "writer-bob".into();
    query.limit = Some(50);
    let page = |attribution: &mut Fixed, query: &Query| {
        super::page(
            &mut local::LocalStore::new(repo),
            attribution,
            "alice/work",
            "encrypted",
            query,
        )
        .unwrap()
    };
    let publication = attribution.facts.publications[0].clone();
    assert_unattributed_projection(repo, &publication.commit);
    attribution.accepted = accepted;
    query.session = Some(format!("agit-{}", "b".repeat(40)));
    let result = page(&mut attribution, &query);
    assert!(!result.incomplete, "{:?}", result.reasons);
    assert_eq!(result.contributions.len(), 1);
    let contribution = &result.contributions[0];
    assert_eq!(contribution.messages.len(), 1);
    assert_eq!(contribution.messages[0].text, "Private session Alice");
    assert_eq!(contribution.session, query.session.unwrap());
    assert_eq!(contribution.time_basis, TimeBasis::PublishedAt);
    assert_eq!(contribution.saved_at, "2026-10-01T12:00:00Z");
    assert_eq!(
        contribution.author_account_id.as_deref(),
        Some("writer-bob")
    );

    // Acceptance remains authoritative even when the source author's identity matches the query.
    query.session = Some(publication.public_session);
    query.author = "original@example.invalid".into();
    query.since = "1970-01-01".into();
    query.before = "2100-01-01".into();
    let unclaimed = page(&mut Fixed::default(), &query);
    assert!(unclaimed.incomplete);
    assert!(unclaimed.contributions.is_empty());
}

/// Pins record-window continuation: a contribution larger than one read window is emitted in
/// order across pages without skipping the commit, repeating its parent's records, or emitting
/// tool results and inherited compaction context.
///
/// With `Assistant::Last`, commentary before a tool call is dropped even though the answer that
/// follows it lies in a later read window; deciding message by message within one window would
/// keep the commentary as if it ended the turn.
#[test]
fn oversized_contributions_continue_inside_the_commit_without_repeating_tools_or_context() {
    let temp = tempfile::tempdir().unwrap();
    let repo = Repo::init(temp.path()).unwrap();
    // A view must not earn credit before or after the source arrives. Use a local
    // record as well, so filtering foreign session IDs alone cannot pass the test.
    let mut view = Meta::new(
        format!("agit-{}", "d".repeat(40)),
        "claude-code".into(),
        String::new(),
    );
    view.kind = meta::Kind::View;
    let sid = format!("agit-{}", "c".repeat(40));
    let picked =
        record(&view.session, "user", "Copied context") + &record(&sid, "user", "New request");
    storage::write_snapshot(repo.root(), &picked, &picked).unwrap();
    meta::write(repo.root(), &view).unwrap();
    commit(&repo, "alice", "2026-10-01T00:00:00Z");
    assert!(
        read(&repo, &mut Fixed::default(), &query())
            .unwrap()
            .contributions
            .is_empty()
    );
    repo.git(&["checkout", "--orphan", "original"]).unwrap();
    repo.git(&["rm", "-rf", "session"]).unwrap();
    let mut log = record(&sid, "user", &"Historical evidence. ".repeat(450_000));
    save(
        &repo,
        &log,
        &sid,
        "alice",
        "2026-09-01T00:00:00Z",
        meta::LayoutVersion::V1,
        1,
    );
    log += &record(&sid, "user", "New request");
    log += &record(&sid, "assistant", "Checking the logs first.");
    log += &transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"user","message":{"role":"user","content":[
                {"type":"tool_result","tool_use_id":"large","content":"x".repeat(24 * 1024 * 1024)}
            ]}})
        ),
        "claude-code",
        &sid,
    );
    log += &transcript::wrap_lines(
        &format!(
            "{}\n",
            json!({"type":"compacted","payload":{"replacement_history":[
                {"type":"message","role":"user","content":[{"type":"input_text","text":"Inherited context"}]}
            ]}})
        ),
        "codex",
        &sid,
    );
    let answer = "Long answer. ".repeat(30_000);
    log += &record(&sid, "assistant", &answer);
    assert!(log.len() > crate::domain::privacy_publication::MAX_INPUT_BYTES);
    save(
        &repo,
        &log,
        &sid,
        "alice",
        "2026-10-01T00:00:00Z",
        meta::LayoutVersion::V1,
        2,
    );
    for (assistant, leading) in [
        (
            Assistant::All,
            vec![("New request", 2), ("Checking the logs first.", 3)],
        ),
        (Assistant::Last, vec![("New request", 2)]),
    ] {
        let mut query = query();
        query.assistant = assistant;
        let pages = pages(&repo, &mut Fixed::default(), query, || {});
        assert!(pages.iter().all(|page| !page.incomplete));
        let output: Vec<_> = pages
            .iter()
            .flat_map(|page| &page.contributions)
            .flat_map(|c| &c.messages)
            .collect();
        let (head, tail) = output.split_at(leading.len());
        assert_eq!(
            head.iter()
                .map(|m| (m.text.as_str(), m.line))
                .collect::<Vec<_>>(),
            leading,
            "{assistant:?}"
        );
        let mut restored = String::new();
        for message in tail {
            assert_eq!(message.role, "assistant");
            assert_eq!(message.line, 6);
            assert_eq!(message.text_offset, restored.len());
            restored.push_str(&message.text);
        }
        assert_eq!(restored, answer);
        assert!(tail.last().unwrap().text_complete);
    }
}

/// Pins message-time selection: a message counts in the window it was sent in, whenever it was
/// saved. A reader that still bounded saves by `before` would drop the late save; one that
/// filtered by save time would return the message sent before `since` and the one sent after
/// `before`. A record without a time counts as sent when it was saved. Selecting by save time
/// instead returns the whole save made inside the window and nothing of the later one.
#[test]
fn messages_are_selected_by_the_time_their_harness_recorded() {
    let temp = tempfile::tempdir().unwrap();
    let repo = Repo::init(temp.path()).unwrap();
    let sid = format!("agit-{}", "e".repeat(40));
    let mut log = sent(&sid, "user", "sent before range", "2026-09-30T23:00:00Z");
    log += &record(&sid, "assistant", "untimed answer");
    let early = save(
        &repo,
        &log,
        &sid,
        "alice",
        "2026-10-01T00:30:00Z",
        meta::LayoutVersion::V1,
        1,
    );
    log += &sent(
        &sid,
        "user",
        "sent in range, saved late",
        "2026-10-02T10:00:00.5Z",
    );
    log += &sent(
        &sid,
        "assistant",
        "sent after range",
        "2026-10-03T08:00:00Z",
    );
    let late = save(
        &repo,
        &log,
        &sid,
        "alice",
        "2026-10-05T00:00:00Z",
        meta::LayoutVersion::V1,
        2,
    );
    let pages = pages(&repo, &mut Fixed::default(), query(), || {});
    assert!(pages.iter().all(|page| !page.incomplete));
    assert_eq!(
        texts(&pages),
        [
            (early.clone(), "untimed answer".into()),
            (late, "sent in range, saved late".into()),
        ]
    );
    let messages: Vec<_> = pages
        .iter()
        .flat_map(|page| &page.contributions)
        .flat_map(|c| &c.messages)
        .map(|m| (m.sent_at.as_str(), m.sent_basis))
        .collect();
    assert_eq!(
        messages,
        [
            ("2026-10-01T00:30:00Z", SentBasis::Saved),
            ("2026-10-02T10:00:00.500Z", SentBasis::Recorded),
        ]
    );
    let by_save = Query {
        select_by: SelectBy::Saved,
        ..query()
    };
    let saved = self::pages(&repo, &mut Fixed::default(), by_save, || {});
    assert_eq!(
        texts(&saved),
        [
            (early.clone(), "sent before range".into()),
            (early, "untimed answer".into()),
        ]
    );
}

/// Pins Antigravity message-time selection: `USER_INPUT` and `PLANNER_RESPONSE` steps record their
/// send time in `created_at` rather than `timestamp`, so `SelectBy::Sent` places a late-saved
/// session in the window of its `created_at` timestamps with `SentBasis::Recorded`. `SelectBy::Saved`
/// selects by the later save day instead. Without reading `created_at` for Antigravity, late-saved
/// messages fall back to commit time and miss their send-day window.
#[test]
fn antigravity_messages_are_selected_by_created_at() {
    let temp = tempfile::tempdir().unwrap();
    let repo = Repo::init(temp.path()).unwrap();
    let sid = format!("agit-{}", "f".repeat(40));
    let log = transcript::wrap_lines(
        &format!(
            "{}\n{}\n",
            json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": "2026-10-01T09:00:00Z",
                "content": "<USER_REQUEST>\nHello Antigravity\n</USER_REQUEST>"
            }),
            json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-10-01T09:00:05Z",
                "content": "Hi from model"
            }),
        ),
        "antigravity-cli",
        &sid,
    );
    let saved_commit = save_runtime(
        &repo,
        &log,
        &sid,
        "antigravity-cli",
        "alice",
        "2026-10-05T12:00:00Z",
        meta::LayoutVersion::V1,
        1,
    );

    let by_sent = pages(
        &repo,
        &mut Fixed::default(),
        Query {
            since: "2026-10-01".into(),
            before: "2026-10-02".into(),
            limit: Some(10),
            select_by: SelectBy::Sent,
            ..query()
        },
        || {},
    );
    assert!(by_sent.iter().all(|page| !page.incomplete));
    assert_eq!(
        texts(&by_sent),
        [
            (saved_commit.clone(), "Hello Antigravity".into()),
            (saved_commit.clone(), "Hi from model".into()),
        ]
    );
    let sent_meta: Vec<_> = by_sent
        .iter()
        .flat_map(|page| &page.contributions)
        .flat_map(|c| &c.messages)
        .map(|m| (m.sent_at.as_str(), m.sent_basis))
        .collect();
    assert_eq!(
        sent_meta,
        [
            ("2026-10-01T09:00:00Z", SentBasis::Recorded),
            ("2026-10-01T09:00:05Z", SentBasis::Recorded),
        ]
    );

    let saved_on_send_day = pages(
        &repo,
        &mut Fixed::default(),
        Query {
            since: "2026-10-01".into(),
            before: "2026-10-02".into(),
            limit: Some(10),
            select_by: SelectBy::Saved,
            ..query()
        },
        || {},
    );
    assert!(texts(&saved_on_send_day).is_empty());

    let saved_later = pages(
        &repo,
        &mut Fixed::default(),
        Query {
            since: "2026-10-05".into(),
            before: "2026-10-06".into(),
            limit: Some(10),
            select_by: SelectBy::Saved,
            ..query()
        },
        || {},
    );
    assert!(saved_later.iter().all(|page| !page.incomplete));
    assert_eq!(
        texts(&saved_later),
        [
            (saved_commit.clone(), "Hello Antigravity".into()),
            (saved_commit, "Hi from model".into()),
        ]
    );
    assert_eq!(
        saved_later[0].contributions[0].saved_at,
        "2026-10-05T12:00:00Z"
    );
    assert_eq!(
        saved_later[0].contributions[0].time_basis,
        TimeBasis::CommittedAt
    );
    let saved_meta: Vec<_> = saved_later
        .iter()
        .flat_map(|page| &page.contributions)
        .flat_map(|c| &c.messages)
        .map(|m| (m.sent_at.as_str(), m.sent_basis))
        .collect();
    assert_eq!(
        saved_meta,
        [
            ("2026-10-01T09:00:00Z", SentBasis::Recorded),
            ("2026-10-01T09:00:05Z", SentBasis::Recorded),
        ]
    );
}

/// Serves every commit's metadata as `body`, and counts the bytes it handed out.
struct LargeMetadata {
    body: Vec<u8>,
    served: usize,
}

impl Store for LargeMetadata {
    fn refs(&mut self) -> Result<Vec<(String, String)>> {
        unreachable!("only metadata is read")
    }
    fn branches(&self) -> &'static [&'static str] {
        unreachable!("only metadata is read")
    }
    fn rev_list(
        &mut self,
        _args: &[&str],
        _visit: &mut dyn FnMut(&str) -> Result<bool>,
    ) -> Result<()> {
        unreachable!("only metadata is read")
    }
    fn locate(&mut self, _objects: &[(&str, &str)]) -> Result<Vec<Option<(String, u64)>>> {
        unreachable!("only metadata is read")
    }
    fn read(&mut self, objects: &[(&str, &str)], maximum: usize) -> Result<Vec<Blob>> {
        assert!(self.body.len() <= maximum);
        self.served += objects.len() * self.body.len();
        Ok(objects
            .iter()
            .map(|_| Blob::Body(self.body.clone()))
            .collect())
    }
    fn blobs(&mut self, _ids: &[&str], _maximum: usize) -> Result<Vec<Blob>> {
        unreachable!("only metadata is read")
    }
}

/// Reading metadata ahead of need leaves the first contribution at least half of what the page can
/// still read: with metadata as large as agit writes, the commit needed now is read and read-ahead
/// takes no more than half of the rest. Reading the whole window before charging it ends the page
/// with no progress, and so does re-halving what is left for every chunk, which adds up to nearly
/// all of it.
#[test]
fn metadata_read_ahead_stays_within_the_page_budget() {
    let mut metadata = Meta::new(
        format!("agit-{}", "c".repeat(40)),
        "claude-code".into(),
        "/fixture".into(),
    );
    metadata.milestone = Some(String::new());
    let unpadded = meta::to_text(&metadata).unwrap().len();
    metadata.milestone = Some("x".repeat(meta::MAX_BYTES - unpadded));
    let mut store = LargeMetadata {
        body: meta::to_text(&metadata).unwrap().into_bytes(),
        served: 0,
    };
    let commits: Vec<String> = (0..16).map(|index| format!("{index:040x}")).collect();
    let commits: Vec<&str> = commits.iter().map(String::as_str).collect();
    let budget = 8 * meta::MAX_BYTES;
    let mut extractor = extract::Extractor::new(&mut store, budget);
    extractor.metas_ahead(&commits, 1).unwrap();
    assert!(extractor.has_meta(commits[0]));
    drop(extractor);
    let after_required = budget - meta::MAX_BYTES;
    assert!(
        store.served - meta::MAX_BYTES <= after_required / 2,
        "read-ahead took {} of {after_required}",
        store.served - meta::MAX_BYTES
    );
}
