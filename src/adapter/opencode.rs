//! OpenCode adapter.
//!
//! # On-disk format
//!
//! ```text
//! ~/.local/share/opencode/opencode.db     SQLite, WAL mode (with -wal/-shm companion files)
//! ```
//!
//! Storage routing recognizes classic `session` + `message`/`part`, transitional
//! `session` + `session_message`, and V2 `session_v2` + `session_message`/`session_part`.
//! A migrated V2 identity owns its metadata and content even when the classic rows remain.
//! The backing store is a set of database rows, read in two layers (format evidence lives in
//! docs/mechanism-probing/opencode-format.md):
//!
//! * listing / lookup → query the tables directly (the SQL in §5, millisecond-scale);
//! * when raw bytes are wanted → **materialize on demand** into a jsonl cache in the canonical
//!   shape of §4, then take the same "read a file" path as the other runtimes. Two
//!   materializations of a session at rest are byte-identical (verified in §4).
//!
//! # Resume
//!
//! ```bash
//! opencode --session <id>
//! ```
//!
//! Resume continues in place, so installation mints a new identity and invokes the target
//! CLI's transfer protocol. V2 uses `opencode session import`;
//! classic builds use `opencode import`. Both import into the target working directory.
//!
//! # Capability: Resumable (§8.3)
//!
//! It installs to disk (the official import writes to the database), it yields a resume command
//! that is certain to run (`opencode --session <id>`), and its last step goes through no private
//! index agit cannot observe — where it lands is the source-of-truth database itself.
//!
//! # Row mutability (why remint instead of editing in place)
//!
//! §3: streaming messages and parts change in place, and asynchronous summaries and compaction
//! can revise earlier completed rows. Completion is not a whole-prefix immutability guarantee.
//! Archive therefore records explicit observations and later revisions in its evidence LOG.
//! `time_updated` is a noise column; canonical materialization and every comparison must
//! exclude it.

use super::{Adapter, Capability, Event, EventKind, Installed, Next, Session, SessionRef};
use crate::Result;
use anyhow::{Context, bail};
use rusqlite::{Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub struct OpenCode;

pub(crate) fn skill_dir() -> Result<PathBuf> {
    skill_dir_from(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        crate::infra::config::user_home().as_deref(),
    )
}

fn skill_dir_from(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&Path>,
) -> Result<PathBuf> {
    let config = xdg_config_home
        .filter(|path| Path::new(path).is_absolute())
        .map(PathBuf::from)
        .or_else(|| home.map(|home| home.join(".config")))
        .context("neither an absolute XDG_CONFIG_HOME nor the user home is set")?;
    Ok(config.join("opencode/skills/agit"))
}

mod compaction_state;
pub(crate) use compaction_state::CompactionState;
mod storage;
mod transfer;
use storage::{Layout, db_path};

// ── Paths ────────────────────────────────────────────────────────────────────

/// RC must not inherit session rules that override its agent's approval policy.
#[cfg(test)]
pub(crate) fn validate_rc_session(database: &Path, id: &str, cwd: &Path) -> Result<()> {
    let con = open(database).ok_or_else(|| anyhow::anyhow!("OpenCode database cannot be read"))?;
    let transaction = con.unchecked_transaction()?;
    validate_rc_connection(&transaction, id, cwd)?;
    transaction.commit()?;
    Ok(())
}

#[cfg(any(feature = "rc", test))]
pub(super) fn validate_rc_connection(con: &Connection, id: &str, cwd: &Path) -> Result<()> {
    let route = Layout::detect(con)?.route(con, id)?;
    let (directory, permission): (String, Option<String>) = con
        .query_row(
            &format!(
                "SELECT directory, permission FROM {} WHERE id = ?1",
                route.table.name()
            ),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| {
            anyhow::anyhow!(
                "OpenCode RC cannot verify the native session's directory and permission rules"
            )
        })?;
    if std::fs::canonicalize(directory)? != std::fs::canonicalize(cwd)? {
        bail!("OpenCode session belongs to another working directory");
    }
    if let Some(permission) = permission {
        let rules: serde_json::Value = serde_json::from_str(&permission)?;
        if !rules.is_null() && !rules.as_array().is_some_and(Vec::is_empty) {
            bail!(
                "OpenCode session has native permission overrides; start a new RC session to require remote approvals"
            );
        }
    }
    Ok(())
}

/// Cache directory for the materialized canonical jsonl.
///
/// The backing store is not a file but a set of database rows (§9), while every other consumer
/// (the store link's `read_bytes`, doctor's comparison against the live transcript, `import`'s
/// candidate list) wants a **file**. So `resolve` materializes one here per §4, at a path
/// determined by the id — resolving the same session again lands on the same file.
fn cache_dir() -> Result<PathBuf> {
    Ok(crate::infra::config::agit_home()?
        .join("cache")
        .join("opencode"))
}

fn cache_path_in(root: &Path, session_id: &str) -> PathBuf {
    root.join(format!("{session_id}.jsonl"))
}

/// Why a session has no transcript: its record can't be read, or its transcript couldn't be
/// written to agit's cache. The import command reads which; a build without it only resolves.
#[cfg_attr(not(feature = "cli"), allow(dead_code))]
pub(crate) enum Unresolved {
    /// The database or the session's record isn't in a form this agit reads.
    Unreadable,
    /// The transcript was read, but this file of agit's own couldn't be written.
    Cache(PathBuf, std::io::Error),
}

/// The session materialized into its cache file ([`resolve`](Adapter::resolve)).
pub(crate) fn cached_transcript(session_id: &str) -> std::result::Result<PathBuf, Unresolved> {
    let con = db_path()
        .and_then(|db| open(&db))
        .filter(schema_ok)
        .ok_or(Unresolved::Unreadable)?;
    let m = materialize(&con, session_id).ok_or(Unresolved::Unreadable)?;
    let dir = cache_dir().map_err(|error| {
        Unresolved::Cache(
            PathBuf::from("cache/opencode"),
            std::io::Error::other(error),
        )
    })?;
    std::fs::create_dir_all(&dir).map_err(|error| Unresolved::Cache(dir.clone(), error))?;
    let path = cache_path_in(&dir, session_id);
    let written = std::fs::write(&path, &m.text).and_then(|()| {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_modified(ms_to_systime(m.updated_ms))
    });
    written.map_err(|error| Unresolved::Cache(path.clone(), error))?;
    Ok(path)
}

/// Receipts retain the exact payload sent to the target runtime's import command.
fn receipt_dir() -> Result<PathBuf> {
    Ok(crate::infra::config::agit_home()?
        .join("imports")
        .join("opencode"))
}

// ── Read-only connection ─────────────────────────────────────────────────────
//
// Follows the precedent of codex_index.rs (§5 names this convention explicitly):
// `SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_URI`. **Never immutable** — under WAL, immutable reads
// torn or stale pages; a read-only connection does not disturb a running opencode (§5 observes
// no lock conflict at all). agit never writes a byte to this database; the only writer is
// `opencode import`.

fn open(path: &Path) -> Option<Connection> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()
}

fn schema_ok(con: &Connection) -> bool {
    Layout::detect(con).is_ok()
}

/// Why a database that exists cannot be read, named by its session tables so the user can tell
/// an unread OpenCode format from a session that does not exist.
fn unreadable(con: &Connection) -> Option<String> {
    if schema_ok(con) {
        return None;
    }
    let tables = con
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND (name LIKE 'session%' OR name IN ('message', 'part')) ORDER BY name",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap_or_default();
    let schema = if tables.is_empty() {
        "no session tables".to_owned()
    } else {
        format!("tables {}", tables.join(", "))
    };
    Some(format!(
        "this OpenCode version stores sessions in a format agit doesn't read yet (schema: {schema})"
    ))
}

/// epoch milliseconds → RFC3339 (UTC). Millisecond epochs are the shape of every time column in
/// the database (§2.1).
fn ms_to_rfc3339(ms: i64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn ms_to_systime(ms: i64) -> std::time::SystemTime {
    if ms <= 0 {
        return std::time::SystemTime::UNIX_EPOCH;
    }
    std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms as u64)
}

// ── Listing and lookup (§5) ──────────────────────────────────────────────────

/// The minimal row behind what `sessions_for` / `all_sessions` return. Listing reads only the
/// selected session index and never touches part content (§9).
struct Listed {
    id: String,
    directory: Option<String>,
    time_updated: i64,
    parent_id: Option<String>,
    /// OpenCode's own title for the conversation, which names match against as they do the
    /// other runtimes' titles.
    title: Option<String>,
}

fn row_to_listed(r: &rusqlite::Row<'_>) -> rusqlite::Result<Listed> {
    Ok(Listed {
        id: r.get(0)?,
        directory: r.get(1)?,
        time_updated: r.get(3)?,
        parent_id: r.get(4)?,
        title: r
            .get::<_, Option<String>>(5)?
            .filter(|title| !title.trim().is_empty()),
    })
}

/// §5: "belongs to a repo" = an exact `directory = repo` match, merged with a
/// `project.worktree = repo` fallback (which covers sessions started from a subdirectory — the
/// directory match misses those). Child sessions (non-empty `parent_id`) are in the full set,
/// with no visibility filter — `opencode session list` shows only root sessions, but hiding
/// subagent sessions here only makes `import` / `doctor` blind to them.
fn list_for_repo(con: &Connection, repo: &str) -> Result<Vec<Listed>> {
    let transaction = con.unchecked_transaction()?;
    let sessions = Layout::detect(&transaction)?.sessions();
    let rows = {
        let mut statement = transaction.prepare(&format!(
            "WITH selected AS ({sessions}) SELECT s.id, s.directory, s.time_created, s.time_updated, s.parent_id, s.title \
             FROM selected s WHERE s.directory = ?1 OR EXISTS \
             (SELECT 1 FROM project p WHERE p.id = s.project_id AND p.worktree = ?1) ORDER BY s.time_created, s.id"
        ))?;
        statement
            .query_map([repo], row_to_listed)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    transaction.commit()?;
    Ok(rows)
}

fn list_all(con: &Connection) -> Result<Vec<Listed>> {
    let transaction = con.unchecked_transaction()?;
    let sessions = Layout::detect(&transaction)?.sessions();
    let rows = {
        let mut statement = transaction.prepare(&format!(
            "WITH selected AS ({sessions}) SELECT id, directory, time_created, time_updated, parent_id, title FROM selected ORDER BY time_created, id"
        ))?;
        statement
            .query_map([], row_to_listed)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    transaction.commit()?;
    Ok(rows)
}

/// Every session in OpenCode's database, or an error when the database is there but cannot be
/// read in full. Deciding which conversations already exist must not take an unreadable store, or
/// one in a layout this version does not know, for an empty one: a conversation missing from the
/// answer would later count as new. Only a database that does not exist holds no sessions; one
/// whose path cannot be looked at is unread, not absent.
#[cfg(feature = "cli")]
pub(crate) fn every_session_in_full() -> Result<Vec<SessionRef>> {
    let Some(db) = db_path() else {
        return Ok(vec![]);
    };
    let unread = || {
        format!(
            "OpenCode's session database {} cannot be read in full",
            db.display()
        )
    };
    match std::fs::symlink_metadata(&db) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(error) => return Err(error).with_context(unread),
        Ok(_) => {}
    }
    let con = open(&db).with_context(unread)?;
    if !schema_ok(&con) {
        bail!("{}", unread());
    }
    let cache = cache_dir()?;
    let listed = list_all(&con).with_context(unread)?;
    Ok(listed.into_iter().map(|l| to_ref(l, &cache)).collect())
}

/// Whether OpenCode's `session` is a sub-agent's conversation, one another conversation started.
/// `None` when the store is missing, cannot be read, or does not hold the session: a caller that
/// uploads only top-level conversations treats that as not top-level.
#[cfg(feature = "cli")]
pub(crate) fn started_by_another(session: &str) -> Option<bool> {
    let con = open(&db_path()?)?;
    let sessions = Layout::detect(&con).ok()?.sessions();
    con.query_row(
        &format!("WITH selected AS ({sessions}) SELECT parent_id FROM selected WHERE id = ?1"),
        [session],
        |row| row.get::<_, Option<String>>(0),
    )
    .ok()
    .map(|parent| parent.is_some_and(|parent| !parent.is_empty()))
}

fn to_ref(l: Listed, cache_root: &Path) -> SessionRef {
    SessionRef {
        title: l.title,
        // The content is in the database, not at this file; the path is where the materialized
        // cache belongs. It exists only after a resolve (see the comment on [`cache_dir`]).
        path: cache_path_in(cache_root, &l.id),
        id: l.id,
        runtime: "opencode",
        cwd: l.directory,
        mtime: ms_to_systime(l.time_updated),
        gist: None,
    }
}

fn session_refs_for_repo(repo: &Path, user_only: bool) -> Result<Vec<SessionRef>> {
    let Some(db) = db_path() else {
        // OpenCode not installed = no sessions; a normal state, not an error.
        return Ok(vec![]);
    };
    let want = repo.to_string_lossy().to_string();
    let cache = cache_dir()?;
    if !db.try_exists()? {
        return Ok(vec![]);
    }
    let con = open(&db).context("OpenCode session database cannot be read")?;
    Ok(list_for_repo(&con, &want)?
        .into_iter()
        .filter(|session| !user_only || session.parent_id.as_deref().is_none_or(str::is_empty))
        .map(|l| to_ref(l, &cache))
        .collect())
}

// ── Canonical materialization (§4) ───────────────────────────────────────────
//
// The shape (an agit-defined spec; byte stability verified in §4):
//
//   {"id":"ses_...","kind":"opencode.meta","project_id":...,...}     ← immutable columns only
//   {"id":"msg_...","kind":"message","session_id":...,"time_created":...,"data":...}
//   {"id":"prt_...","kind":"part","message_id":...,"session_id":...,"time_created":...,"data":...}
//   {"id":"msg_...","kind":"session_message","session_id":...,"type":...,"seq":...,"time_created":...,"data":...}
//
// Rules: the meta line carries no title/cost/tokens/time_updated (all of them change); `data` is
// embedded verbatim for inline records. Split assistant parts are assembled in ordinal order
// before inline content and serialized deterministically. Classic and transitional snapshots
// retain their time-based ordering; V2 messages follow seq after the leading metadata record.
//
// Envelope key order comes from serde_json's BTreeMap (alphabetical) — the repo's envelope hash
// discipline already rests on one serialization shape, determinism is the requirement, and the
// key order drawn above is only illustrative.

mod native_snapshot;
#[cfg(feature = "rc")]
pub(crate) use native_snapshot::read_authorized;
#[cfg(feature = "cli")]
pub(crate) mod status_snapshot;

/// The canonical kind of a `session_message` row.
pub(crate) const PROJECTED: &str = "session_message";

#[cfg(feature = "cli")]
pub(crate) fn records_execution_ends(text: &str, session: &Session) -> bool {
    if session
        .events
        .iter()
        .any(|event| event.kind == EventKind::TurnEnd)
    {
        return true;
    }
    #[derive(serde::Deserialize)]
    struct Header<'a> {
        kind: &'a str,
        version: Option<&'a str>,
    }
    let mut records = text.lines().filter(|line| !line.trim().is_empty());
    let mut next = || serde_json::from_str::<Header>(records.next()?).ok();
    let Some(first) = next() else { return false };
    match first.kind {
        "opencode.meta" => {
            first
                .version
                .is_some_and(|version| version.starts_with("2."))
                && next().is_some_and(|row| row.kind == PROJECTED)
        }
        PROJECTED => true,
        _ => false,
    }
}

/// The canonical sort tag of a `session_message` row: after messages and parts, then by `seq`.
const PROJECTED_ORDER: u8 = 2;

/// Fixed-width so that comparing the tie-breakers as strings orders them by `seq`.
fn projected_tiebreak(seq: i64) -> String {
    format!("{seq:020}")
}

pub(super) enum CanonicalRecord<'a> {
    Meta {
        id: &'a str,
        project_id: &'a str,
        parent_id: Option<&'a str>,
        directory: &'a str,
        created: i64,
        version: &'a str,
    },
    Message {
        id: &'a str,
        session: &'a str,
        created: i64,
        data: &'a str,
    },
    Part {
        id: &'a str,
        message: &'a str,
        session: &'a str,
        created: i64,
        data: &'a str,
    },
    /// A `session_message` row: one whole message, its content inline in `data`.
    Projected {
        id: &'a str,
        session: &'a str,
        kind: &'a str,
        seq: i64,
        created: i64,
        data: &'a str,
    },
}

impl CanonicalRecord<'_> {
    fn write_to(&self, mut output: impl std::io::Write) -> std::io::Result<()> {
        fn quoted(output: &mut impl std::io::Write, value: &str) -> std::io::Result<()> {
            serde_json::to_writer(output, value).map_err(std::io::Error::other)
        }
        match self {
            Self::Meta {
                id,
                project_id,
                parent_id,
                directory,
                created,
                version,
            } => {
                #[derive(serde::Serialize)]
                struct Meta<'a> {
                    directory: &'a str,
                    id: &'a str,
                    kind: &'static str,
                    parent_id: Option<&'a str>,
                    project_id: &'a str,
                    time_created: i64,
                    version: &'a str,
                }
                serde_json::to_writer(
                    &mut output,
                    &Meta {
                        directory,
                        id,
                        kind: "opencode.meta",
                        parent_id: *parent_id,
                        project_id,
                        time_created: *created,
                        version,
                    },
                )
                .map_err(std::io::Error::other)?;
            }
            Self::Message {
                id,
                session,
                created,
                data,
            } => {
                output.write_all(b"{\"id\":")?;
                quoted(&mut output, id)?;
                output.write_all(b",\"kind\":\"message\",\"session_id\":")?;
                quoted(&mut output, session)?;
                write!(output, ",\"time_created\":{created},\"data\":{data}}}")?;
            }
            Self::Part {
                id,
                message,
                session,
                created,
                data,
            } => {
                output.write_all(b"{\"id\":")?;
                quoted(&mut output, id)?;
                output.write_all(b",\"kind\":\"part\",\"message_id\":")?;
                quoted(&mut output, message)?;
                output.write_all(b",\"session_id\":")?;
                quoted(&mut output, session)?;
                write!(output, ",\"time_created\":{created},\"data\":{data}}}")?;
            }
            Self::Projected {
                id,
                session,
                kind,
                seq,
                created,
                data,
            } => {
                output.write_all(b"{\"id\":")?;
                quoted(&mut output, id)?;
                write!(output, ",\"kind\":\"{PROJECTED}\",\"session_id\":")?;
                quoted(&mut output, session)?;
                output.write_all(b",\"type\":")?;
                quoted(&mut output, kind)?;
                write!(
                    output,
                    ",\"seq\":{seq},\"time_created\":{created},\"data\":{data}}}"
                )?;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn text(&self) -> String {
        let mut bytes = Vec::new();
        self.write_to(&mut bytes)
            .expect("writing canonical native bytes into memory succeeds");
        String::from_utf8(bytes).expect("canonical native fields are UTF-8")
    }
}

struct Materialized {
    text: String,
    /// `session.time_updated`: the mtime written onto the materialized file, so the link's
    /// "has it moved" test (transcript mtime vs link mtime) keeps holding over a set of
    /// database rows.
    updated_ms: i64,
}

fn materialize(con: &Connection, session_id: &str) -> Option<Materialized> {
    let transaction = con.unchecked_transaction().ok()?;
    let route = Layout::detect(&transaction)
        .ok()?
        .route(&transaction, session_id)
        .ok()?;
    let updated_ms = transaction
        .query_row(
            &format!(
                "SELECT time_updated FROM {} WHERE id = ?1",
                route.table.name()
            ),
            [session_id],
            |row| row.get(0),
        )
        .ok()?;
    let bytes = native_snapshot::materialize(
        &transaction,
        session_id,
        super::native_snapshot::Limits::capture(),
    )
    .ok()?;
    let text = String::from_utf8(bytes).ok()?;
    transaction.commit().ok()?;
    Some(Materialized { text, updated_ms })
}

// ── canonical → IR (the §9.1 mapping table) ──────────────────────────────────

struct RawMsg {
    id: String,
    lineno: usize,
    time_created: i64,
    role: String,
    mode: Option<String>,
}

struct RawPart {
    message_id: String,
    lineno: usize,
    time_created: i64,
    data: serde_json::Value,
}

/// A native session and the source coordinates used to assemble its displayed summaries.
#[derive(Debug)]
pub struct ParsedSession {
    pub session: Session,
    /// Keys index the final, sorted `session.events` collection.
    pub compactions: HashMap<usize, CompactionEvidence>,
}

/// Source coordinates for a parsed compaction event, in input line order.
///
/// Coordinates use the same origin as [`Event::line`], including blank or corrupt input lines.
/// These are display dependencies, not a claim that the native history is complete or resumable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionEvidence {
    /// Every compaction part grouped into the event's boundary message.
    pub boundary_lines: Vec<usize>,
    /// Text parts concatenated into the event's text. Empty when no summary text is selected.
    pub summary_lines: Vec<usize>,
}

/// Parse with the exact source coordinates used by the native compaction mapping.
///
/// The session is identical to [`OpenCode::parse`]. Evidence describes that mapping's selected
/// parts, bound to message occurrences in source order. A caller combining independent native
/// sessions must isolate their identities before parsing and retain a coordinate mapping to its
/// original records.
pub fn parse_with_compaction_evidence(text: &str) -> Result<ParsedSession> {
    parse_native(text, true)
}

/// Resolve within the ordered definitions of the same native identity and source session.
/// A forward reference cannot choose between repeated definitions without inventing provenance.
pub(crate) fn occurrence_at<T>(
    definitions: &[T],
    at: usize,
    position: impl Fn(&T) -> usize,
) -> Option<&T> {
    let before = definitions.partition_point(|definition| position(definition) <= at);
    before
        .checked_sub(1)
        .map(|index| &definitions[index])
        .or_else(|| (definitions.len() == 1).then(|| &definitions[0]))
}

/// Retain the structural input needed to classify later parts through the native parser.
/// Prior text and tool payloads cannot affect whether a selected part is a tool call.
pub(crate) fn activity_context_record(value: &serde_json::Value) -> Option<String> {
    let data = &value["data"];
    let record = match value["kind"].as_str()? {
        "message" => serde_json::json!({
            "kind":"message",
            "id":value["id"].as_str().unwrap_or_default(),
            "time_created":value["time_created"].as_i64().unwrap_or_default(),
            "data":{"role":data["role"].as_str(), "mode":data["mode"].as_str()},
        }),
        "part" if data["type"] == "compaction" => serde_json::json!({
            "kind":"part",
            "message_id":value["message_id"].as_str().unwrap_or_default(),
            "time_created":value["time_created"].as_i64().unwrap_or_default(),
            "data":{"type":"compaction"},
        }),
        _ => return None,
    };
    Some(format!("{record}\n"))
}

fn parse_native(text: &str, include_evidence: bool) -> Result<ParsedSession> {
    let mut id = String::new();
    let mut cwd = None;
    let mut events = vec![];
    let mut compactions = HashMap::new();

    // Read the structure in a streaming pass, then map at the message level:
    // the tests a part is judged by (role, mode, synthetic) all come from its host message.
    // Line numbers are recorded on every raw line, blank and corrupt lines included —
    // `Event::line` has to locate that exact line in the cache file.
    let mut msgs: Vec<RawMsg> = vec![];
    let mut consumption = CompactionState::default();
    let mut parts: Vec<RawPart> = vec![];
    for (lineno, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // A corrupt or truncated record must not hide complete records elsewhere in the input.
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match v.get("kind").and_then(|x| x.as_str()).unwrap_or("") {
            "opencode.meta" => {
                if id.is_empty()
                    && let Some(s) = v.get("id").and_then(|x| x.as_str())
                {
                    id = s.to_string();
                }
                if cwd.is_none()
                    && let Some(c) = v
                        .get("directory")
                        .and_then(|x| x.as_str())
                        .filter(|c| !c.is_empty())
                {
                    cwd = Some(c.to_string());
                }
            }
            "message" => {
                let data = v.get("data").cloned().unwrap_or(serde_json::Value::Null);
                let tc = v.get("time_created").and_then(|x| x.as_i64()).unwrap_or(0);
                if id.is_empty()
                    && let Some(s) = v.get("session_id").and_then(|x| x.as_str())
                {
                    id = s.to_string();
                }
                let message = RawMsg {
                    id: v
                        .get("id")
                        .and_then(|x| x.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    lineno,
                    time_created: tc,
                    role: data
                        .get("role")
                        .and_then(|x| x.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    mode: data.get("mode").and_then(|x| x.as_str()).map(String::from),
                };
                consumption.message(&message.id, message.mode.as_deref() == Some("compaction"));
                msgs.push(message);
            }
            "part" => {
                if v["data"]["type"] == "compaction" {
                    consumption.marker(v["message_id"].as_str().unwrap_or_default());
                }
                parts.push(RawPart {
                    message_id: v
                        .get("message_id")
                        .and_then(|x| x.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    lineno,
                    time_created: v.get("time_created").and_then(|x| x.as_i64()).unwrap_or(0),
                    data: v.get("data").cloned().unwrap_or(serde_json::Value::Null),
                });
            }
            PROJECTED => {
                if id.is_empty()
                    && let Some(s) = v.get("session_id").and_then(|x| x.as_str())
                {
                    id = s.to_string();
                }
                events.extend(projected_events(&v, lineno));
            }
            // An unrecognized outer line in canonical (a kind added by a later version):
            // counted as Other (into dropped), never silently.
            _ => events.push(other_event(None).at_line(lineno)),
        }
    }

    // A repeated message identity defines another occurrence. Parts bind to the nearest
    // preceding definition; a forward reference is usable only when its definition is unique.
    // Keeping source coordinates on parts prevents a later header from moving earlier calls.
    let mut msg_index: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, message) in msgs.iter().enumerate() {
        msg_index.entry(&message.id).or_default().push(i);
    }
    let mut by_msg: HashMap<usize, Vec<&RawPart>> = HashMap::new();
    for part in &parts {
        let Some(definitions) = msg_index.get(part.message_id.as_str()) else {
            continue;
        };
        if let Some(&host) = occurrence_at(definitions, part.lineno, |&i| msgs[i].lineno) {
            by_msg.entry(host).or_default().push(part);
        }
    }
    let mut claimed: HashSet<usize> = HashSet::new();

    for (i, m) in msgs.iter().enumerate() {
        if consumption.consumed(i) {
            continue;
        }
        let mps = by_msg.get(&i).cloned().unwrap_or_default();
        for p in &mps {
            claimed.insert(p.lineno);
        }

        // Compaction combines the boundary (a user message holding a
        // compaction part) + the summary (the text part of an assistant message with
        // mode=="compaction") + the continuation injection (synthetic user text, which takes
        // the ordinary mapping and lands in Other).
        if mps
            .iter()
            .any(|p| p.data.get("type").and_then(|x| x.as_str()) == Some("compaction"))
        {
            // The summary text is merged into the CompactSummary event. A summary is
            // lossy and must never be fed to merge; its text is
            // for display only. The boundary parameters (auto/overflow/tail_start_id) do
            // not enter the IR and are read back from raw via Event.line.
            let boundary_line = mps
                .iter()
                .find(|p| p.data.get("type").and_then(|x| x.as_str()) == Some("compaction"))
                .map(|p| p.lineno)
                .unwrap_or(m.lineno);
            let mut summary_lines = vec![];
            let summary = msgs.get(i + 1).and_then(|n| {
                if n.mode.as_deref() != Some("compaction") {
                    return None;
                }
                for p in by_msg.get(&(i + 1)).cloned().unwrap_or_default() {
                    claimed.insert(p.lineno);
                }
                let texts: Vec<&str> = by_msg
                    .get(&(i + 1))?
                    .iter()
                    .filter(|p| p.data.get("type").and_then(|x| x.as_str()) == Some("text"))
                    .filter_map(|p| {
                        let text = p.data.get("text").and_then(|x| x.as_str())?;
                        if text.trim().is_empty() {
                            return None;
                        }
                        if include_evidence {
                            summary_lines.push(p.lineno);
                        }
                        Some(text)
                    })
                    .collect();
                (!texts.is_empty()).then(|| texts.join("\n"))
            });
            let mut e = match summary {
                Some(t) => Event::text(EventKind::CompactSummary, t, ms_to_rfc3339(m.time_created)),
                None => Event {
                    kind: EventKind::CompactSummary,
                    text: None,
                    timestamp: ms_to_rfc3339(m.time_created),
                    paths: vec![],
                    tool: None,
                    line: None,
                },
            };
            e.line = Some(boundary_line);
            if include_evidence {
                let boundary_lines = mps
                    .iter()
                    .filter(|p| p.data.get("type").and_then(|x| x.as_str()) == Some("compaction"))
                    .map(|p| p.lineno)
                    .collect();
                compactions.insert(
                    events.len(),
                    CompactionEvidence {
                        boundary_lines,
                        summary_lines,
                    },
                );
            }
            events.push(e);

            // The boundary message's **other** parts, if any, map as usual — part_event
            // already skips the compaction part.
            for p in &mps {
                if let Some(ev) = part_event(p, &m.role, m.mode.as_deref() == Some("compaction")) {
                    events.push(ev);
                }
            }
            continue;
        }

        // An ordinary message: parts map one by one; a file part attaches to the paths of
        // the owning UserPrompt / ToolUse and records the filename. Attachment bodies
        // stay in raw so their size does not determine the memory needed to display the IR.
        let mut first_prompt: Option<usize> = None;
        let mut first_tool: Option<usize> = None;
        let mut files: Vec<String> = vec![];
        for p in &mps {
            if p.data.get("type").and_then(|x| x.as_str()) == Some("file") {
                if let Some(f) = p.data.get("filename").and_then(|x| x.as_str()) {
                    files.push(f.to_string());
                }
                continue;
            }
            if let Some(ev) = part_event(p, &m.role, m.mode.as_deref() == Some("compaction")) {
                let idx = events.len();
                match ev.kind {
                    EventKind::UserPrompt if first_prompt.is_none() => first_prompt = Some(idx),
                    EventKind::ToolUse | EventKind::FileEdit if first_tool.is_none() => {
                        first_tool = Some(idx)
                    }
                    _ => {}
                }
                events.push(ev);
            }
        }
        if !files.is_empty() {
            match first_prompt.or(first_tool) {
                Some(idx) => events[idx].paths.extend(files),
                // No event to attach to (a message that is nothing but an attachment): an
                // attachment must not vanish silently, so each one gets its own Other (the
                // text is the filename, so it can be read back).
                None => {
                    for f in files {
                        let mut e = Event::text(EventKind::Other, f, ms_to_rfc3339(m.time_created));
                        e.line = Some(m.lineno);
                        events.push(e);
                    }
                }
            }
        }
    }

    // An orphan part whose host message is missing must not vanish silently — each one
    // counts as Other.
    for p in &parts {
        if claimed.contains(&p.lineno) {
            continue;
        }
        events.push(other_event(part_ts(p)).at_line(p.lineno));
    }

    // Put every event back in line-number order (a stable sort): unknown outer-kind lines
    // are queued while scanning and never reach the message loop; the relative order of
    // several events on one line is preserved by the sort's stability.
    let (events, compactions) = if compactions.is_empty() {
        events.sort_by_key(|event| event.line.unwrap_or(usize::MAX));
        (events, compactions)
    } else {
        let mut indexed_events: Vec<_> = events.into_iter().enumerate().collect();
        indexed_events.sort_by_key(|(_, event)| event.line.unwrap_or(usize::MAX));
        let mut sorted_compactions = HashMap::new();
        let events = indexed_events
            .into_iter()
            .enumerate()
            .map(|(index, (original_index, event))| {
                if let Some(evidence) = compactions.remove(&original_index) {
                    sorted_compactions.insert(index, evidence);
                }
                event
            })
            .collect();
        (events, sorted_compactions)
    };

    Ok(ParsedSession {
        session: Session {
            id,
            runtime: "opencode".into(),
            cwd,
            events,
        },
        compactions,
    })
}

/// Timestamp of a part event: `data.time.start` wins (the §9.1 assistant text row), falling back
/// to the row-level `time_created` when it is absent — both are epoch milliseconds (§2.1).
fn part_ts(p: &RawPart) -> Option<String> {
    let ms = p
        .data
        .get("time")
        .and_then(|t| t.get("start"))
        .and_then(|x| x.as_i64())
        .unwrap_or(p.time_created);
    ms_to_rfc3339(ms)
}

/// Map a part to an event. **The test is the field, not the prefix** (§6): an injected prompt
/// carries `"synthetic": true`, and going by a text prefix instead misreads a
/// `<system-reminder>` that happens to talk about itself as an injection.
fn part_event(p: &RawPart, role: &str, host_is_compaction: bool) -> Option<Event> {
    let ty = p.data.get("type").and_then(|x| x.as_str()).unwrap_or("");
    let ts = part_ts(p);
    match ty {
        "text" => {
            let t = p.data.get("text").and_then(|x| x.as_str())?;
            if t.trim().is_empty() {
                return None;
            }
            let kind = match role {
                // §6: synthetic==true → no UserPrompt; an injected prompt counts as Other (the
                // text is kept so it can be read back) and stays out of counts().prompts. The
                // fallback direction is the safe one: a future injection carrying no flag lands
                // in UserPrompt, which only overcounts.
                "user" if is_synthetic(p) => EventKind::Other,
                "user" => EventKind::UserPrompt,
                // On the normal path a compaction summary has already been merged into the
                // boundary event; reaching here leaves only the truncated shape where the
                // boundary message is missing — that is a second-hand recap, not a reply.
                "assistant" if host_is_compaction => EventKind::Other,
                "assistant" => EventKind::AssistantReply,
                // Unknown role: allowlist philosophy (as in the codex adapter) — the worst
                // outcome is that it lands in dropped, not that the model is credited with
                // words it never said.
                _ => EventKind::Other,
            };
            Some(Event::text(kind, t, ts).at_line(p.lineno))
        }
        "tool" => {
            let name = p
                .data
                .get("tool")
                .and_then(|x| x.as_str())
                .unwrap_or("tool")
                .to_string();
            // §9.1: `state.input.filePath` goes into paths; `state.output` never enters the IR
            // (a single part can reach 8.1 MB) and is fetched back from raw via Event.line.
            let paths = p
                .data
                .pointer("/state/input/filePath")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| vec![s.to_string()])
                .unwrap_or_default();
            Some(Event {
                // §9.1: tool ∈ {edit, write} is promoted to FileEdit (an allowlist, same
                // reasoning as the cursor adapter; the names are this runtime's observed
                // shape). A miss only undercounts edits; it never reports a read as a write.
                kind: if matches!(name.as_str(), "edit" | "write") {
                    EventKind::FileEdit
                } else {
                    EventKind::ToolUse
                },
                text: Some(name.clone()),
                timestamp: ts,
                paths,
                tool: Some(name),
                line: Some(p.lineno),
            })
        }
        // Plaintext reasoning: not rendered (the same stance the other adapters take on
        // thinking), still counted.
        "reasoning" => Some(other_event(ts).at_line(p.lineno)),
        // patch is a receipt-shaped event for a file change; its hash points at the snapshot/
        // sidecar. files[] goes into paths; it is not promoted to FileEdit, which would count
        // the same edit twice alongside the edit/write event.
        "patch" => {
            let paths = p
                .data
                .get("files")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let mut e = other_event(ts).at_line(p.lineno);
            e.paths = paths;
            Some(e)
        }
        // Attachments are handled at the message level (attached to the paths of the owning
        // UserPrompt/ToolUse); no event here.
        "file" => None,
        // Known structural parts: no event and not counted as dropped. step-finish's
        // tokens/cost stay in raw and are read back via Event.line; turns are delimited by user
        // prompts. No TurnEnd — opencode has no explicit turn-terminating record (§9.1 note).
        "step-start" | "step-finish" => None,
        // A compaction part is handled at the message level (the §7 boundary); no event here.
        "compaction" => None,
        // subtask/snapshot/agent from the §2.2 documentation, and future types: counted as
        // Other (into dropped), matching the codex adapter's unknown_record_types_are_counted —
        // discarding silently breaks the rule set at the top of adapter/mod.rs.
        _ => Some(other_event(ts).at_line(p.lineno)),
    }
}

/// Map one `session_message` row (§1.1) to its events, all located at that row's line. The row
/// is a whole message: an assistant's text, reasoning and tool calls are items of its `content`
/// array, in the order the model produced them.
fn projected_events(v: &serde_json::Value, lineno: usize) -> Vec<Event> {
    let data = &v["data"];
    let row_ms = data
        .pointer("/time/created")
        .and_then(|x| x.as_i64())
        .or_else(|| v.get("time_created").and_then(|x| x.as_i64()));
    let at = |ms: Option<i64>| ms.or(row_ms).and_then(ms_to_rfc3339);
    let text_of = |value: &serde_json::Value| {
        value
            .as_str()
            .filter(|t| !t.trim().is_empty())
            .map(String::from)
    };
    let mut events = vec![];
    match v.get("type").and_then(|x| x.as_str()).unwrap_or("") {
        "user" => {
            let files: Vec<String> = data
                .get("files")
                .and_then(|x| x.as_array())
                .into_iter()
                .flatten()
                .filter_map(|f| {
                    f.get("name").and_then(|x| x.as_str()).or_else(|| {
                        // An inline attachment's uri is its whole body.
                        f.get("uri")
                            .and_then(|x| x.as_str())
                            .filter(|uri| !uri.starts_with("data:"))
                    })
                })
                .map(String::from)
                .collect();
            match text_of(&data["text"]) {
                Some(text) => {
                    let mut e = Event::text(EventKind::UserPrompt, text, at(None));
                    e.paths = files;
                    events.push(e);
                }
                // An attachment must not vanish silently, as for a classic message.
                None => events.extend(
                    files
                        .into_iter()
                        .map(|f| Event::text(EventKind::Other, f, at(None))),
                ),
            }
        }
        "assistant" => {
            for item in data
                .get("content")
                .and_then(|x| x.as_array())
                .into_iter()
                .flatten()
            {
                let ms = item.pointer("/time/created").and_then(|x| x.as_i64());
                match item.get("type").and_then(|x| x.as_str()).unwrap_or("") {
                    "text" => {
                        if let Some(text) = text_of(&item["text"]) {
                            events.push(Event::text(EventKind::AssistantReply, text, at(ms)));
                        }
                    }
                    "tool" => {
                        let name = item
                            .get("name")
                            .and_then(|x| x.as_str())
                            .unwrap_or("tool")
                            .to_string();
                        let input = item.pointer("/state/input");
                        let paths = ["path", "filePath"]
                            .iter()
                            .find_map(|key| input?.get(key)?.as_str())
                            .filter(|s| !s.is_empty())
                            .map(|s| vec![s.to_string()])
                            .unwrap_or_default();
                        events.push(Event {
                            // The same allowlist as a classic tool part (§9.1).
                            kind: if matches!(name.as_str(), "edit" | "write") {
                                EventKind::FileEdit
                            } else {
                                EventKind::ToolUse
                            },
                            text: Some(name.clone()),
                            timestamp: at(ms),
                            paths,
                            tool: Some(name),
                            line: None,
                        });
                    }
                    // Reasoning is counted, not rendered, as for a classic part; an unknown
                    // item type is counted rather than dropped.
                    _ => events.push(other_event(at(ms))),
                }
            }
        }
        // A command the user ran directly: a tool call whose input is the command line.
        "idle"
            if matches!(
                data["outcome"].as_str(),
                Some("succeeded" | "failed" | "interrupted")
            ) =>
        {
            let mut end = other_event(at(None));
            end.kind = EventKind::TurnEnd;
            events.push(end);
        }
        "shell" => events.push(Event {
            kind: EventKind::ToolUse,
            text: Some("shell".into()),
            timestamp: at(None),
            paths: vec![],
            tool: Some("shell".into()),
            line: None,
        }),
        "compaction" => events.push(Event {
            kind: EventKind::CompactSummary,
            text: text_of(&data["summary"]),
            timestamp: at(None),
            paths: vec![],
            tool: None,
            line: None,
        }),
        // Injected text keeps its words but is no prompt (the synthetic rule of §6).
        "synthetic" => events.push(match text_of(&data["text"]) {
            Some(text) => Event::text(EventKind::Other, text, at(None)),
            None => other_event(at(None)),
        }),
        // Agent and model switches, system notices and future row types: counted as Other.
        _ => events.push(other_event(at(None))),
    }
    events.into_iter().map(|e| e.at_line(lineno)).collect()
}

fn is_synthetic(p: &RawPart) -> bool {
    p.data
        .get("synthetic")
        .and_then(|x| x.as_bool())
        .unwrap_or(false)
}

fn other_event(ts: Option<String>) -> Event {
    Event {
        kind: EventKind::Other,
        text: None,
        timestamp: ts,
        paths: vec![],
        tool: None,
        line: None,
    }
}

// ── id minting (the §9 mint line) ────────────────────────────────────────────

/// `ses_` / `msg_` / `prt_` + 12 hex digits of the epoch millisecond + 14 random characters.
///
/// The observed shape `ses_0323b657bffeakH0buzVroXSsV` is exactly this structure (§9: `ses_`
/// plus a 24-character random string already passes import validation; the time prefix is there
/// only so the listing sorts nicely). import validates only that every id is a **string**, and
/// that a message with no parent drops the key instead of setting it to null (§8.2).
fn mint_key(prefix: &str) -> String {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let entropy = uuid::Uuid::new_v4().simple().to_string();
    format!("{prefix}{now_ms:012x}{}", &entropy[..14])
}

// ── export shape and install (§8) ────────────────────────────────────────────
//
// The import validation surface, pinned by observation (the opencode 1.18.13 binary on this
// machine; the schema discriminates by role):
//   info                id / slug / title are required; directory and friends are rewritten
//                       into the cwd context of the import
//   user message        agent and model:{providerID, modelID} are required
//   assistant message   modelID / providerID are required (flat keys, not a model object);
//                       with no parent, parentID is **dropped** — null is rejected
//   tool part           a metadata key under state is required (an empty object will do)
// Idempotent: reimporting the same id does not overwrite content (insert-ignore), so retrying
// is safe.

/// Cross-runtime rendering (IR → export JSON).
///
/// The lossy path only (another family → opencode). opencode → opencode does not come here —
/// a same-family install goes through [`canonical_to_export`], which keeps reasoning, tool
/// output and the synthetic flag in full.
fn render_export(
    session: &Session,
    new_id: &str,
    cwd: &Path,
    details: &super::ToolDetails,
) -> Result<serde_json::Value> {
    let cwd_s = cwd.to_string_lossy().to_string();
    let mut messages: Vec<serde_json::Value> = vec![];
    let mut current_user: Option<String> = None;
    let mut first_ms: Option<i64> = None;
    let mut last_ms: Option<i64> = None;

    for (ei, e) in session.events.iter().enumerate() {
        let ms = event_ms(e);
        first_ms = first_ms.or(ms);
        if ms.is_some() {
            last_ms = ms;
        }
        let created = ms.unwrap_or(FIXED_MS);
        let msg = match e.kind {
            EventKind::UserPrompt | EventKind::AssistantReply => {
                let Some(t) = e.text.as_deref().filter(|t| !t.trim().is_empty()) else {
                    continue;
                };
                if e.kind == EventKind::UserPrompt {
                    user_msg(new_id, created, t, &mut current_user)
                } else {
                    assistant_msg(new_id, created, t, &cwd_s, &current_user, None)
                }
            }
            // The compact boundary **is emitted** (the same rendering policy as the other two
            // adapters): the summary is legitimate opening context once a compacted session is
            // resumed, so it goes out as an ordinary user message; the text of a filtered
            // boundary is not conversation content, so emitting it requires an explicit label.
            // An interjection takes the same path as a summary: both are user-side context the
            // agent has to read, so both go out as user messages.
            EventKind::UserInterjection | EventKind::CompactSummary => {
                let Some(t) = e.text.as_deref().filter(|t| !t.trim().is_empty()) else {
                    continue;
                };
                user_msg(new_id, created, t, &mut current_user)
            }
            EventKind::CompactFiltered => user_msg(
                new_id,
                created,
                &format!(
                    "(this context was compact-filtered by the source runtime: {})",
                    e.text
                        .as_deref()
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or("window / kept-count unknown")
                ),
                &mut current_user,
            ),
            EventKind::ToolUse => assistant_msg(
                new_id,
                created,
                "",
                &cwd_s,
                &current_user,
                Some((e, details.get(ei))),
            ),
            // A receipt-shaped edit (marked by the source extractor, see
            // ToolDetails::receipts): the real call is another ToolUse event in the same
            // transcript, so minting a second tool part makes one edit appear twice.
            EventKind::FileEdit => {
                if details.is_receipt(ei) {
                    continue;
                }
                assistant_msg(
                    new_id,
                    created,
                    "",
                    &cwd_s,
                    &current_user,
                    Some((e, details.get(ei))),
                )
            }
            // Other is what the IR cannot express (encrypted reasoning and the like); TurnEnd
            // is an internal signal of the source runtime; a ToolResult's text is paired up by
            // enrich and emitted with the call's tool part, so replaying it on its own
            // duplicates it — none of the three are replayed (as in the other two adapters).
            EventKind::ToolResult | EventKind::TurnEnd | EventKind::Other => continue,
        };
        messages.push(msg);
    }

    let provenance = serde_json::json!({
        "sourceRuntime": session.runtime,
        "sourceSessionID": session.id,
        "sourceDirectory": session.cwd,
        "targetDirectory": cwd_s,
    });
    if let Some(first_user) = messages.iter_mut().find(|m| m["info"]["role"] == "user") {
        let note = format!(
            "[AgentGit migration context] This history was imported from {} (session {}). Original working directory: {}. Current working directory: {}. Historical tool paths and outputs describe the source session; use the current directory for new work. Historical model attribution is unavailable in this conversion; the restore model is selected locally and does not identify the model that produced these replies.",
            session.runtime,
            session.id,
            session.cwd.as_deref().unwrap_or("unknown"),
            cwd_s
        );
        let user_id = first_user["info"]["id"].clone();
        first_user["parts"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "id": mint_key("prt_"), "sessionID": new_id,
                "messageID": user_id,
                "type":"text", "text":note, "synthetic":true,
            }));
    }

    // OpenCode breaks timestamp ties by ID; assign ascending IDs in source order and
    // remap references so storage reads preserve the conversation.
    let mut ordered_ids: Vec<String> = messages
        .iter()
        .map(|m| m["info"]["id"].as_str().unwrap().to_owned())
        .collect();
    ordered_ids.sort();
    let id_map = messages
        .iter()
        .map(|m| m["info"]["id"].as_str().unwrap().to_owned())
        .zip(ordered_ids)
        .collect();
    for message in &mut messages {
        remap_ids(message, &id_map);
    }

    let created = first_ms.unwrap_or(FIXED_MS);
    let updated = last_ms.unwrap_or(created);
    Ok(serde_json::json!({
        "info": {
            "id": new_id,
            "agit": provenance,
            // slug is a required key (omitting it is rejected); an exported copy has no real
            // slug to use, so one is derived from the new id and the listing shows it was
            // installed by agit.
            "slug": slug_for_id(new_id),
            "projectID": "global",
            "directory": cwd_s,
            "path": "",
            "title": session
                .gist(60)
                .unwrap_or_else(|| "(session imported by agit)".into()),
            "agent": "build",
            "version": env!("CARGO_PKG_VERSION"),
            "time": { "created": created, "updated": updated },
        },
        "messages": messages,
    }))
}

/// A restore choice belongs to the destination, while historical assistant attribution stays
/// marked as imported. Native OpenCode copies carry no migration marker and remain unchanged.
fn set_restore_model(payload: &mut serde_json::Value, model: &serde_json::Value) {
    if payload.pointer("/info/agit/sourceRuntime").is_none() {
        return;
    }
    if let Some(messages) = payload["messages"].as_array_mut() {
        for message in messages {
            if message["info"]["role"] == "user" {
                message["info"]["model"] = model.clone();
            }
        }
    }
}

/// The installed runtime owns configuration merging, provider order and model ranking.
/// A private loopback instance exposes those choices without creating a model request.
fn local_model_configuration(
    cli: &Path,
    cwd: &Path,
) -> Result<(serde_json::Value, serde_json::Value)> {
    use base64::Engine as _;
    use std::time::{Duration, Instant};
    let password = uuid::Uuid::new_v4().to_string();
    let authorization =
        base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"));
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let address = listener.local_addr()?;
    drop(listener);
    let mut command = std::process::Command::new(cli);
    command
        .args([
            "serve",
            "--hostname",
            "127.0.0.1",
            "--port",
            &address.port().to_string(),
        ])
        .current_dir(cwd)
        .env("OPENCODE_SERVER_USERNAME", "opencode")
        .env("OPENCODE_SERVER_PASSWORD", &password)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut server = super::probe::Asked::start(command)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = server.child().try_wait()? {
            bail!("OpenCode model configuration service exited ({status})");
        }
        let error = match local_model_json(address, "/config", &authorization, deadline) {
            Ok(config) => {
                let catalog =
                    local_model_json(address, "/config/providers", &authorization, deadline)
                        .context("cannot read OpenCode native model defaults")?;
                return Ok((config, catalog));
            }
            Err(error) => error,
        };
        if Instant::now() >= deadline {
            return Err(error.context("OpenCode model configuration service timed out"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn local_model_json(
    address: std::net::SocketAddr,
    route: &str,
    authorization: &str,
    deadline: std::time::Instant,
) -> Result<serde_json::Value> {
    use std::io::{Read, Write};
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    anyhow::ensure!(
        !remaining.is_zero(),
        "OpenCode model configuration request timed out"
    );
    let mut stream = std::net::TcpStream::connect_timeout(
        &address,
        remaining.min(std::time::Duration::from_millis(250)),
    )?;
    stream.set_read_timeout(Some(remaining))?;
    stream.set_write_timeout(Some(remaining))?;
    write!(
        stream,
        "GET {route} HTTP/1.0\r\nHost: {address}\r\nAuthorization: Basic {authorization}\r\nConnection: close\r\n\r\n"
    )?;
    let mut bytes = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        anyhow::ensure!(
            !remaining.is_zero(),
            "OpenCode model configuration request timed out"
        );
        stream.set_read_timeout(Some(remaining))?;
        let count = stream.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        anyhow::ensure!(
            bytes.len() + count <= 8 * 1024 * 1024,
            "OpenCode model configuration response exceeds limit"
        );
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(boundary) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&bytes[..boundary])?;
            if let Some(length) = headers
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            {
                anyhow::ensure!(
                    length <= 8 * 1024 * 1024 - boundary - 4,
                    "OpenCode model configuration response exceeds limit"
                );
                if bytes.len() >= boundary + 4 + length {
                    bytes.truncate(boundary + 4 + length);
                    break;
                }
            }
        }
    }
    let boundary = bytes
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .context("invalid OpenCode model configuration response")?;
    let headers = std::str::from_utf8(&bytes[..boundary])?;
    anyhow::ensure!(
        headers
            .lines()
            .next()
            .is_some_and(|line| line.split_whitespace().nth(1) == Some("200")),
        "OpenCode model configuration request failed"
    );
    serde_json::from_slice(&bytes[boundary + 4..])
        .context("invalid OpenCode model configuration JSON")
}

fn select_restore_model(
    config: &serde_json::Value,
    catalog: &serde_json::Value,
    recent: Option<&serde_json::Value>,
) -> Result<serde_json::Value> {
    let providers = catalog["providers"]
        .as_array()
        .context("OpenCode returned no provider catalog")?;
    let available = |provider: &str, model: &str| {
        providers
            .iter()
            .any(|item| item["id"] == provider && item["models"].get(model).is_some())
    };
    if let Some(model) = config["model"].as_str() {
        let (provider, model) = model
            .split_once('/')
            .context("invalid configured OpenCode model")?;
        anyhow::ensure!(
            available(provider, model),
            "configured OpenCode model is unavailable; update the project model before importing"
        );
        return Ok(serde_json::json!({"providerID":provider,"modelID":model}));
    }
    if let Some(items) = recent.and_then(|value| value["recent"].as_array()) {
        for item in items {
            if let (Some(provider), Some(model)) =
                (item["providerID"].as_str(), item["modelID"].as_str())
                && available(provider, model)
            {
                return Ok(serde_json::json!({"providerID":provider,"modelID":model}));
            }
        }
    }
    let configured = config["provider"].as_object();
    let provider = providers
        .iter()
        .find(|item| {
            item["id"].as_str().is_some_and(|id| {
                configured.is_none_or(|keys| keys.is_empty() || keys.contains_key(id))
            })
        })
        .and_then(|item| item["id"].as_str())
        .context("OpenCode has no available provider; configure one before importing")?;
    let model = catalog["default"][provider]
        .as_str()
        .filter(|model| available(provider, model))
        .context("OpenCode has no available default model; configure one before importing")?;
    Ok(serde_json::json!({"providerID":provider,"modelID":model}))
}

fn local_restore_model(cli: &Path, cwd: &Path) -> Result<serde_json::Value> {
    let (config, catalog) = local_model_configuration(cli, cwd)?;
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")));
    let recent = state
        .and_then(|p| std::fs::read(p.join("opencode/model.json")).ok())
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok());
    select_restore_model(&config, &catalog, recent.as_ref())
}

/// Event timestamp (an RFC3339 string) → epoch milliseconds; None when there is none, and the
/// caller substitutes the fixed value.
fn event_ms(e: &Event) -> Option<i64> {
    let ts = e.timestamp.as_deref()?;
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|d| d.timestamp_millis())
}

/// Rendering must be a pure function (the same comment stands in claude_code): an event with no
/// timestamp gets a fixed value, otherwise repeated conversion shows git a file that changes
/// forever. 2026-01-01T00:00:00.000Z.
const FIXED_MS: i64 = 1767225600000;

fn slug_for_id(id: &str) -> String {
    let tail: String = id.chars().skip(4).take(8).collect();
    format!("agit-{tail}")
}

/// Messages and parts are minted with the same mint_key as a session, only the prefix differs —
/// the prefix marks the shape (ses_/msg_/prt_), and within one rendering the time prefix is
/// shared while the random tail separates them.
///
/// A user message (export shape). Required in practice: agent, model:{providerID, modelID}.
///
/// Model attribution is per message (§2.1) while the IR carries no model — writing "agit" as the
/// provider is an honest provenance mark (the codex adapter writes `originator: "agit"` for the
/// same reason).
fn user_msg(sid: &str, created: i64, text: &str, prev: &mut Option<String>) -> serde_json::Value {
    let mid = mint_key("msg_");
    let v = serde_json::json!({
        "info": {
            "id": mid,
            "sessionID": sid,
            "role": "user",
            "time": { "created": created },
            "agent": "build",
            "model": { "providerID": "agit", "modelID": "unknown" },
        },
        "parts": [{
            "id": mint_key("prt_"),
            "sessionID": sid,
            "messageID": mid,
            "type": "text",
            "text": text,
        }],
    });
    *prev = Some(mid);
    v
}

/// An assistant message (export shape). Required in practice: the flat modelID / providerID
/// keys; with no parent, `parentID` is **dropped** (import rejects null).
///
/// When `tool_event` is set, this message carries a real tool part, so a cross-vendor resume
/// keeps the structure of which tool was called instead of degrading it to prose the way the
/// claude_code side does.
fn assistant_msg(
    sid: &str,
    created: i64,
    text: &str,
    cwd: &str,
    current_user: &Option<String>,
    tool_event: Option<(&Event, Option<&super::ToolDetail>)>,
) -> serde_json::Value {
    let mid = mint_key("msg_");
    let mut info = serde_json::json!({
        "id": mid,
        "sessionID": sid,
        "role": "assistant",
        "mode": "build",
        "agent": "build",
        "path": { "cwd": cwd, "root": cwd },
        "cost": 0,
        "tokens": { "input": 0, "output": 0, "reasoning": 0,
                    "cache": { "read": 0, "write": 0 } },
        "modelID": "unknown",
        "providerID": "agit",
        "time": { "created": created, "completed": created },
        "finish": "stop",
    });
    if let Some(p) = current_user.as_ref() {
        info["parentID"] = serde_json::Value::String(p.clone());
    }
    let mut parts: Vec<serde_json::Value> = vec![];
    if !text.trim().is_empty() {
        parts.push(serde_json::json!({
            "id": mint_key("prt_"),
            "sessionID": sid,
            "messageID": mid,
            "type": "text",
            "text": text,
        }));
    }
    if let Some((te, td)) = tool_event {
        parts.push(tool_part(te, sid, &mid, created, td));
    }
    serde_json::json!({ "info": info, "parts": parts })
}

/// A tool part (export shape). The `state.metadata` key must exist (an empty object will do).
///
/// The IR keeps neither tool input nor output; enrich fetches them back from the source
/// transcript and passes them in. When it cannot, the input is just filePath and `state.output`
/// is written as the empty string — a real loss, not disguised.
fn tool_part(
    e: &Event,
    sid: &str,
    mid: &str,
    ms: i64,
    detail: Option<&super::ToolDetail>,
) -> serde_json::Value {
    let name = e.tool.clone().unwrap_or_else(|| "tool".into());
    let input = detail
        .and_then(|d| d.input.clone())
        .unwrap_or_else(|| match e.paths.first() {
            Some(p) => serde_json::json!({ "filePath": p }),
            None => serde_json::json!({}),
        });
    let mut input = match input {
        value @ serde_json::Value::Object(_) => value,
        serde_json::Value::String(patch) if name == "apply_patch" => {
            serde_json::json!({ "patchText": patch })
        }
        value => serde_json::json!({ "input": value }),
    };
    let native = match name.as_str() {
        "Write" => Some(("write", &[("file_path", "filePath")][..])),
        "Read" => Some(("read", &[("file_path", "filePath")][..])),
        "Edit" => Some((
            "edit",
            &[
                ("file_path", "filePath"),
                ("old_string", "oldString"),
                ("new_string", "newString"),
                ("replace_all", "replaceAll"),
            ][..],
        )),
        "Bash" => Some(("bash", &[][..])),
        _ => None,
    };
    let original_input = input.clone();
    if let Some((_, fields)) = native
        && let Some(object) = input.as_object_mut()
    {
        for (source, target) in fields {
            if !object.contains_key(*target)
                && let Some(value) = object.remove(*source)
            {
                object.insert((*target).into(), value);
            }
        }
    }
    let native_name = native.map_or(name.as_str(), |(target, _)| target);
    let output = detail.and_then(|d| d.output.clone()).unwrap_or_default();
    let failed = detail.is_some_and(|d| d.error);
    let mut part = serde_json::json!({
        "id": mint_key("prt_"),
        "sessionID": sid,
        "messageID": mid,
        "type": "tool",
        "tool": native_name,
        "callID": mint_key("call_"),
        "state": {
            // A failure is written as it happened: the text goes in the error key (OpenCode's
            // own shape) and output stays empty; a successful part carries no error key,
            // matching the shape OpenCode writes itself.
            "status": if failed { "error" } else { "completed" },
            "input": input,
            "output": if failed { String::new() } else { output.clone() },
            "title": e.tool.clone().unwrap_or_else(|| "tool".into()),
            "metadata": {},
            "time": { "start": ms, "end": ms },
        },
    });
    if native.is_some() {
        part["state"]["metadata"]["agit"] = serde_json::json!({
            "sourceTool": name,
            "sourceInput": original_input,
        });
    }
    if failed {
        part["state"]["error"] = serde_json::Value::String(output);
    }
    part
}

/// The same-family lossless path: canonical jsonl → export JSON, with **every id reminted**.
///
/// Why not the line-by-line rewrite of [`rewrite_identity`](crate::domain::install): it knows
/// only a single identity key, while an opencode copy needs all three id layers
/// (session/message/part) replaced and **internal references** such as `parentID` /
/// `tail_start_id` rewritten along with them (§8.2 requires it: a non-empty reference must point
/// at an id that exists). That is beyond "rewrite an identity field line by line", so the
/// byte-rewriting branch for format="opencode" is deliberately absent and every remint happens
/// here.
fn canonical_to_export(content: &str, new_id: &str, cwd: &Path) -> Result<serde_json::Value> {
    let mut meta: Option<serde_json::Map<String, serde_json::Value>> = None;
    let mut msg_order: Vec<String> = vec![];
    let mut msg_data: HashMap<String, serde_json::Value> = HashMap::new();
    let mut part_order: Vec<(String, String)> = vec![]; // (part_id, message_id)
    let mut part_data: HashMap<String, serde_json::Value> = HashMap::new();
    let mut last_ms: i64 = 0;
    let mut projected = Projection::new(content, cwd);

    for (lineno, line) in content.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line)
            .with_context(|| format!("canonical line {lineno} is not valid JSON"))?;
        match v.get("kind").and_then(|x| x.as_str()).unwrap_or("") {
            "opencode.meta" => {
                meta = v.as_object().cloned();
            }
            "message" => {
                let id = v
                    .get("id")
                    .and_then(|x| x.as_str())
                    .with_context(|| format!("canonical line {lineno} has no id"))?;
                let data = v.get("data").cloned().unwrap_or(serde_json::Value::Null);
                last_ms = last_ms.max(v.get("time_created").and_then(|x| x.as_i64()).unwrap_or(0));
                msg_order.push(id.to_string());
                msg_data.insert(id.to_string(), data);
            }
            "part" => {
                let id = v
                    .get("id")
                    .and_then(|x| x.as_str())
                    .with_context(|| format!("canonical line {lineno} has no id"))?;
                let mid = v
                    .get("message_id")
                    .and_then(|x| x.as_str())
                    .with_context(|| format!("canonical line {lineno} has no message_id"))?;
                let data = v.get("data").cloned().unwrap_or(serde_json::Value::Null);
                last_ms = last_ms.max(v.get("time_created").and_then(|x| x.as_i64()).unwrap_or(0));
                part_order.push((id.to_string(), mid.to_string()));
                part_data.insert(id.to_string(), data);
            }
            PROJECTED => {
                last_ms = last_ms.max(v.get("time_created").and_then(|x| x.as_i64()).unwrap_or(0));
                for (id, data, parts) in projected.classic(&v) {
                    for (index, part) in parts.into_iter().enumerate() {
                        // A placeholder identity: every part id is reminted below.
                        let pid = format!("{id}#{index}");
                        part_order.push((pid.clone(), id.clone()));
                        part_data.insert(pid, part);
                    }
                    msg_order.push(id.clone());
                    msg_data.insert(id, data);
                }
            }
            other => bail!("canonical line {lineno} has unknown kind `{other}`"),
        }
    }
    let meta = meta.context("no opencode.meta line in canonical")?;

    // ── Mint the id map: session → new_id, each old id → a new id of the same shape ──
    let mut map: HashMap<String, String> = HashMap::new();
    if let Some(old) = meta.get("id").and_then(|x| x.as_str()) {
        map.insert(old.to_string(), new_id.to_string());
    }
    // OpenCode reads a session's messages in (time_created, id) order and a message's parts in id
    // order, so new ids ascend in canonical order: random tails would reorder rows that share a
    // millisecond, and every part of a message.
    let ascending = |prefix: &str, count: usize| {
        let mut ids: Vec<String> = (0..count).map(|_| mint_key(prefix)).collect();
        ids.sort();
        ids
    };
    let msg_new: HashMap<&str, String> = msg_order
        .iter()
        .map(String::as_str)
        .zip(ascending("msg_", msg_order.len()))
        .collect();
    for (o, n) in &msg_new {
        map.insert(o.to_string(), n.clone());
    }
    let part_new: HashMap<&str, String> = part_order
        .iter()
        .map(|(p, _)| p.as_str())
        .zip(ascending("prt_", part_order.len()))
        .collect();
    for (o, n) in &part_new {
        map.insert(o.to_string(), n.clone());
    }

    // Assemble messages: keep canonical order, hang parts on their host message (`messageID`
    // takes the host's new id; a row whose host is gone stays honest — refusing to install beats
    // a set of database rows pointing at nothing).
    let mut messages: Vec<serde_json::Value> = vec![];
    let mut parts_by_msg: HashMap<&str, Vec<serde_json::Value>> = HashMap::new();
    for (pid, omid) in &part_order {
        let Some(nmid) = msg_new.get(omid.as_str()) else {
            bail!("part {pid} has host message {omid} that is not in the canonical data");
        };
        let mut data = part_data[pid].clone();
        remap_ids(&mut data, &map);
        let o = data.as_object_mut().context("part.data is not an object")?;
        o.insert("id".into(), part_new[pid.as_str()].clone().into());
        o.insert("sessionID".into(), new_id.into());
        o.insert("messageID".into(), nmid.clone().into());
        parts_by_msg.entry(omid).or_default().push(data);
    }
    for omid in &msg_order {
        let mut data = msg_data[omid].clone();
        remap_ids(&mut data, &map);
        let o = data
            .as_object_mut()
            .context("message.data is not an object")?;
        o.insert("id".into(), msg_new[omid.as_str()].clone().into());
        o.insert("sessionID".into(), new_id.into());
        let parts = parts_by_msg.remove(omid.as_str()).unwrap_or_default();
        messages.push(serde_json::json!({ "info": data, "parts": parts }));
    }

    // info: meta brings only immutable columns, so slug/title were never in it (they change).
    // directory is written as the target cwd — import rewrites ownership into the cwd context of
    // the import anyway (§8.2). **No parentID**: the lineage between a copy and its source
    // session is recorded explicitly by the store link (the install module documentation), and a
    // parent reference pointing back into the original database only misleads.
    let title = gist_from(&messages).unwrap_or_else(|| "(copy imported by agit)".to_string());
    let created = meta
        .get("time_created")
        .and_then(|x| x.as_i64())
        .unwrap_or(0);
    let cwd_s = cwd.to_string_lossy().to_string();
    Ok(serde_json::json!({
        "info": {
            "id": new_id,
            "slug": slug_for_id(new_id),
            "projectID": meta.get("project_id").cloned().unwrap_or("global".into()),
            "directory": cwd_s,
            "path": "",
            "title": title,
            "agent": "build",
            "version": meta.get("version").cloned().unwrap_or("unknown".into()),
            "time": { "created": created, "updated": last_ms.max(created) },
        },
        "messages": messages,
    }))
}

/// Converts projected messages for a classic target's `opencode import` protocol.
///
/// A classic user message must name a model, which a projected user row does not carry; it
/// takes the model of the nearest assistant before it, else the first one in the session.
struct Projection {
    cwd: String,
    model: serde_json::Value,
    agent: serde_json::Value,
    parent: Option<String>,
}

impl Projection {
    fn new(content: &str, cwd: &Path) -> Self {
        let first = content
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|v| v["kind"] == PROJECTED && v["type"] == "assistant");
        let model = first
            .as_ref()
            .map(|v| v["data"]["model"].clone())
            .filter(|model| model["id"].is_string() && model["providerID"].is_string())
            .unwrap_or_else(|| serde_json::json!({ "id": "unknown", "providerID": "agit" }));
        let agent = first
            .as_ref()
            .map(|v| v["data"]["agent"].clone())
            .filter(serde_json::Value::is_string)
            .unwrap_or_else(|| "build".into());
        Self {
            cwd: cwd.to_string_lossy().into_owned(),
            model,
            agent,
            parent: None,
        }
    }

    /// The classic messages one row becomes, each as (message id, message data, parts): none for
    /// bookkeeping rows (agent and model switches, system notices), two for a compaction.
    fn classic(
        &mut self,
        v: &serde_json::Value,
    ) -> Vec<(String, serde_json::Value, Vec<serde_json::Value>)> {
        let Some(id) = v["id"].as_str().map(String::from) else {
            return vec![];
        };
        let data = &v["data"];
        let created = data
            .pointer("/time/created")
            .and_then(|x| x.as_i64())
            .or_else(|| v["time_created"].as_i64())
            .unwrap_or(0);
        let messages = match v["type"].as_str().unwrap_or_default() {
            "user" => vec![(id, self.user(created), user_parts(data, false))],
            "synthetic" => vec![(id, self.user(created), user_parts(data, true))],
            // The classic shape of a compaction (§7): a user boundary holding a compaction part,
            // answered by a finished `summary` assistant. OpenCode drops the history before a
            // boundary only when both are there; `recent` is the context the summary keeps
            // verbatim, so it travels with the summary.
            "compaction" => {
                let boundary = vec![serde_json::json!({
                    "type": "compaction",
                    "auto": data["reason"] == "auto",
                })];
                let summary_id = format!("{id}#summary");
                let mut summary = self.assistant(created, data, Some(&id));
                for (key, value) in [
                    ("mode", "compaction".into()),
                    ("agent", "compaction".into()),
                    ("summary", true.into()),
                    ("finish", "stop".into()),
                ] {
                    summary[key] = value;
                }
                // One part: OpenCode joins a message's text parts without a separator.
                let text = [&data["summary"], &data["recent"]]
                    .into_iter()
                    .filter_map(|text| text.as_str().filter(|t| !t.trim().is_empty()))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                let texts = if text.is_empty() {
                    vec![]
                } else {
                    vec![text_part(&text.into())]
                };
                vec![
                    (id, self.user(created), boundary),
                    (summary_id, summary, texts),
                ]
            }
            "assistant" => {
                if data["model"]["id"].is_string() && data["model"]["providerID"].is_string() {
                    self.model = data["model"].clone();
                }
                if data["agent"].is_string() {
                    self.agent = data["agent"].clone();
                }
                let parts = data["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| match item["type"].as_str()? {
                        "text" => Some(text_part(&item["text"])),
                        "reasoning" => Some(serde_json::json!({
                            "type": "reasoning",
                            "text": item["text"].as_str().unwrap_or_default(),
                            "time": {
                                "start": item.pointer("/time/created").cloned().unwrap_or(created.into()),
                                "end": item.pointer("/time/completed").cloned().unwrap_or(created.into()),
                            },
                        })),
                        "tool" => Some(tool_state_part(
                            item["name"].as_str().unwrap_or("tool"),
                            item["id"].clone(),
                            &item["state"],
                            item.pointer("/time/created").and_then(|x| x.as_i64()).unwrap_or(created),
                            item.pointer("/time/completed").and_then(|x| x.as_i64()).unwrap_or(created),
                        )),
                        _ => None,
                    })
                    .collect();
                let parent = self.parent.clone();
                vec![(id, self.assistant(created, data, parent.as_deref()), parts)]
            }
            "shell" => {
                let state = serde_json::json!({
                    "status": "completed",
                    "input": { "command": data["command"] },
                    "content": [{ "type": "text", "text": data["output"] }],
                });
                let part =
                    tool_state_part("bash", data["callID"].clone(), &state, created, created);
                let parent = self.parent.clone();
                vec![(
                    id,
                    self.assistant(created, data, parent.as_deref()),
                    vec![part],
                )]
            }
            _ => vec![],
        };
        if let Some((id, _, _)) = messages.iter().find(|(_, data, _)| data["role"] == "user") {
            self.parent = Some(id.clone());
        }
        messages
    }

    fn user(&self, created: i64) -> serde_json::Value {
        serde_json::json!({
            "role": "user",
            "time": { "created": created },
            "agent": self.agent,
            "model": { "providerID": self.model["providerID"], "modelID": self.model["id"] },
        })
    }

    fn assistant(
        &self,
        created: i64,
        data: &serde_json::Value,
        parent: Option<&str>,
    ) -> serde_json::Value {
        let mut info = serde_json::json!({
            "role": "assistant",
            "mode": self.agent,
            "agent": self.agent,
            "path": { "cwd": self.cwd, "root": self.cwd },
            "cost": data["cost"].as_f64().unwrap_or(0.0),
            "tokens": if data["tokens"].is_object() {
                data["tokens"].clone()
            } else {
                serde_json::json!({ "input": 0, "output": 0, "reasoning": 0,
                                    "cache": { "read": 0, "write": 0 } })
            },
            "modelID": self.model["id"],
            "providerID": self.model["providerID"],
            "time": {
                "created": created,
                "completed": data.pointer("/time/completed").and_then(|x| x.as_i64()).unwrap_or(created),
            },
            "finish": data["finish"].as_str().unwrap_or("stop"),
        });
        if let Some(parent) = parent {
            info["parentID"] = parent.into();
        }
        info
    }
}

fn text_part(text: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "type": "text", "text": text.as_str().unwrap_or_default() })
}

/// A projected prompt's classic parts: its text, then each attachment as a file part (the url
/// carries inline content) and each mentioned agent as an agent part. An attachment-only prompt
/// has no text part.
fn user_parts(data: &serde_json::Value, synthetic: bool) -> Vec<serde_json::Value> {
    let mut parts = vec![];
    if data["text"].as_str().is_some_and(|t| !t.is_empty()) {
        let mut part = text_part(&data["text"]);
        if synthetic {
            part["synthetic"] = true.into();
        }
        parts.push(part);
    }
    for file in data["files"].as_array().into_iter().flatten() {
        let Some(url) = file["uri"].as_str() else {
            continue;
        };
        let mut part = serde_json::json!({
            "type": "file",
            "mime": file["mime"].as_str().unwrap_or("application/octet-stream"),
            "url": url,
        });
        if let Some(name) = file["name"].as_str() {
            part["filename"] = name.into();
        }
        parts.push(part);
    }
    for agent in data["agents"].as_array().into_iter().flatten() {
        if let Some(name) = agent["name"].as_str() {
            parts.push(serde_json::json!({ "type": "agent", "name": name }));
        }
    }
    parts
}

/// A classic tool part from a projected tool state. The output is the text of the state's
/// content items; a call that never finished is written as the error it ended in, because the
/// importer accepts only finished calls.
fn tool_state_part(
    name: &str,
    call: serde_json::Value,
    state: &serde_json::Value,
    start: i64,
    end: i64,
) -> serde_json::Value {
    let input = match &state["input"] {
        value @ serde_json::Value::Object(_) => value.clone(),
        serde_json::Value::Null => serde_json::json!({}),
        value => serde_json::json!({ "input": value }),
    };
    let output = projected_tool_output(state);
    let mut classic = serde_json::json!({
        "input": input,
        "title": name,
        "metadata": {},
        "time": { "start": start, "end": end },
    });
    match state["status"].as_str() {
        Some("completed") => {
            classic["status"] = "completed".into();
            classic["output"] = output.into();
        }
        Some("error") => {
            classic["status"] = "error".into();
            classic["error"] = projected_tool_error(state).unwrap_or(output).into();
        }
        _ => {
            classic["status"] = "error".into();
            classic["error"] = "the tool call did not finish".into();
        }
    }
    serde_json::json!({
        "type": "tool",
        "tool": name,
        "callID": if call.is_string() { call } else { mint_key("call_").into() },
        "state": classic,
    })
}

/// The text a projected tool returned: its text content items, in order.
pub(crate) fn projected_tool_output(state: &serde_json::Value) -> String {
    state["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "text")
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The message a failed projected tool call ended with.
pub(crate) fn projected_tool_error(state: &serde_json::Value) -> Option<String> {
    state
        .pointer("/error/message")
        .or_else(|| state.pointer("/result/value"))
        .and_then(|x| x.as_str())
        .map(String::from)
}

/// Recursively replace a string **whose value is exactly** an old id with the new id.
///
/// Only whole-string equality is replaced, never a substring: user text can perfectly well
/// mention an id (pasting a log, showing someone how to use the CLI), and rewriting user text is
/// an unacceptable loss. In the other direction, the known reference shapes (an assistant's
/// `parentID`, a compaction's `tail_start_id`) are all a whole value that is one id, so
/// whole-string equality covers them — and covers a reference field added later for free.
fn remap_ids(v: &mut serde_json::Value, map: &HashMap<String, String>) {
    match v {
        serde_json::Value::String(s) => {
            if let Some(n) = map.get(s.as_str()) {
                *s = n.clone();
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(|x| remap_ids(x, map)),
        serde_json::Value::Object(o) => o.values_mut().for_each(|x| remap_ids(x, map)),
        _ => {}
    }
}

/// Take the first genuine user text out of export-shaped messages as the title.
fn gist_from(messages: &[serde_json::Value]) -> Option<String> {
    for m in messages {
        let role = m.pointer("/info/role").and_then(|x| x.as_str());
        if role != Some("user") {
            continue;
        }
        for p in m
            .get("parts")
            .and_then(|x| x.as_array())
            .into_iter()
            .flatten()
        {
            if p.get("type").and_then(|x| x.as_str()) != Some("text") {
                continue;
            }
            if p.get("synthetic")
                .and_then(|x| x.as_bool())
                .unwrap_or(false)
            {
                continue;
            }
            let t =
                super::preview::without_sender_line(p.get("text").and_then(|x| x.as_str())?).trim();
            if t.is_empty() {
                continue;
            }
            let one = t.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut s: String = one.chars().take(60).collect();
            if one.chars().count() > 60 {
                s.push('…');
            }
            return Some(s);
        }
    }
    None
}

/// install's input comes in two shapes — **discriminated by content** (the spirit of
/// infer_runtime):
///
/// * canonical jsonl (the same-family lossless path; `domain::install` does no byte rewriting
///   for format="opencode", and `rewrite_identity` deliberately has no branch for it): remint
///   everything;
/// * export JSON (the cross-family lossy path; [`render_export`] has already minted the ids):
///   persisted unchanged, because minting again would replace the new_id the resume command
///   refers to.
fn canonical_or_export(content: &str) -> bool {
    // true = canonical.
    content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .is_some_and(|v| v.get("kind").and_then(|x| x.as_str()) == Some("opencode.meta"))
}

/// Produce the export JSON string to feed to `opencode import`.
fn import_payload(content: &str, new_id: &str, cwd: &Path) -> Result<String> {
    let v = if canonical_or_export(content) {
        canonical_to_export(content, new_id, cwd)?
    } else {
        // The check at the exit of the rendering path: a single JSON object carrying a
        // messages array — otherwise the error happens **before anything reaches disk**.
        let v: serde_json::Value = serde_json::from_str(content)
            .context("neither canonical nor export shape — cannot install into OpenCode")?;
        if v.get("messages").and_then(|x| x.as_array()).is_none() {
            bail!(
                "export shape is missing the messages array — refusing to install (a broken file would make `opencode import` fail with an unreadable error)"
            );
        }
        v
    };
    // export is indented with two spaces (§8.1). Key order is serde_json's default
    // (alphabetical) — the import side parses by schema, where key order carries nothing.
    Ok(serde_json::to_string_pretty(&v)?)
}

/// Import once through the selected CLI contract; a V2 identity conflict is not a successful retry.
fn run_import(cmd: &mut std::process::Command, file: &Path, cwd: &Path, v2: bool) -> Result<()> {
    if v2 {
        cmd.args(["session", "import", "--standalone", "--directory"])
            .arg(cwd);
    } else {
        cmd.arg("import");
    }
    let out = cmd
        .arg(file)
        .current_dir(cwd)
        .output()
        .context("failed to run OpenCode session import")?;
    if out.status.success() {
        return Ok(());
    }
    bail!(
        "OpenCode session import failed (exit {:?}): {}\n  \
         the import receipt is at {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).trim(),
        file.display()
    )
}

impl Adapter for OpenCode {
    fn record_group(&self, value: &serde_json::Value) -> Option<String> {
        let field = if value["kind"] == "opencode.meta" {
            "id"
        } else {
            "session_id"
        };
        value[field]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    }

    fn id(&self) -> &'static str {
        "opencode"
    }

    fn cli(&self) -> &'static str {
        "opencode"
    }

    /// §8.3: it installs to disk (import writes to the database), it yields a resume command
    /// certain to run, and its last step goes through no private index — Resumable.
    fn start_command(&self, _cwd: &Path) -> Option<String> {
        Some("opencode".into())
    }

    fn resume_command(
        &self,
        id: &str,
        _cwd: &Path,
        prompt: Option<&str>,
        system: Option<&str>,
    ) -> Option<String> {
        (prompt.is_none() && system.is_none())
            .then(|| format!("opencode --session {}", super::shell_id(id)))
    }

    fn capability(&self) -> Capability {
        Capability::Resumable
    }

    fn format(&self) -> &'static str {
        // A family of its own: canonical jsonl (§4). Different from codex / claude-code, so
        // installing across families always goes through the IR (lossy); a same-family install
        // goes through canonical_to_export's full remint.
        "opencode"
    }

    fn sessions_for(&self, repo: &Path) -> Result<Vec<SessionRef>> {
        session_refs_for_repo(repo, false)
    }

    fn session_choices_for(&self, repo: &Path) -> Result<Vec<SessionRef>> {
        session_refs_for_repo(repo, true)
    }

    fn unreadable_store(&self) -> Option<String> {
        unreadable(&open(&db_path()?)?)
    }

    fn all_sessions(&self) -> Result<Vec<SessionRef>> {
        let Some(db) = db_path() else {
            return Ok(vec![]);
        };
        let cache = cache_dir()?;
        if !db.try_exists()? {
            return Ok(vec![]);
        }
        let con = open(&db).context("OpenCode session database cannot be read")?;
        Ok(list_all(&con)?
            .into_iter()
            .map(|l| to_ref(l, &cache))
            .collect())
    }

    /// Lookup: straight through the primary key (§1); when the row exists, materialize the
    /// canonical form into the cache per §4 and return that path.
    ///
    /// The backing store is not a file but a set of database rows (§9) — materialization is the
    /// one step that turns those rows into the "one file" shape every other consumer knows.
    /// Rewritten every time: the session may still be growing, so the cache has to carry the
    /// latest content; the mtime is set to `time_updated` so the link's "has it moved" test
    /// keeps holding. A missing database, a missing session, and a cache that cannot be written
    /// all honestly report None (not found) instead of handing back stale bytes.
    fn resolve(&self, session_id: &str, _cwd: Option<&Path>) -> Option<PathBuf> {
        cached_transcript(session_id).ok()
    }

    fn lookup_native_readonly(
        &self,
        session_id: &str,
        limits: super::native_snapshot::Limits,
    ) -> super::native_snapshot::Result<super::native_snapshot::Source> {
        let database = db_path().ok_or(super::native_snapshot::Unavailable::NotFound)?;
        native_snapshot::lookup(&database, session_id, limits)
    }

    fn snapshot_native_readonly(
        &self,
        source: &super::native_snapshot::Source,
        limits: super::native_snapshot::Limits,
    ) -> super::native_snapshot::Result<super::native_snapshot::Snapshot> {
        native_snapshot::read(source, limits)
    }

    fn parse(&self, text: &str) -> Result<Session> {
        Ok(parse_native(text, false)?.session)
    }

    fn render(&self, session: &Session, new_id: &str, cwd: &Path) -> Result<String> {
        self.render_with(session, new_id, cwd, &super::ToolDetails::default())
    }

    fn render_with(
        &self,
        session: &Session,
        new_id: &str,
        cwd: &Path,
        details: &super::ToolDetails,
    ) -> Result<String> {
        Ok(serde_json::to_string_pretty(&render_export(
            session, new_id, cwd, details,
        )?)?)
    }

    fn mint_id(&self) -> String {
        mint_key("ses_")
    }

    /// The target CLI selects the transfer protocol; native storage detection selects reads.
    fn install(&self, content: &str, new_id: &str, cwd: &Path) -> Result<Installed> {
        let cli = super::which(self.cli()).context(
            "the `opencode` executable was not found — cannot install.\n  \
             Install the CLI before restoring a session.",
        )?;
        let v2 = transfer::is_v2(&cli)?;
        let mut cross_runtime = serde_json::from_str::<serde_json::Value>(content).ok();
        let prepared = if let Some(value) = cross_runtime.as_mut().filter(|v| {
            v.pointer("/info/agit/sourceRuntime").is_some()
                && v["messages"].as_array().is_some_and(|messages| {
                    messages
                        .iter()
                        .any(|message| message["info"]["role"] == "user")
                })
        }) {
            let model = local_restore_model(&cli, cwd)?;
            set_restore_model(value, &model);
            Some(serde_json::to_string_pretty(value)?)
        } else {
            None
        };
        let content = prepared.as_deref().unwrap_or(content);
        let payload = if v2 {
            transfer::payload(content, new_id, cwd)?
        } else {
            import_payload(content, new_id, cwd)?
        };
        let dir = receipt_dir()?;
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let path = dir.join(format!("{new_id}.json"));
        std::fs::write(&path, &payload)
            .with_context(|| format!("cannot write {}", path.display()))?;
        run_import(&mut std::process::Command::new(cli), &path, cwd, v2)?;
        let limits = super::native_snapshot::Limits::capture();
        let source = native_snapshot::lookup(
            &db_path().context("OpenCode database is unavailable")?,
            new_id,
            limits,
        )
        .context("OpenCode import did not create the requested native session")?;
        native_snapshot::read(&source, limits)
            .context("the imported OpenCode session cannot be read completely")?;
        Ok(Installed {
            session_id: new_id.to_string(),
            next: Next::Resume(format!(
                "(cd {} && opencode --session {new_id})",
                cwd.display()
            )),
            path,
        })
    }
}

/// install's testable core: the CLI path and the receipt directory are both parameters; when
/// `shim_log` is set, argv is written there (the test shim uses it to pin that install really
/// invoked the CLI as `import <file>`).
///
/// The trait's `install` only wires this up to `which("opencode")` and [`receipt_dir`] — tests
/// do not call that one, so they never depend on a binary that may not exist in CI.
#[cfg(test)]
#[cfg(unix)]
fn install_via(
    content: &str,
    new_id: &str,
    cwd: &Path,
    receipts: &Path,
    cli: &Path,
    shim_log: Option<&Path>,
) -> Result<Installed> {
    let payload = import_payload(content, new_id, cwd)?;
    std::fs::create_dir_all(receipts)
        .with_context(|| format!("cannot create {}", receipts.display()))?;
    let path = receipts.join(format!("{new_id}.json"));
    std::fs::write(&path, &payload).with_context(|| format!("cannot write {}", path.display()))?;
    let mut cmd = std::process::Command::new(cli);
    if let Some(log) = shim_log {
        cmd.env("SHIM_LOG", log);
    }
    run_import(&mut cmd, &path, cwd, false)?;
    Ok(Installed {
        session_id: new_id.to_string(),
        next: Next::Resume(format!(
            "(cd {} && opencode --session {new_id})",
            cwd.display()
        )),
        path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_directory_uses_only_absolute_xdg_config_overrides() {
        let custom = Path::new("/custom/config");
        assert_eq!(
            skill_dir_from(Some(custom.as_os_str()), Some(Path::new("/home/user"))).unwrap(),
            custom.join("opencode/skills/agit")
        );
        assert_eq!(
            skill_dir_from(
                Some(Path::new("relative").as_os_str()),
                Some(Path::new("/home/user"))
            )
            .unwrap(),
            Path::new("/home/user/.config/opencode/skills/agit")
        );
    }

    #[test]
    fn canonical_record_emission_preserves_native_wrapper_bytes() {
        let meta = CanonicalRecord::Meta {
            id: "se\"s",
            project_id: "project",
            parent_id: Some("p"),
            directory: "/a\nb",
            created: -4,
            version: "v\\t",
        }
        .text();
        assert_eq!(
            meta,
            r#"{"directory":"/a\nb","id":"se\"s","kind":"opencode.meta","parent_id":"p","project_id":"project","time_created":-4,"version":"v\\t"}"#
        );
        let message = CanonicalRecord::Message {
            id: "m\"",
            session: "s",
            created: -3,
            data: r#"{ "z": 1, "a": [true] }"#,
        }
        .text();
        assert_eq!(
            message,
            r#"{"id":"m\"","kind":"message","session_id":"s","time_created":-3,"data":{ "z": 1, "a": [true] }}"#
        );
        let part = CanonicalRecord::Part {
            id: "p",
            message: "m",
            session: "s",
            created: 0,
            data: r#"{"type":"future","payload":"kept"}"#,
        }
        .text();
        assert_eq!(
            part,
            r#"{"id":"p","kind":"part","message_id":"m","session_id":"s","time_created":0,"data":{"type":"future","payload":"kept"}}"#
        );
    }

    // ── Real shapes from the probing documentation (§2.1/§2.2), inlined as fixtures ──

    const META: &str = r#"{"id":"ses_aaa111","kind":"opencode.meta","project_id":"global","parent_id":null,"directory":"/repo","time_created":1785832540699,"version":"1.18.13"}"#;

    fn msg(id: &str, tc: i64, data: &str) -> String {
        format!(
            r#"{{"id":"{id}","kind":"message","session_id":"ses_aaa111","time_created":{tc},"data":{data}}}"#
        )
    }

    fn part(id: &str, mid: &str, tc: i64, data: &str) -> String {
        format!(
            r#"{{"id":"{id}","kind":"part","message_id":"{mid}","session_id":"ses_aaa111","time_created":{tc},"data":{data}}}"#
        )
    }

    /// A minimal complete session: one human question + one edit + one reply + the known
    /// structural parts and every mapped shape. The key order is the key order in the
    /// §2.1/§2.2 documentation.
    fn realistic() -> String {
        let mut lines = vec![META.to_string()];
        lines.push(msg(
            "msg_u1",
            1000,
            r#"{"role":"user","time":{"created":1000},"agent":"build","model":{"providerID":"einsia","modelID":"kimi-k3"},"summary":{"diffs":[]}}"#,
        ));
        lines.push(part(
            "prt_u1",
            "msg_u1",
            1001,
            r#"{"type":"text","text":"fix the typos in the README"}"#,
        ));
        // One of the §6 injection shapes: the replay channel.
        lines.push(part(
            "prt_u2",
            "msg_u1",
            1002,
            r#"{"type":"text","synthetic":true,"text":"Called the Read tool with the following input: {\"filePath\":\"/repo/README.md\"}"}"#,
        ));
        // Attachment: attaches to the owning UserPrompt's paths; the base64 body stays out
        // of the IR.
        lines.push(part(
            "prt_u3",
            "msg_u1",
            1003,
            r#"{"type":"file","url":"data:image/png;base64,iVBOR","mime":"image/png","filename":"typo-screenshot.png"}"#,
        ));
        lines.push(msg(
            "msg_a1",
            2000,
            r#"{"parentID":"msg_u1","role":"assistant","mode":"build","agent":"build","path":{"cwd":"/repo","root":"/repo"},"cost":0,"tokens":{"input":1,"output":1,"reasoning":0,"cache":{"read":0,"write":0}},"modelID":"kimi-k3","providerID":"einsia","time":{"created":2000,"completed":2900},"finish":"stop"}"#,
        ));
        // Plaintext reasoning: counted as Other, never rendered.
        lines.push(part(
            "prt_a1",
            "msg_a1",
            2001,
            r#"{"type":"reasoning","text":"look at the diff first","time":{"start":2001,"end":2010}}"#,
        ));
        lines.push(part(
            "prt_a2",
            "msg_a1",
            2100,
            r#"{"type":"tool","tool":"edit","callID":"call_x1","state":{"status":"completed","input":{"filePath":"/repo/README.md"},"output":"ok","title":"edit /repo/README.md","metadata":{},"time":{"start":2100,"end":2110}}}"#,
        ));
        // A read tool: ToolUse (the allowlist promotes only edit/write).
        lines.push(part(
            "prt_a3",
            "msg_a1",
            2200,
            r#"{"type":"tool","tool":"bash","callID":"call_x2","state":{"status":"completed","input":{"command":"ls"},"output":"...","metadata":{},"time":{"start":2200,"end":2210}}}"#,
        ));
        // A file-change receipt: Other + files[], with no second count for the edit.
        lines.push(part(
            "prt_a4",
            "msg_a1",
            2300,
            r#"{"type":"patch","hash":"deadbeef","files":["/repo/README.md"]}"#,
        ));
        // Known structural parts: no event, and not counted as dropped.
        lines.push(part(
            "prt_a5",
            "msg_a1",
            2400,
            r#"{"type":"step-start","snapshot":"abc"}"#,
        ));
        lines.push(part(
            "prt_a6",
            "msg_a1",
            2500,
            r#"{"type":"step-finish","reason":"stop","tokens":{"input":1},"cost":0}"#,
        ));
        lines.push(part(
            "prt_a7",
            "msg_a1",
            2600,
            r#"{"type":"text","text":"fixed it.","time":{"start":2600,"end":2650}}"#,
        ));
        lines.join("\n") + "\n"
    }

    #[test]
    fn parses_the_documented_part_zoo() {
        let s = OpenCode.parse(&realistic()).unwrap();
        assert_eq!(s.id, "ses_aaa111");
        assert_eq!(s.runtime, "opencode");
        assert_eq!(s.cwd.as_deref(), Some("/repo"));
        let c = s.counts();
        assert_eq!(c.prompts, 1, "a synthetic injection is not a prompt");
        assert_eq!(c.replies, 1);
        assert_eq!(c.tools, 1, "bash is a ToolUse");
        assert_eq!(c.edits, 1, "edit is promoted to FileEdit");
        // reasoning + patch + the synthetic injection are Other; the step parts are not
        // counted.
        assert_eq!(
            c.dropped,
            3,
            "events: {:?}",
            s.events.iter().map(|e| e.kind).collect::<Vec<_>>()
        );
        assert_eq!(c.compactions, 0);
        // The attachment filename hangs on the UserPrompt's paths; the edit's path is there.
        let prompt = s
            .events
            .iter()
            .find(|e| e.kind == EventKind::UserPrompt)
            .unwrap();
        assert_eq!(prompt.paths, vec!["typo-screenshot.png"]);
        let edit = s
            .events
            .iter()
            .find(|e| e.kind == EventKind::FileEdit)
            .unwrap();
        assert_eq!(edit.paths, vec!["/repo/README.md"]);
        // The text part's time.start becomes RFC3339.
        assert_eq!(
            s.events
                .iter()
                .find(|e| e.kind == EventKind::AssistantReply)
                .unwrap()
                .timestamp
                .as_deref(),
            Some("1970-01-01T00:00:02.600Z")
        );
    }

    /// The gist takes the human line and skips the synthetic injection (§6).
    #[test]
    fn synthetic_text_is_not_a_prompt_nor_the_gist() {
        let mut lines = vec![META.to_string()];
        lines.push(msg(
            "msg_u1",
            1000,
            r#"{"role":"user","time":{"created":1000}}"#,
        ));
        lines.push(part(
            "prt_u1",
            "msg_u1",
            1001,
            r#"{"type":"text","synthetic":true,"text":"<system-reminder>Note: The user opened /repo/x.rs</system-reminder>"}"#,
        ));
        lines.push(part(
            "prt_u2",
            "msg_u1",
            1002,
            r#"{"type":"text","text":"question"}"#,
        ));
        let s = OpenCode.parse(&(lines.join("\n") + "\n")).unwrap();
        assert_eq!(s.counts().prompts, 1);
        assert_eq!(s.counts().dropped, 1);
        assert_eq!(s.gist(10).as_deref(), Some("question"));
    }

    /// The §7 triple collapses into one CompactSummary: boundary + merged summary text, with
    /// the continuation injection an ordinary synthetic (landing in Other). The timestamp comes
    /// from the boundary message.
    #[test]
    fn compaction_triple_merges_into_one_summary_event() {
        let mut lines = vec![META.to_string()];
        lines.push(msg(
            "msg_u1",
            1000,
            r#"{"role":"user","time":{"created":1000}}"#,
        ));
        lines.push(part(
            "prt_u1",
            "msg_u1",
            1001,
            r#"{"type":"text","text":"ask"}"#,
        ));
        lines.push(msg(
            "msg_c1",
            5000,
            r#"{"role":"user","time":{"created":5000}}"#,
        ));
        lines.push(part(
            "prt_c1",
            "msg_c1",
            5001,
            r#"{"type":"compaction","auto":true,"overflow":false,"tail_start_id":"msg_s1"}"#,
        ));
        lines.push(msg(
            "msg_s1",
            5100,
            r#"{"role":"assistant","mode":"compaction","agent":"compaction","summary":true,"time":{"created":5100}}"#,
        ));
        lines.push(part(
            "prt_s1",
            "msg_s1",
            5101,
            r###"{"type":"text","text":"## Objective\n- fix the typos"}"###,
        ));
        lines.push(msg(
            "msg_u2",
            5200,
            r#"{"role":"user","time":{"created":5200}}"#,
        ));
        lines.push(part(
            "prt_u2",
            "msg_u2",
            5201,
            r#"{"type":"text","synthetic":true,"text":"Continue if you have next steps…","metadata":{"compaction_continue":true}}"#,
        ));
        let s = OpenCode.parse(&(lines.join("\n") + "\n")).unwrap();
        let c = s.counts();
        assert_eq!(c.compactions, 1, "the triple must be one event");
        assert_eq!(
            c.prompts, 1,
            "neither the summary nor the continuation injection is a prompt"
        );
        assert_eq!(c.dropped, 1, "the continuation injection counts as Other");
        let cs = s
            .events
            .iter()
            .find(|e| e.kind == EventKind::CompactSummary)
            .unwrap();
        assert_eq!(cs.text.as_deref(), Some("## Objective\n- fix the typos"));
        assert!(
            cs.kind.is_lossy_summary(),
            "a lossy summary must never be fed to merge"
        );
        assert_eq!(
            s.gist(10).as_deref(),
            Some("ask"),
            "the gist skips the compact boundary"
        );
    }

    fn compaction_block(boundary_id: &str, summary_id: &str) -> Vec<String> {
        vec![
            msg(boundary_id, 1000, r#"{"role":"user"}"#),
            part(
                "boundary-part",
                boundary_id,
                1001,
                r#"{"type":"compaction"}"#,
            ),
            msg(
                summary_id,
                2000,
                r#"{"role":"assistant","mode":"compaction"}"#,
            ),
            part(
                "summary-part",
                summary_id,
                2001,
                r#"{"type":"text","text":"selected summary"}"#,
            ),
        ]
    }

    fn assert_evidence_matches_text(text: &str) -> ParsedSession {
        let parsed = parse_with_compaction_evidence(text).unwrap();
        assert!(parse_native(text, false).unwrap().compactions.is_empty());
        assert_eq!(
            serde_json::to_value(&parsed.session).unwrap(),
            serde_json::to_value(OpenCode.parse(text).unwrap()).unwrap()
        );
        let lines: Vec<_> = text.lines().collect();
        for (index, evidence) in &parsed.compactions {
            let event = &parsed.session.events[*index];
            assert_eq!(event.kind, EventKind::CompactSummary);
            assert_eq!(event.line, evidence.boundary_lines.first().copied());
            let bodies: Vec<_> = evidence
                .summary_lines
                .iter()
                .map(|line| {
                    let row: serde_json::Value = serde_json::from_str(lines[*line]).unwrap();
                    assert_eq!(row["kind"], "part");
                    assert_eq!(row["data"]["type"], "text");
                    row["data"]["text"].as_str().unwrap().to_owned()
                })
                .collect();
            let reconstructed = (!bodies.is_empty()).then(|| bodies.join("\n"));
            assert_eq!(event.text, reconstructed);
        }
        parsed
    }

    #[test]
    fn compaction_evidence_keeps_repeated_boundary_sources() {
        let mut lines = compaction_block("boundary", "summary");
        lines.push(lines[1].clone());
        let parsed = assert_evidence_matches_text(&lines.join("\n"));
        assert_eq!(parsed.session.events.len(), 1);
        assert_eq!(
            parsed.compactions[&0],
            CompactionEvidence {
                boundary_lines: vec![1, 4],
                summary_lines: vec![3],
            }
        );
    }

    #[test]
    fn compaction_evidence_keeps_isolated_occurrences_separate() {
        let mut lines = compaction_block("boundary-a", "summary-a");
        lines.extend(compaction_block("boundary-b", "summary-b"));
        let parsed = assert_evidence_matches_text(&lines.join("\n"));
        assert_eq!(parsed.compactions.len(), 2);
        assert_eq!(
            parsed.compactions[&0],
            CompactionEvidence {
                boundary_lines: vec![1],
                summary_lines: vec![3],
            }
        );
        assert_eq!(
            parsed.compactions[&1],
            CompactionEvidence {
                boundary_lines: vec![5],
                summary_lines: vec![7],
            }
        );
    }

    #[test]
    fn compaction_evidence_indexes_sorted_events_and_unfiltered_input_lines() {
        let mut lines = compaction_block("boundary", "summary");
        lines.insert(2, r#"{"kind":"unknown"}"#.into());
        lines.insert(0, "{".into());
        lines.insert(0, String::new());
        let parsed = assert_evidence_matches_text(&lines.join("\n"));
        assert_eq!(parsed.session.events.len(), 2);
        assert_eq!(parsed.session.events[1].kind, EventKind::Other);
        assert_eq!(
            parsed.compactions[&0],
            CompactionEvidence {
                boundary_lines: vec![3],
                summary_lines: vec![6],
            }
        );
    }

    #[test]
    fn compaction_evidence_records_only_contributing_summary_text() {
        let mut lines = compaction_block("boundary", "summary");
        lines.extend([
            part("blank", "summary", 2100, r#"{"type":"text","text":"  \t"}"#),
            part(
                "reasoning",
                "summary",
                2200,
                r#"{"type":"reasoning","text":"private reasoning"}"#,
            ),
            part("missing", "summary", 2300, r#"{"type":"text"}"#),
            part(
                "continuation",
                "summary",
                2400,
                r#"{"type":"text","text":" continuation "}"#,
            ),
        ]);
        let parsed = assert_evidence_matches_text(&lines.join("\n"));
        assert_eq!(parsed.compactions[&0].summary_lines, vec![3, 7]);
        assert_eq!(
            parsed.session.events[0].text.as_deref(),
            Some("selected summary\n continuation ")
        );
    }

    #[test]
    fn compaction_evidence_does_not_assign_parts_to_unrelated_empty_hosts() {
        let mut lines = compaction_block("boundary", "summary");
        lines.insert(0, msg("unused", 900, r#"{"role":"user"}"#));
        let parsed = assert_evidence_matches_text(&lines.join("\n"));
        assert_eq!(
            parsed.compactions[&0],
            CompactionEvidence {
                boundary_lines: vec![2],
                summary_lines: vec![4],
            }
        );
    }

    #[test]
    fn compaction_evidence_preserves_missing_and_conflicting_host_mapping() {
        let mut lines = compaction_block("boundary", "summary");
        lines.insert(2, msg("unused", 1500, r#"{"role":"user"}"#));
        let parsed = assert_evidence_matches_text(&lines.join("\n"));
        assert_eq!(parsed.compactions[&0].summary_lines, Vec::<usize>::new());
        assert_eq!(parsed.session.events[0].text, None);
        assert_eq!(
            parsed.session.events[1].text.as_deref(),
            Some("selected summary")
        );

        let mut lines = compaction_block("boundary", "summary");
        lines.remove(0);
        let parsed = assert_evidence_matches_text(&lines.join("\n"));
        assert!(parsed.compactions.is_empty());

        let mut lines = compaction_block("boundary", "summary");
        lines.truncate(2);
        let parsed = assert_evidence_matches_text(&lines.join("\n"));
        assert!(parsed.compactions[&0].summary_lines.is_empty());
        assert_eq!(parsed.session.events[0].text, None);
    }

    #[test]
    fn compaction_evidence_keeps_reused_identities_on_their_source_occurrences() {
        let mut lines = compaction_block("boundary", "summary");
        lines.extend(lines.clone());
        let parsed = assert_evidence_matches_text(&lines.join("\n"));
        assert_eq!(parsed.compactions.len(), 2);
        for index in [0, 1] {
            assert_eq!(
                parsed.compactions[&index],
                CompactionEvidence {
                    boundary_lines: vec![index * 4 + 1],
                    summary_lines: vec![index * 4 + 3],
                }
            );
        }
    }

    #[test]
    fn repeated_message_definitions_do_not_duplicate_or_move_tool_parts() {
        let tool = |id, host| {
            part(
                id,
                host,
                1100,
                r#"{"type":"tool","tool":"bash","state":{"status":"completed"}}"#,
            )
        };
        let mut lines = vec![
            msg("host", 1000, r#"{"role":"assistant"}"#),
            tool("call", "host"),
        ];
        let coordinates = |lines: &[String]| {
            OpenCode
                .parse(&lines.join("\n"))
                .unwrap()
                .events
                .into_iter()
                .filter(|event| event.kind == EventKind::ToolUse)
                .map(|event| event.line.unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(coordinates(&lines), [1]);
        lines.extend([
            msg("other", 2000, r#"{"role":"assistant"}"#),
            tool("late", "host"),
            msg("host", 3000, r#"{"role":"assistant","finish":"stop"}"#),
            tool("call", "host"),
        ]);
        assert_eq!(coordinates(&lines), [1, 3, 5]);
        assert_eq!(coordinates(&lines[..2]), [1]);
    }

    #[test]
    fn forward_parts_require_a_unique_host_definition() {
        let mut lines = vec![
            part(
                "call",
                "host",
                1000,
                r#"{"type":"tool","tool":"bash","state":{"status":"completed"}}"#,
            ),
            msg("host", 2000, r#"{"role":"assistant"}"#),
        ];
        let parsed = OpenCode.parse(&lines.join("\n")).unwrap();
        assert_eq!(parsed.events[0].kind, EventKind::ToolUse);
        assert_eq!(parsed.events[0].line, Some(0));
        lines.push(msg("host", 3000, r#"{"role":"assistant"}"#));
        let parsed = OpenCode.parse(&lines.join("\n")).unwrap();
        assert_eq!(parsed.events.len(), 1);
        assert_eq!(parsed.events[0].kind, EventKind::Other);
        assert_eq!(parsed.events[0].line, Some(0));
    }

    #[test]
    fn compaction_evidence_is_empty_for_ordinary_native_events() {
        let parsed = assert_evidence_matches_text(&realistic());
        assert!(parsed.compactions.is_empty());
        assert!(
            parse_with_compaction_evidence("")
                .unwrap()
                .compactions
                .is_empty()
        );
    }

    /// An unknown part type and an unknown outer kind both land in dropped, never silently
    /// (subtask/snapshot/agent from the §2.2 documentation have no instance in this database,
    /// and a future type works the same way).
    #[test]
    fn unknown_part_types_are_counted_not_silently_dropped() {
        let mut lines = vec![META.to_string()];
        lines.push(msg(
            "msg_u1",
            1000,
            r#"{"role":"user","time":{"created":1000}}"#,
        ));
        lines.push(part(
            "prt_u1",
            "msg_u1",
            1001,
            r#"{"type":"text","text":"ask"}"#,
        ));
        lines.push(part(
            "prt_x1",
            "msg_u1",
            1002,
            r#"{"type":"subtask","agent":"explore","description":"find it"}"#,
        ));
        lines.push(r#"{"id":"zzz1","kind":"future-thing","time_created":1003}"#.to_string());
        let s = OpenCode.parse(&(lines.join("\n") + "\n")).unwrap();
        let c = s.counts();
        assert_eq!(c.prompts, 1);
        assert_eq!(
            c.dropped, 2,
            "an unknown part type and an unknown kind each count once"
        );
        let others: Vec<usize> = s
            .events
            .iter()
            .filter(|e| e.kind == EventKind::Other)
            .filter_map(|e| e.line)
            .collect();
        assert_eq!(
            others,
            vec![3, 4],
            "the line number must be carried so the raw line can be located"
        );
    }

    /// A corrupt line is skipped instead of failing the whole parse (as in the other three
    /// adapters: a transcript can be truncated).
    #[test]
    fn corrupt_lines_are_skipped_not_fatal() {
        let good = realistic();
        let s = OpenCode
            .parse(&format!("NOT JSON\n{good}{{trunca"))
            .unwrap();
        assert_eq!(s.counts().prompts, 1);
    }

    // ── Database side: reading and materializing from a fixture db ──

    /// Build a temporary database whose schema is the **columns actually used** from the real
    /// tables (§1), with rows in the shapes from the probing documentation.
    fn fixture_db() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("opencode.db");
        let con = Connection::open(&p).unwrap();
        con.execute_batch(
            "CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT NOT NULL);
             CREATE TABLE session (
                 id TEXT PRIMARY KEY, project_id TEXT NOT NULL, parent_id TEXT,
                 directory TEXT NOT NULL, time_created INTEGER NOT NULL,
                 time_updated INTEGER NOT NULL, version TEXT NOT NULL);
             CREATE TABLE message (
                 id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                 time_created INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE TABLE part (
                 id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL,
                 time_created INTEGER NOT NULL, data TEXT NOT NULL);
             INSERT INTO project VALUES ('proj1', '/repo/one'), ('proj2', '/repo/two'), ('global', '/');
             INSERT INTO session VALUES
               ('ses_one', 'proj1', NULL, '/repo/one', 100, 190, '1.18.13'),
               ('ses_two', 'proj2', NULL, '/repo/two', 200, 290, '1.18.13'),
               -- A session started from a subdirectory: directory ≠ worktree, caught by the join
               ('ses_sub', 'proj1', NULL, '/repo/one/sub', 300, 390, '1.18.13'),
               -- A session in the global project is attributed by directory alone (§5)
               ('ses_global', 'global', NULL, '/repo/one', 400, 490, '1.18.13');
             INSERT INTO message VALUES
               ('msg_m1', 'ses_one', 110, '{\"role\":\"user\",\"time\":{\"created\":110}}'),
               ('msg_m2', 'ses_one', 120, '{\"role\":\"assistant\",\"parentID\":\"msg_m1\",\"time\":{\"created\":120},\"finish\":\"stop\"}');
             INSERT INTO part VALUES
               ('prt_p1', 'msg_m1', 'ses_one', 111, '{\"type\":\"text\",\"text\":\"question\"}'),
               ('prt_p2', 'msg_m2', 'ses_one', 121, '{\"type\":\"text\",\"text\":\"answer\"}');",
        )
        .unwrap();
        (d, p)
    }

    /// Step-finish cannot admit an unfinished first observation; later reads use retained row state.
    #[test]
    fn archive_frontier_survives_sqlite_streaming_row_updates() {
        use crate::domain::native_archive;
        use sha2::{Digest, Sha256};
        for (finish, tool_status) in [
            (Some("stop"), None),
            (Some("tool-calls"), Some("completed")),
            (None, Some("error")),
        ] {
            let (_directory, path) = fixture_db();
            let con = Connection::open(&path).unwrap();
            // The inherited fixture message is an installed, completed assistant.
            con.execute("UPDATE message SET data = ?1 WHERE id = 'msg_m2'", [r#"{"role":"assistant","parentID":"msg_m1","time":{"created":120,"completed":125},"finish":"stop"}"#]).unwrap();
            let installed = materialize(&con, "ses_one").unwrap().text;
            let initial_hash = hex::encode(Sha256::digest(installed.as_bytes()));
            let state = native_archive::opencode::State::installed(installed.as_bytes(), "ses_one")
                .unwrap();
            let initial = native_archive::Frontier {
                bytes: installed.len() as u64,
                sha256: initial_hash.clone(),
            };
            con.execute(
                "INSERT INTO message VALUES ('msg_active', 'ses_one', 130, ?1)",
                [r#"{"role":"assistant","time":{"created":130}}"#],
            )
            .unwrap();
            if tool_status.is_some() {
                con.execute(
                    "INSERT INTO part VALUES ('prt_active', 'msg_active', 'ses_one', 131, ?1)",
                    [r#"{"type":"tool","state":{"status":"running","output":"partial"}}"#],
                )
                .unwrap();
            }
            let held = |text: &str| {
                let result = state.observe(text.as_bytes(), &initial).unwrap();
                assert_eq!(result.record_count, 0);
                assert_eq!(result.frontier.bytes, installed.len() as u64);
                assert_eq!(result.pending_bytes, text.len() - installed.len());
            };
            held(&materialize(&con, "ses_one").unwrap().text);
            if let Some(status) = tool_status {
                con.execute("UPDATE part SET data = ?1 WHERE id = 'prt_active'", [format!(r#"{{"type":"tool","state":{{"status":"{status}","output":"final output","future":9007199254740993.00000000001}}}}"#)]).unwrap();
            }
            let mut message = serde_json::json!({"role":"assistant","tokens":{"output":17},"time":{"created":130}});
            if let Some(finish) = finish {
                message["finish"] = finish.into();
            } else {
                message["error"] = serde_json::json!({"name":"MessageAbortedError"});
            }
            con.execute(
                "UPDATE message SET data = ?1 WHERE id = 'msg_active'",
                [message.to_string()],
            )
            .unwrap();
            let step_finish = materialize(&con, "ses_one").unwrap().text;
            held(&step_finish);
            // Generic line capture models the invalid early frontier as a negative control.
            let early = native_archive::capture(
                step_finish.as_bytes(),
                installed.len() as u64,
                &initial_hash,
            )
            .unwrap();
            assert_eq!(early.record_count, 1 + usize::from(tool_status.is_some()));
            con.execute(
                "INSERT INTO part VALUES ('prt_patch', 'msg_active', 'ses_one', 132, ?1)",
                [r#"{"type":"patch","hash":"synthetic-patch","files":["synthetic.txt"]}"#],
            )
            .unwrap();
            held(&materialize(&con, "ses_one").unwrap().text);
            message["time"]["completed"] = 140.into();
            con.execute(
                "UPDATE message SET data = ?1 WHERE id = 'msg_active'",
                [message.to_string()],
            )
            .unwrap();
            let terminal = materialize(&con, "ses_one").unwrap().text;
            assert!(matches!(
                native_archive::capture(
                    terminal.as_bytes(),
                    early.frontier.bytes,
                    &early.frontier.sha256
                ),
                Err(native_archive::CaptureError::BaselineChanged)
            ));
            let accepted = state.observe(terminal.as_bytes(), &initial).unwrap();
            assert_eq!(
                accepted.record_count,
                2 + usize::from(tool_status.is_some())
            );
            assert_eq!(accepted.records, &terminal[installed.len()..]);
            assert!(accepted.records.contains("synthetic-patch"));
            if tool_status.is_some() {
                assert!(accepted.records.contains("9007199254740993.00000000001"));
                assert!(!accepted.records.contains("partial"));
            }
            assert_eq!(accepted.pending_bytes, 0);
            con.execute(
                "UPDATE session SET time_updated = time_updated + 1 WHERE id = 'ses_one'",
                [],
            )
            .unwrap();
            let reread = materialize(&con, "ses_one").unwrap().text;
            assert_eq!(reread, terminal);
            let repeated = accepted
                .state
                .observe(reread.as_bytes(), &accepted.frontier)
                .unwrap();
            assert_eq!(repeated.record_count, 0);
            assert_eq!(repeated.frontier, accepted.frontier);
        }
    }

    /// The §4 canonical shape matches the spec **byte for byte**: the meta line carries
    /// immutable columns only, message comes before part, and data is embedded verbatim without
    /// reserialization.
    #[test]
    fn materialization_matches_the_canonical_spec_byte_for_byte() {
        let (_d, p) = fixture_db();
        let con = open(&p).unwrap();
        assert!(schema_ok(&con));
        let m = materialize(&con, "ses_one").unwrap();
        let expect = concat!(
            "{\"directory\":\"/repo/one\",\"id\":\"ses_one\",\"kind\":\"opencode.meta\",\"parent_id\":null,\"project_id\":\"proj1\",\"time_created\":100,\"version\":\"1.18.13\"}\n",
            "{\"id\":\"msg_m1\",\"kind\":\"message\",\"session_id\":\"ses_one\",\"time_created\":110,\"data\":{\"role\":\"user\",\"time\":{\"created\":110}}}\n",
            "{\"id\":\"prt_p1\",\"kind\":\"part\",\"message_id\":\"msg_m1\",\"session_id\":\"ses_one\",\"time_created\":111,\"data\":{\"type\":\"text\",\"text\":\"question\"}}\n",
            "{\"id\":\"msg_m2\",\"kind\":\"message\",\"session_id\":\"ses_one\",\"time_created\":120,\"data\":{\"role\":\"assistant\",\"parentID\":\"msg_m1\",\"time\":{\"created\":120},\"finish\":\"stop\"}}\n",
            "{\"id\":\"prt_p2\",\"kind\":\"part\",\"message_id\":\"msg_m2\",\"session_id\":\"ses_one\",\"time_created\":121,\"data\":{\"type\":\"text\",\"text\":\"answer\"}}\n",
        );
        assert_eq!(m.text, expect, "canonical bytes must be stable (§4)");
        assert_eq!(m.updated_ms, 190);
        // time_updated must never appear in the materialized result (§3 conclusion 3: a noise
        // column).
        assert!(!m.text.contains("time_updated"));
    }

    /// Two materializations are byte-identical — the property verified in §4, pinned here.
    #[test]
    fn materialization_is_byte_stable_across_rereads() {
        let (_d, p) = fixture_db();
        let con = open(&p).unwrap();
        let a = materialize(&con, "ses_one").unwrap();
        let b = materialize(&con, "ses_one").unwrap();
        assert_eq!(a.text, b.text);
    }

    /// End to end: fixture database → canonical → IR, with mapping and bytes on one chain.
    #[test]
    fn db_to_ir_roundtrip() {
        let (_d, p) = fixture_db();
        let con = open(&p).unwrap();
        let m = materialize(&con, "ses_one").unwrap();
        let s = OpenCode.parse(&m.text).unwrap();
        assert_eq!(s.id, "ses_one");
        assert_eq!(s.cwd.as_deref(), Some("/repo/one"));
        let c = s.counts();
        assert_eq!((c.prompts, c.replies, c.dropped), (1, 1, 0));
    }

    /// §5: the exact directory match and the worktree fallback merge and deduplicate; a
    /// session in the global project is there too.
    #[test]
    fn sessions_for_matches_directory_and_falls_back_to_worktree() {
        let (_d, p) = fixture_db();
        let con = open(&p).unwrap();
        let got = list_for_repo(&con, "/repo/one").unwrap();
        let ids: Vec<&str> = got.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["ses_one", "ses_sub", "ses_global"],
            "ses_sub comes from the worktree fallback, ses_global from directory"
        );
        // Another repo's sessions do not come along.
        let ids: Vec<String> = list_for_repo(&con, "/repo/two")
            .unwrap()
            .into_iter()
            .map(|l| l.id)
            .collect();
        assert_eq!(ids, vec!["ses_two"]);
    }

    #[test]
    fn missing_session_materializes_to_none_not_garbage() {
        let (_d, p) = fixture_db();
        let con = open(&p).unwrap();
        assert!(materialize(&con, "ses_nope").is_none());
    }

    /// A changed schema means wholly unavailable, never guessed (the codex_index rule).
    #[test]
    fn schema_drift_means_gone_not_guessed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("opencode.db");
        Connection::open(&p)
            .unwrap()
            .execute_batch("CREATE TABLE session (id TEXT);")
            .unwrap();
        let con = open(&p).unwrap();
        assert!(!schema_ok(&con));
        assert_eq!(
            unreadable(&con).as_deref(),
            Some(
                "this OpenCode version stores sessions in a format agit doesn't read yet (schema: tables session)"
            )
        );
    }

    /// The fixture database plus the `session_message` table and a session driven through the
    /// v2 API (§1.1), its rows in the shapes OpenCode 1.19.5 writes. Two rows share a
    /// millisecond and are inserted against `seq` order, so only ordering by `seq` reads them
    /// back in conversation order.
    fn projected_fixture_db() -> (tempfile::TempDir, PathBuf) {
        let (d, p) = fixture_db();
        Connection::open(&p)
            .unwrap()
            .execute_batch(
                r#"CREATE TABLE session_message (
                     id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL,
                     seq INTEGER NOT NULL, time_created INTEGER NOT NULL,
                     time_updated INTEGER NOT NULL, data TEXT NOT NULL);
                   INSERT INTO session VALUES ('ses_v2', 'proj1', NULL, '/repo/one', 500, 590, '1.19.5');
                   INSERT INTO session_message VALUES
                     ('msg_v4', 'ses_v2', 'assistant', 9, 530, 539, '{"time":{"created":530,"completed":538},"agent":"build","model":{"id":"m1","providerID":"p1"},"content":[{"type":"text","id":"text-0","text":"Done."}],"finish":"stop","cost":0,"tokens":{"input":10,"output":5,"reasoning":0,"cache":{"read":0,"write":0}}}'),
                     ('msg_v1', 'ses_v2', 'user', 2, 510, 510, '{"time":{"created":510},"text":"please write a file"}'),
                     ('msg_v3', 'ses_v2', 'model-switched', 4, 520, 520, '{"time":{"created":520},"model":{"id":"m1","providerID":"p1"}}'),
                     ('msg_v2', 'ses_v2', 'assistant', 3, 520, 529, '{"time":{"created":520,"completed":528},"agent":"build","model":{"id":"m1","providerID":"p1"},"content":[{"type":"reasoning","id":"r-0","text":"thinking"},{"type":"tool","id":"call_1","name":"write","state":{"status":"completed","input":{"path":"hello.txt","content":"hi\n"},"content":[{"type":"text","text":"Created file successfully: hello.txt"}],"structured":{}},"time":{"created":521,"ran":522,"completed":523}}],"finish":"tool-calls","cost":0,"tokens":{"input":10,"output":5,"reasoning":0,"cache":{"read":0,"write":0}}}'),
                     ('msg_v5', 'ses_v2', 'user', 14, 540, 540, '{"time":{"created":540},"text":"thanks"}'),
                     ('msg_v6', 'ses_v2', 'compaction', 16, 550, 550, '{"time":{"created":550},"reason":"auto","summary":"Summary: wrote the file.","recent":"kept tail"}'),
                     ('msg_v7', 'ses_v2', 'user', 17, 560, 560, '{"time":{"created":560},"text":"","files":[{"uri":"data:image/png;base64,AAAA","mime":"image/png","name":"shot.png"}]}');"#,
            )
            .unwrap();
        (d, p)
    }

    /// One database holds classic and v2 sessions (§1.1): each is read from its own layout, the
    /// v2 conversation comes out in `seq` order as prompts, replies and the file edit, and the
    /// read-only snapshot used by lineage and status yields the same bytes as the cache. A
    /// reader of one layout would return the other session's conversation empty.
    #[test]
    fn classic_and_projected_sessions_are_read_from_one_database() {
        let (_d, p) = projected_fixture_db();
        let con = open(&p).unwrap();
        assert!(
            !Layout::detect(&con)
                .unwrap()
                .route(&con, "ses_one")
                .unwrap()
                .projected
        );
        assert!(
            Layout::detect(&con)
                .unwrap()
                .route(&con, "ses_v2")
                .unwrap()
                .projected
        );
        let classic = materialize(&con, "ses_one").unwrap().text;
        assert!(!classic.contains(PROJECTED));
        assert_eq!(OpenCode.parse(&classic).unwrap().counts().prompts, 1);

        let text = materialize(&con, "ses_v2").unwrap().text;
        assert_eq!(
            text.as_bytes(),
            native_snapshot::materialize(
                &con,
                "ses_v2",
                crate::adapter::native_snapshot::Limits::default()
            )
            .unwrap()
        );
        let session = OpenCode.parse(&text).unwrap();
        assert_eq!(session.id, "ses_v2");
        let flow: Vec<(EventKind, Option<&str>)> = session
            .events
            .iter()
            .map(|e| (e.kind, e.text.as_deref()))
            .collect();
        assert_eq!(
            flow,
            vec![
                (EventKind::UserPrompt, Some("please write a file")),
                (EventKind::Other, None),
                (EventKind::FileEdit, Some("write")),
                (EventKind::Other, None),
                (EventKind::AssistantReply, Some("Done.")),
                (EventKind::UserPrompt, Some("thanks")),
                (EventKind::CompactSummary, Some("Summary: wrote the file.")),
                (EventKind::Other, Some("shot.png")),
            ]
        );
        let edit = session
            .events
            .iter()
            .position(|e| e.kind == EventKind::FileEdit)
            .unwrap();
        assert_eq!(session.events[edit].paths, vec!["hello.txt"]);
        let details = OpenCode.tool_details(&text, &session, true);
        let detail = details.get(edit).unwrap();
        assert_eq!(detail.input.as_ref().unwrap()["path"], "hello.txt");
        assert_eq!(
            detail.output.as_deref(),
            Some("Created file successfully: hello.txt")
        );
    }

    fn v2_fixture_db() -> (tempfile::TempDir, PathBuf) {
        let (dir, path) = projected_fixture_db();
        let db = Connection::open(&path).unwrap();
        db.execute_batch(r#"
            CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY, project_id TEXT NOT NULL, parent_id TEXT,
                directory TEXT NOT NULL, time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL, version TEXT NOT NULL, permission TEXT);
            INSERT INTO session_v2 SELECT *, NULL FROM session WHERE id='ses_v2';
            DELETE FROM session WHERE id='ses_v2';
            INSERT INTO session_v2 VALUES('ses_one','proj2',NULL,'/repo/two',100,900,'2.2.1','[]');
            INSERT INTO session_message VALUES
                ('msg_migrated','ses_one','user',1,110,110,'{"text":"V2 authority","time":{"created":110}}');
            UPDATE session_message SET time_created=900 WHERE id='msg_v1';
            CREATE TABLE session_part (
                message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
                type TEXT NOT NULL, data TEXT NOT NULL, PRIMARY KEY(message_id,ordinal),
                FOREIGN KEY(message_id) REFERENCES session_message(id),
                FOREIGN KEY(session_id) REFERENCES session_v2(id));
            INSERT INTO session_part VALUES
                ('msg_v4','ses_v2',9,'text','{"type":"text","text":"Second split."}'),
                ('msg_v4','ses_v2',2,'text','{"type":"text","text":"First split."}');
        "#).unwrap();
        (dir, path)
    }

    pub(super) fn media_fixture_db() -> (tempfile::TempDir, PathBuf) {
        use sha2::{Digest, Sha256};
        let (dir, path) = v2_fixture_db();
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE blob(hash TEXT PRIMARY KEY, bytes INTEGER, data BLOB);
            DELETE FROM session_message WHERE session_id='ses_v2' AND id NOT IN ('msg_v1','msg_v4');").unwrap();
        let raw = b"probe";
        let hash = hex::encode(Sha256::digest(raw));
        db.execute(
            "INSERT INTO blob VALUES (?1, ?2, ?3)",
            rusqlite::params![hash, raw.len(), raw.as_slice()],
        )
        .unwrap();
        let uri = format!("media:{hash}");
        let mut user: serde_json::Value = serde_json::from_str(
            &db.query_row(
                "SELECT data FROM session_message WHERE id='msg_v1'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        )
        .unwrap();
        user["files"] = serde_json::json!([{"uri":uri,"mime":"text/plain","name":"probe.txt","source":{"type":"inline"}}]);
        db.execute(
            "UPDATE session_message SET data=?1 WHERE id='msg_v1'",
            [user.to_string()],
        )
        .unwrap();
        let tool = serde_json::json!({"type":"tool","id":"call_media","name":"read","time":{"created":530,"completed":538},"state":{"status":"completed","input":{},"content":[{"type":"file","uri":uri,"mime":"text/plain","name":"result.txt"}]}});
        db.execute(
            "INSERT INTO session_part VALUES ('msg_v4','ses_v2',10,'tool',?1)",
            [tool.to_string()],
        )
        .unwrap();
        let mut assistant: serde_json::Value = serde_json::from_str(
            &db.query_row(
                "SELECT data FROM session_message WHERE id='msg_v4'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
        )
        .unwrap();
        let mut inline = tool;
        inline["id"] = "call_inline".into();
        assistant["content"].as_array_mut().unwrap().push(inline);
        db.execute(
            "UPDATE session_message SET data=?1 WHERE id='msg_v4'",
            [assistant.to_string()],
        )
        .unwrap();
        (dir, path)
    }

    /// A portable snapshot carries referenced bytes from user files and inline or split tool results.
    /// Missing, corrupt or over-budget media cannot turn into an apparently complete archive.
    #[test]
    fn media_snapshots_are_self_contained_or_unavailable() {
        use super::super::native_snapshot::{Limits, Unavailable};
        let (_dir, path) = media_fixture_db();
        let db = Connection::open(&path).unwrap();
        let source = native_snapshot::lookup(&path, "ses_v2", Limits::default()).unwrap();
        let snapshot = native_snapshot::read(&source, Limits::default()).unwrap();
        let text = String::from_utf8(snapshot.bytes.clone()).unwrap();
        assert!(!text.contains("media:"));
        assert_eq!(text.matches("data:text/plain;base64,cHJvYmU=").count(), 2);
        assert_eq!(materialize(&db, "ses_v2").unwrap().text, text);
        let payload: serde_json::Value = serde_json::from_str(
            &transfer::payload(&text, "ses_copy", Path::new("/copy")).unwrap(),
        )
        .unwrap();
        let user = payload["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["type"] == "user")
            .unwrap();
        assert_eq!(user["files"][0]["data"], "cHJvYmU=");
        assert!(user["files"][0].get("uri").is_none());
        let published = text
            .lines()
            .filter_map(|line| {
                let record: serde_json::Value = serde_json::from_str(line).unwrap();
                crate::domain::publication_records::published("opencode", &record)
            })
            .map(|record| record.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!published.contains("cHJvYmU="));
        assert_eq!(
            published
                .matches("[Attachment omitted: unsupported file type]")
                .count(),
            2
        );
        #[cfg(feature = "cli")]
        assert_eq!(
            status_snapshot::query(
                std::fs::read(&path).unwrap(),
                "ses_v2",
                Limits::default(),
                std::time::Instant::now() + std::time::Duration::from_secs(5)
            )
            .unwrap(),
            snapshot.bytes
        );
        assert_eq!(
            native_snapshot::materialize(
                &db,
                "ses_v2",
                Limits {
                    bytes: snapshot.bytes.len() - 1,
                    ..Limits::default()
                }
            ),
            Err(Unavailable::BudgetExceeded)
        );
        db.execute("UPDATE blob SET data=x'0001020304'", [])
            .unwrap();
        assert_eq!(
            native_snapshot::read(&source, Limits::default()).unwrap_err(),
            Unavailable::Database
        );
        db.execute("UPDATE blob SET data=?1", [b"probe".as_slice()])
            .unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        let tx = db.unchecked_transaction().unwrap();
        assert_eq!(
            native_snapshot::materialize(&tx, "ses_v2", Limits::default()).unwrap(),
            snapshot.bytes
        );
        let writer = Connection::open(&path).unwrap();
        writer.execute("DELETE FROM blob", []).unwrap();
        assert_eq!(
            native_snapshot::materialize(&tx, "ses_v2", Limits::default()).unwrap(),
            snapshot.bytes
        );
        tx.commit().unwrap();
        assert!(materialize(&db, "ses_v2").is_none());
        assert_eq!(
            native_snapshot::read(&source, Limits::default()).unwrap_err(),
            Unavailable::Database
        );
    }

    /// Identity routing precedes filters and every reader uses the same ordered native content.
    #[test]
    fn v2_authority_routes_listing_snapshots_parts_and_permissions_together() {
        use super::super::native_snapshot::{Limits, Unavailable};
        let (dir, path) = v2_fixture_db();
        let db = open(&path).unwrap();
        let all = list_all(&db).unwrap();
        assert_eq!(all.iter().filter(|row| row.id == "ses_one").count(), 1);
        assert!(
            list_for_repo(&db, "/repo/one")
                .unwrap()
                .iter()
                .all(|row| row.id != "ses_one")
        );
        assert!(
            list_for_repo(&db, "/repo/two")
                .unwrap()
                .iter()
                .any(|row| row.id == "ses_one")
        );
        assert!(
            materialize(&db, "ses_one")
                .unwrap()
                .text
                .contains("V2 authority")
        );
        assert!(
            !materialize(&db, "ses_one")
                .unwrap()
                .text
                .contains("question")
        );
        let materialized = materialize(&db, "ses_v2").unwrap();
        let source = native_snapshot::lookup(&path, "ses_v2", Limits::default()).unwrap();
        let native = native_snapshot::read(&source, Limits::default()).unwrap();
        assert_eq!(materialized.text.as_bytes(), native.bytes);
        assert_eq!(
            native_snapshot::materialize(
                &db,
                "ses_v2",
                Limits {
                    records: native.records,
                    ..Limits::default()
                }
            ),
            Err(Unavailable::BudgetExceeded)
        );
        let ir = OpenCode.parse(&materialized.text).unwrap();
        assert_eq!(
            ir.events.first().unwrap().text.as_deref(),
            Some("please write a file")
        );
        let replies: Vec<_> = ir
            .events
            .iter()
            .filter(|e| e.kind == EventKind::AssistantReply)
            .map(|e| e.text.as_deref().unwrap())
            .collect();
        assert_eq!(replies, ["First split.", "Second split.", "Done."]);
        #[cfg(feature = "cli")]
        assert_eq!(
            status_snapshot::query(
                std::fs::read(&path).unwrap(),
                "ses_v2",
                Limits::default(),
                std::time::Instant::now() + std::time::Duration::from_secs(5)
            )
            .unwrap(),
            native.bytes
        );
        drop(db);
        let db = Connection::open(&path).unwrap();
        db.execute(
            "UPDATE session_message SET seq=-1 WHERE id='msg_migrated'",
            [],
        )
        .unwrap();
        assert!(materialize(&db, "ses_one").is_none());
        db.execute(
            "UPDATE session_message SET seq=1 WHERE id='msg_migrated'",
            [],
        )
        .unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        db.execute(
            "UPDATE session_v2 SET directory=?1 WHERE id='ses_one'",
            [cwd.to_str().unwrap()],
        )
        .unwrap();
        validate_rc_session(&path, "ses_one", &cwd).unwrap();
        db.execute("UPDATE session_v2 SET permission='[{\"action\":\"shell\",\"effect\":\"allow\"}]' WHERE id='ses_one'", []).unwrap();
        assert!(validate_rc_session(&path, "ses_one", &cwd).is_err());
        db.execute(
            "UPDATE session_part SET session_id='ses_one' WHERE ordinal=2",
            [],
        )
        .unwrap();
        assert_eq!(
            native_snapshot::materialize(&db, "ses_v2", Limits::default()),
            Err(Unavailable::Database)
        );
        db.execute(
            "UPDATE session_part SET session_id='ses_v2' WHERE ordinal=2",
            [],
        )
        .unwrap();
        db.execute_batch("DROP TABLE message; DROP TABLE part; DROP TABLE session;")
            .unwrap();
        assert_eq!(list_all(&db).unwrap().len(), 2);
        assert!(materialize(&db, "ses_v2").is_some());
        db.execute_batch("ALTER TABLE session_message RENAME COLUMN seq TO unknown_order;")
            .unwrap();
        assert!(list_all(&db).is_err());
        assert_eq!(
            native_snapshot::lookup(&path, "ses_one", Limits::default()).unwrap_err(),
            Unavailable::Database
        );
    }

    /// Installing a v2 session writes classic messages and parts, the only shape
    /// `opencode import` accepts: a user message borrows the session's model, an assistant
    /// points at its prompt, a tool call keeps its input and output, an attachment stays a file
    /// part, a compaction becomes the boundary and summary pair OpenCode cuts history at, and
    /// bookkeeping rows are left out. New ids ascend in conversation order, the order OpenCode
    /// reads rows of one millisecond and parts of one message in. Passing the rows through
    /// unchanged would install an empty conversation.
    #[test]
    fn projected_session_installs_as_classic_messages() {
        let (_d, p) = projected_fixture_db();
        let text = materialize(&open(&p).unwrap(), "ses_v2").unwrap().text;
        let v = canonical_to_export(&text, "ses_new", Path::new("/target")).unwrap();
        assert_eq!(v["info"]["title"], "please write a file");
        let messages = v["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .map(|m| m["info"]["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            vec![
                "user",
                "assistant",
                "assistant",
                "user",
                "user",
                "assistant",
                "user"
            ]
        );
        let ids: Vec<&str> = messages
            .iter()
            .map(|m| m["info"]["id"].as_str().unwrap())
            .collect();
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "{ids:?}");
        let user = &messages[0]["info"];
        assert_eq!(user["model"]["providerID"], "p1");
        assert_eq!(user["model"]["modelID"], "m1");
        let tool_message = &messages[1];
        assert_eq!(tool_message["info"]["parentID"], user["id"]);
        assert_eq!(tool_message["info"]["modelID"], "m1");
        assert_eq!(tool_message["info"]["path"]["cwd"], "/target");
        let parts = tool_message["parts"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "reasoning");
        let tool = &parts[1];
        assert_eq!(tool["tool"], "write");
        assert_eq!(tool["messageID"], tool_message["info"]["id"]);
        assert_eq!(tool["state"]["status"], "completed");
        assert_eq!(tool["state"]["input"]["path"], "hello.txt");
        assert_eq!(
            tool["state"]["output"],
            "Created file successfully: hello.txt"
        );
        assert!(tool["state"]["metadata"].is_object());
        assert!(parts[0]["id"].as_str().unwrap() < tool["id"].as_str().unwrap());

        let (boundary, summary) = (&messages[4], &messages[5]);
        assert_eq!(boundary["parts"][0]["type"], "compaction");
        assert_eq!(boundary["parts"][0]["auto"], true);
        assert_eq!(summary["info"]["parentID"], boundary["info"]["id"]);
        assert_eq!(summary["info"]["summary"], true);
        assert_eq!(summary["info"]["mode"], "compaction");
        assert_eq!(summary["info"]["finish"], "stop");
        let texts: Vec<&str> = summary["parts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, vec!["Summary: wrote the file.\n\nkept tail"]);

        let attachment = &messages[6]["parts"];
        assert_eq!(attachment.as_array().unwrap().len(), 1);
        assert_eq!(attachment[0]["type"], "file");
        assert_eq!(attachment[0]["url"], "data:image/png;base64,AAAA");
        assert_eq!(attachment[0]["mime"], "image/png");
        assert_eq!(attachment[0]["filename"], "shot.png");
        assert!(!serde_json::to_string(&v).unwrap().contains("msg_v"));
    }

    // ── id reminting and install preparation ──

    /// The same-family lossless path: all three id layers are replaced, internal references are
    /// rewritten with them, and the structure is preserved.
    #[test]
    fn remint_changes_every_id_and_preserves_the_structure() {
        let canon = realistic();
        let v = canonical_to_export(&canon, "ses_new999", Path::new("/repo")).unwrap();
        let text = serde_json::to_string_pretty(&v).unwrap();

        assert_eq!(v["info"]["id"], "ses_new999");
        // Every row id in all three layers changes (a call id inside a part, such as call_x1,
        // is not a row reference and stays as it is).
        for old in ["ses_aaa111", "msg_u1", "msg_a1", "prt_u1", "prt_a1"] {
            assert!(!text.contains(old), "old id {old} is still present: {text}");
        }
        // The parentID chain points at the new first message; internal references are
        // rewritten with it.
        let msgs = v["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "the structure is preserved: two messages");
        let u1 = msgs[0]["info"]["id"].as_str().unwrap();
        assert!(u1.starts_with("msg_") && u1 != "msg_u1");
        assert_eq!(msgs[1]["info"]["parentID"].as_str().unwrap(), u1);
        // Parts hang on their host, with brand new ids.
        let parts = msgs[1]["parts"].as_array().unwrap();
        assert_eq!(
            parts.len(),
            7,
            "reasoning/tool×2/patch/step×2/text are all present"
        );
        for pv in parts {
            let pid = pv["id"].as_str().unwrap();
            assert!(pid.starts_with("prt_"), "{pid}");
            assert_eq!(pv["sessionID"], "ses_new999");
        }
        // Content is unchanged: reasoning text, the synthetic flag and patch all pass through.
        let text_part = parts
            .iter()
            .find(|p| p["type"] == "text")
            .expect("the assistant's text part must be present");
        assert_eq!(text_part["text"], "fixed it.");
        assert_eq!(text_part["messageID"], msgs[1]["info"]["id"]);
    }

    /// tail_start_id in a compaction boundary is an internal reference and is reminted with
    /// the rest (§8.2).
    #[test]
    fn remint_rewrites_compaction_tail_references() {
        let mut lines = vec![META.to_string()];
        lines.push(msg(
            "msg_s1",
            2000,
            r#"{"role":"assistant","time":{"created":2000}}"#,
        ));
        lines.push(msg(
            "msg_c1",
            3000,
            r#"{"role":"user","time":{"created":3000}}"#,
        ));
        lines.push(part(
            "prt_c1",
            "msg_c1",
            3001,
            r#"{"type":"compaction","auto":true,"overflow":false,"tail_start_id":"msg_s1"}"#,
        ));
        let canon = lines.join("\n") + "\n";
        let v = canonical_to_export(&canon, "ses_new888", Path::new("/repo")).unwrap();
        let tail = v["messages"][1]["parts"][0]["tail_start_id"]
            .as_str()
            .unwrap();
        assert_eq!(
            tail,
            v["messages"][0]["info"]["id"].as_str().unwrap(),
            "tail_start_id must point at a reminted id that exists"
        );
    }

    /// The discrimination: canonical → remint everything; export JSON → unchanged (rendering
    /// has already minted, and minting again points the resume command at an id that is not in
    /// the database).
    #[test]
    fn import_payload_remints_canonical_but_passes_rendered_export_through() {
        let canon = realistic();
        let a = import_payload(&canon, "ses_k1", Path::new("/repo")).unwrap();
        assert!(a.contains("ses_k1"));
        assert!(!a.contains("ses_aaa111"));

        let ir = OpenCode.parse(&canon).unwrap();
        let rendered = OpenCode.render(&ir, "ses_k2", Path::new("/repo")).unwrap();
        let b = import_payload(&rendered, "ses_k2", Path::new("/repo")).unwrap();
        assert!(b.contains("ses_k2"));
        // Neither canonical nor export → the error comes before anything reaches disk.
        assert!(import_payload("{\"hello\":1}", "ses_x", Path::new("/r")).is_err());
    }

    /// id shape and validation: the `ses_` prefix plus a time prefix, all strings; two mints
    /// are never equal.
    #[test]
    fn minted_ids_are_time_ordered_strings() {
        let a = OpenCode.mint_id();
        let b = OpenCode.mint_id();
        assert_ne!(a, b);
        // ses_ + 12 hex digits of the epoch millisecond + 14 random characters (the observed
        // shape ses_0323b657bffeakH0buzVroXSsV is exactly this structure, §9).
        assert!(a.starts_with("ses_") && a.len() == 30, "{a}");
        assert!(
            a[4..].chars().all(|c| c.is_ascii_alphanumeric()),
            "only alphanumerics, no shell metacharacters: {a}"
        );
    }

    /// The rendered output satisfies the import required-field surface pinned by observation
    /// (info's required keys, a message's model key).
    /// When enrich supplies the details, the tool part carries the real input and real output.
    #[test]
    fn render_with_details_fills_tool_state() {
        use super::super::{Event, EventKind, Session, ToolDetail, ToolDetails};
        let s = Session {
            id: "s".into(),
            runtime: "claude-code".into(),
            cwd: None,
            events: vec![Event {
                kind: EventKind::ToolUse,
                text: Some("Bash".into()),
                timestamp: None,
                paths: vec![],
                tool: Some("Bash".into()),
                line: None,
            }],
        };
        let mut details = ToolDetails::default();
        details.insert(
            0,
            ToolDetail {
                input: Some(serde_json::json!({"command": "ls"})),
                output: Some("total 0".into()),
                error: false,
            },
        );
        let out = OpenCode
            .render_with(&s, "ses_x", Path::new("/r"), &details)
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let part = &v["messages"][0]["parts"][0];
        assert_eq!(part["type"], "tool");
        assert_eq!(part["state"]["input"]["command"], "ls");
        assert_eq!(part["state"]["output"], "total 0");
        let mut patch = s.events[0].clone();
        patch.tool = Some("apply_patch".into());
        let source = "*** Begin Patch\n*** End Patch";
        let part = tool_part(
            &patch,
            "ses_x",
            "msg_x",
            0,
            Some(&ToolDetail {
                input: Some(serde_json::json!(source)),
                output: Some("Done".into()),
                error: false,
            }),
        );
        assert_eq!(
            part["state"]["input"],
            serde_json::json!({ "patchText": source })
        );
    }

    /// Restoring imported history uses a runnable local model without attributing historical
    /// assistant replies to that model; same-family exports keep their original model choices.
    #[test]
    fn imported_restore_model_does_not_relabel_historical_assistants() {
        let session = Session {
            id: "source".into(),
            runtime: "claude-code".into(),
            cwd: Some("/source".into()),
            events: vec![
                Event::text(EventKind::UserPrompt, "hello", None),
                Event::text(EventKind::AssistantReply, "hi", None),
            ],
        };
        let mut payload =
            render_export(&session, "ses_t", Path::new("/target"), &Default::default()).unwrap();
        let model = serde_json::json!({"providerID":"local", "modelID":"available"});
        set_restore_model(&mut payload, &model);
        assert_eq!(payload["messages"][0]["info"]["model"], model);
        assert_eq!(payload["messages"][1]["info"]["providerID"], "agit");
        let note = &payload["messages"][0]["parts"][1];
        assert_eq!(note["synthetic"], true);
        assert!(note["text"].as_str().unwrap().contains("/source"));
        let mut native = serde_json::json!({"messages":[{"info":{"role":"user","model":{"providerID":"original","modelID":"original"}}}]});
        let original = native.clone();
        set_restore_model(&mut native, &model);
        assert_eq!(native, original);
    }

    /// Project configuration outranks recent sessions, and native defaults must not be
    /// replaced by the alphabetic model listing when recent state is absent.
    #[test]
    fn restore_model_obeys_project_configuration_and_native_defaults() {
        let catalog = serde_json::json!({
            "providers":[
                {"id":"opencode","models":{"aaa":{},"native":{}}},
                {"id":"local","models":{"preferred":{},"recent":{}}}
            ],
            "default":{"opencode":"native","local":"preferred"}
        });
        let config = serde_json::json!({"model":"local/preferred"});
        let recent = serde_json::json!({"recent":[{"providerID":"local","modelID":"recent"}]});
        let preferred = serde_json::json!({"providerID":"local","modelID":"preferred"});
        for history in [Some(&recent), None] {
            assert_eq!(
                select_restore_model(&config, &catalog, history).unwrap(),
                preferred
            );
        }
        assert_eq!(
            select_restore_model(&serde_json::json!({}), &catalog, Some(&recent)).unwrap(),
            recent["recent"][0]
        );
        assert_eq!(
            select_restore_model(&serde_json::json!({}), &catalog, None).unwrap(),
            serde_json::json!({"providerID":"opencode","modelID":"native"})
        );
        assert_eq!(
            select_restore_model(
                &serde_json::json!({"provider":{"local":{}}}),
                &catalog,
                None
            )
            .unwrap(),
            preferred
        );
        let stale = serde_json::json!({"recent":[{"providerID":"missing","modelID":"missing"}]});
        assert_eq!(
            select_restore_model(&serde_json::json!({}), &catalog, Some(&stale)).unwrap(),
            serde_json::json!({"providerID":"opencode","modelID":"native"})
        );
        assert!(
            select_restore_model(
                &serde_json::json!({"model":"local/missing"}),
                &catalog,
                Some(&recent)
            )
            .is_err()
        );
    }

    /// A complete length-delimited response must finish while the server keeps its socket
    /// open; otherwise a successful configuration read turns into a startup timeout.
    #[test]
    fn model_configuration_response_does_not_wait_for_connection_close() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let (done, waiting) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut request = vec![];
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            assert!(
                String::from_utf8(request)
                    .unwrap()
                    .contains("Authorization: Basic probe")
            );
            let body = br#"{"model":"local/preferred"}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(body).unwrap();
            let _ = waiting.recv_timeout(std::time::Duration::from_secs(3));
        });
        let result = local_model_json(
            address,
            "/config",
            "probe",
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        done.send(()).unwrap();
        server.join().unwrap();
        assert_eq!(result.unwrap()["model"], "local/preferred");
    }

    /// The installed runtime must expose merged project configuration and native defaults
    /// through the authenticated probe, and the probe must stop its server after reading.
    #[cfg(unix)]
    #[test]
    #[ignore = "requires OPENCODE_TEST_BINARY pointing to an installed CLI"]
    fn installed_restore_model_respects_project_choice_without_inference() {
        use std::os::unix::fs::PermissionsExt;
        let cli = std::env::var("OPENCODE_TEST_BINARY").expect("OPENCODE_TEST_BINARY");
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let wrapper = root.join("opencode-probe");
        let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let mut script = String::from("#!/bin/sh\n");
        for (key, folder) in [
            ("HOME", "home"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "cache"),
        ] {
            let path = root.join(folder);
            std::fs::create_dir_all(&path).unwrap();
            script.push_str(&format!("export {key}={}\n", quote(path.to_str().unwrap())));
        }
        script.push_str("unset OPENCODE_CONFIG OPENCODE_CONFIG_CONTENT OPENCODE_CONFIG_DIR OPENCODE_DB\nexport OPENCODE_DISABLE_MODELS_FETCH=true\n");
        script.push_str(&format!(
            "echo $$ > {}\n",
            quote(root.join("server.pid").to_str().unwrap())
        ));
        script.push_str(&format!("exec {} \"$@\"\n", quote(&cli)));
        std::fs::write(&wrapper, script).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            root.join("opencode.json"),
            r#"{"model":"opencode/big-pickle","plugin":[]}"#,
        )
        .unwrap();
        let (config, catalog) = local_model_configuration(&wrapper, &root).unwrap();
        let pid: libc::pid_t = std::fs::read_to_string(root.join("server.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        let recent = serde_json::json!({"recent":[{"providerID":"opencode","modelID":"other"}]});
        for history in [Some(&recent), None] {
            assert_eq!(
                select_restore_model(&config, &catalog, history).unwrap(),
                serde_json::json!({"providerID":"opencode","modelID":"big-pickle"})
            );
        }
        let native = select_restore_model(&serde_json::json!({}), &catalog, None).unwrap();
        let provider = catalog["providers"][0]["id"].as_str().unwrap();
        assert_eq!(native["modelID"], catalog["default"][provider]);
    }

    /// Native tool dispatch depends on exact names and argument keys; unknown tools must
    /// retain their source contract instead of being guessed into an unrelated tool.
    #[test]
    fn cross_runtime_tools_use_native_contracts_without_changing_unknown_tools() {
        for (source, target, input, expected) in [
            (
                "Write",
                "write",
                serde_json::json!({"file_path":"/old/a", "content":"hi"}),
                serde_json::json!({"filePath":"/old/a", "content":"hi"}),
            ),
            (
                "Edit",
                "edit",
                serde_json::json!({"file_path":"/old/a", "old_string":"a", "new_string":"b", "replace_all":true}),
                serde_json::json!({"filePath":"/old/a", "oldString":"a", "newString":"b", "replaceAll":true}),
            ),
            (
                "Read",
                "read",
                serde_json::json!({"file_path":"/old/a", "offset":1}),
                serde_json::json!({"filePath":"/old/a", "offset":1}),
            ),
            (
                "Bash",
                "bash",
                serde_json::json!({"command":"pwd"}),
                serde_json::json!({"command":"pwd"}),
            ),
            (
                "VendorWrite",
                "VendorWrite",
                serde_json::json!({"file_path":"/old/a"}),
                serde_json::json!({"file_path":"/old/a"}),
            ),
        ] {
            let mut event = Event::text(EventKind::ToolUse, source, None);
            event.tool = Some(source.into());
            let detail = super::super::ToolDetail {
                input: Some(input),
                output: Some("original output".into()),
                error: false,
            };
            let part = tool_part(&event, "ses_t", "msg_t", 0, Some(&detail));
            assert_eq!(part["tool"], target);
            assert_eq!(part["state"]["input"], expected);
            assert_eq!(part["state"]["output"], "original output");
        }
    }

    /// Imported messages preserve source order under OpenCode sorting and associate every
    /// assistant with its turn's user, including tools between the prompt and final reply.
    #[test]
    fn render_satisfies_the_imported_shape() {
        let mut s = Session {
            id: "src".into(),
            runtime: "claude-code".into(),
            cwd: None,
            events: vec![
                Event::text(EventKind::UserPrompt, "fix it", None),
                Event {
                    kind: EventKind::FileEdit,
                    text: Some("edit".into()),
                    timestamp: None,
                    paths: vec!["/repo/a.rs".into()],
                    tool: Some("edit".into()),
                    line: None,
                },
                Event::text(EventKind::AssistantReply, "done", None),
            ],
        };
        let mut next_turn = s.events.clone();
        for event in &mut next_turn {
            event.timestamp = Some("2026-11-24T00:00:00.000Z".into());
        }
        s.events.extend(next_turn);
        let out = OpenCode.render(&s, "ses_r1", Path::new("/repo")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let info = &v["info"];
        for k in ["id", "slug", "title", "directory", "time"] {
            assert!(
                info.get(k).is_some(),
                "info is missing the required key {k}"
            );
        }
        assert_eq!(info["id"], "ses_r1");
        assert!(
            info.get("parentID").is_none(),
            "with no parent the key is dropped, not set to null"
        );
        let msgs = v["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 6);
        assert!(
            msgs[0]["info"]["model"]["providerID"].is_string(),
            "a user message carries the model object"
        );
        assert!(
            msgs[1]["info"]["modelID"].is_string(),
            "an assistant message carries the flat modelID"
        );
        // FileEdit → a real tool part, with filePath in the input.
        let tp = &msgs[1]["parts"][0];
        assert_eq!(tp["type"], "tool");
        assert_eq!(tp["state"]["input"]["filePath"], "/repo/a.rs");
        assert!(
            tp["state"]["metadata"].is_object(),
            "the metadata key must be present"
        );
        for (prompt, replies) in [(0, 1..3), (3, 4..6)] {
            for reply in replies {
                assert_eq!(
                    msgs[reply]["info"]["parentID"], msgs[prompt]["info"]["id"],
                    "assistant must belong to the current user prompt"
                );
            }
        }
        let mut stored = msgs.clone();
        stored.sort_by(|a, b| {
            a["info"]["time"]["created"]
                .as_i64()
                .cmp(&b["info"]["time"]["created"].as_i64())
                .then_with(|| a["info"]["id"].as_str().cmp(&b["info"]["id"].as_str()))
        });
        assert_eq!(
            &stored, msgs,
            "OpenCode storage sorting must preserve conversation order"
        );
    }

    /// Other / TurnEnd are not replayed (as in the other two adapters).
    #[test]
    fn render_skips_other_and_turn_end() {
        let s = Session {
            id: "src".into(),
            runtime: "codex".into(),
            cwd: None,
            events: vec![
                Event::text(EventKind::UserPrompt, "ask", None),
                Event {
                    kind: EventKind::Other,
                    text: None,
                    timestamp: None,
                    paths: vec![],
                    tool: None,
                    line: None,
                },
                Event {
                    kind: EventKind::TurnEnd,
                    text: None,
                    timestamp: None,
                    paths: vec![],
                    tool: None,
                    line: None,
                },
            ],
        };
        let out = OpenCode.render(&s, "ses_r2", Path::new("/r")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["messages"].as_array().unwrap().len(), 1);
    }

    /// The whole install chain with the CLI replaced by a shim: the receipt is written (new
    /// identity, no old id), `import` is the command that runs, and a Resume command comes back;
    /// when the shim fails, the error carries stderr.
    #[cfg(unix)]
    #[test]
    fn install_writes_a_fresh_receipt_and_runs_import() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let shim = d.path().join("opencode-shim");
        std::fs::write(&shim, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$SHIM_LOG\"\n").unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();

        let receipts = d.path().join("receipts");
        let log = d.path().join("shim.log");
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let inst = install_via(
            &realistic(),
            "ses_inst1",
            &repo,
            &receipts,
            &shim,
            Some(&log),
        )
        .unwrap();

        assert_eq!(inst.path, receipts.join("ses_inst1.json"));
        let body = std::fs::read_to_string(&inst.path).unwrap();
        assert!(body.contains("ses_inst1"));
        assert!(
            !body.contains("ses_aaa111"),
            "the receipt must not carry the old identity"
        );
        let called = std::fs::read_to_string(&log).unwrap();
        assert!(
            called.starts_with("import\n"),
            "import must be the command that runs: {called}"
        );
        let Next::Resume(cmd) = &inst.next else {
            panic!("opencode's next step must be a Resume command");
        };
        assert!(cmd.contains("opencode --session ses_inst1"), "{cmd}");
        assert!(cmd.contains(&repo.display().to_string()), "{cmd}");

        // The failure path: stderr is surfaced and the receipt stays (idempotent, completable
        // by hand).
        let bad = d.path().join("bad-shim");
        std::fs::write(&bad, "#!/bin/sh\necho database is locked >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        let e = install_via(&realistic(), "ses_inst2", &repo, &receipts, &bad, None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("database is locked"), "{e}");
        assert!(
            e.contains("ses_inst2"),
            "the receipt the user can complete by hand must be named: {e}"
        );
    }
}
