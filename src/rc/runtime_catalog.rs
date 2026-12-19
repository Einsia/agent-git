//! A persistent discovery index is independent of browser attachment and native writers.

use super::policy::CanonicalRoots;
use super::runtime_context::{CatalogRow, RuntimeContext};
use super::runtime_sources::Registry;
use anyhow::{Context, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const SCAN_PAGE: usize = 100;
/// How soon a source is swept again after a sweep that found a change, and the longest it waits
/// once its sweeps keep finding none: each unchanged sweep doubles the wait up to this.
const SWEEP_AGAIN_MS: (i64, i64) = (2000, 30_000);
/// How soon a page that met Codex's lock on its index is tried again, and how many tries in a row
/// it gets before its source counts as unavailable. Codex holds that lock while it writes a
/// running conversation, so a lock is expected and passes; one that doesn't is shown.
const BUSY_RETRY_MS: i64 = 500;
const BUSY_TRIES: u32 = 5;
/// How soon a page that failed for any other reason is tried again.
const FAILED_RETRY_MS: i64 = 5000;
/// What this process knows of each source's sweeps, by catalog and source: the sweep in
/// progress, and how long the next one waits.
static SWEEPS: std::sync::Mutex<std::collections::BTreeMap<(PathBuf, String), SweepState>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

#[derive(Default)]
struct SweepState {
    sweep: Option<Sweep>,
    /// The wait after the last complete sweep; `0` before this process completed one.
    idle_ms: i64,
    /// How many tries in a row have failed since the last page that read.
    failures: u32,
}

/// One pass over a source's conversations, page by page: the conversations it has seen so far.
/// Only a pass this process saw from its first page knows every conversation the source still
/// has, so only such a pass removes the rest. A pass found half done (the daemon restarted during
/// it) completes without removing anything, and the next one starts from the first page.
struct Sweep {
    epoch: i64,
    seen: std::collections::HashSet<String>,
    whole: bool,
    /// Whether any page of this pass changed the catalog.
    changed: bool,
}
/// A catalog moved aside because it could not be opened is kept this long for inspection, then
/// removed the next time one is moved aside.
const UNREADABLE_RETENTION: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);
const UNREADABLE_PREFIX: &str = "runtime-catalog.unreadable-";
/// One rebuild per process: a disk that keeps damaging the catalog is reported, not looped on.
static REBUILT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Both how often restoration temporaries are swept and how old one must be to be removed.
const RESTORATION_SWEEP: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);
mod deltas;

/// A row no longer matches its runtime source; a rescan of that source replaces it.
#[derive(Debug, thiserror::Error)]
#[error("{0}; refresh the catalog")]
pub(crate) struct SourceChanged(pub(crate) &'static str);

/// This device's catalog database cannot be opened or prepared (a damaged file or companion file,
/// a file not private to this account, or a schema this build does not know) and this process
/// has already spent its one rebuild. Nothing in the catalog can be read until `agit rc` restarts.
#[derive(Debug, thiserror::Error)]
#[error("the runtime catalog cannot be opened")]
pub(crate) struct Unreadable;

/// A catalog another connection holds for a moment, or a disk that is full, is not damaged:
/// rebuilding it would discard a working index and fail the same way.
fn transient(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let sqlite = cause
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code)
            .is_some_and(|code| {
                matches!(
                    code,
                    rusqlite::ErrorCode::DatabaseBusy
                        | rusqlite::ErrorCode::DatabaseLocked
                        | rusqlite::ErrorCode::DiskFull
                )
            });
        let io = cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::StorageFull);
        sqlite || io
    })
}

/// Removes catalogs moved aside longer ago than [`UNREADABLE_RETENTION`]. Removal is best effort:
/// a copy on a damaged disk may not come out, and it is tried again next time.
fn prune_unreadable(home: &std::path::Path, now: chrono::DateTime<chrono::Utc>) {
    let Ok(entries) = std::fs::read_dir(home) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(moved) = name
            .to_str()
            .and_then(|name| name.strip_prefix(UNREADABLE_PREFIX))
            .and_then(|stamp| {
                chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%S%.6fZ").ok()
            })
        else {
            continue;
        };
        let age = now.naive_utc() - moved;
        if age.to_std().is_ok_and(|age| age > UNREADABLE_RETENTION) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The conversation is gone from the source or the place the catalog points to.
#[derive(Debug, thiserror::Error)]
#[error("conversation is unavailable in its registered source or bound project")]
pub(crate) struct Unavailable;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListRequest {
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub resolve_session: Option<String>,
    #[serde(default)]
    pub after_revision: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

impl ListRequest {
    pub(crate) fn validate(&self) -> crate::Result<()> {
        ensure!(
            (1..=500).contains(&self.limit),
            "catalog page limit must be between 1 and 500"
        );
        ensure!(
            self.cursor.is_none() || self.resolve_session.is_none(),
            "catalog lookup cannot include a cursor"
        );
        ensure!(
            self.after_revision.is_none()
                || (self.cursor.is_none() && self.resolve_session.is_none()),
            "catalog changes cannot include a snapshot cursor or exact lookup"
        );
        for cursor in [&self.cursor, &self.resolve_session].into_iter().flatten() {
            ensure!(
                cursor.len() == 70
                    && cursor.starts_with("local-")
                    && cursor[6..].bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid catalog cursor"
            );
        }
        Ok(())
    }
}

fn default_limit() -> usize {
    100
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Coverage {
    pub source_id: String,
    pub source_generation: u64,
    pub status: String,
    /// Why an `unavailable` source is: `busy` while Codex keeps its index locked, `unsupported`
    /// for an index this build can't read, `source_invalid` for a home that is gone, replaced or
    /// another account's, and `unreadable` for anything else. A code about this device's copy of
    /// the runtime's records, never anything read from a conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The reason code for a sweep that failed with `error`.
fn failure_reason(error: &anyhow::Error) -> &'static str {
    if crate::adapter::codex_index::held(error) {
        "busy"
    } else if error
        .chain()
        .any(|cause| cause.is::<crate::adapter::codex_index::UnsupportedIndex>())
    {
        "unsupported"
    } else {
        "unreadable"
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Page {
    pub rows: Vec<CatalogRow>,
    pub next_cursor: Option<String>,
    pub revision: u64,
    pub coverage: Vec<Coverage>,
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery: Option<super::runtime_discovery::Report>,
    #[serde(default)]
    pub changes_cursor: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<deltas::Removed>,
    #[serde(default)]
    pub reset: bool,
    #[serde(default)]
    pub has_more: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettingsRequest {
    #[serde(default)]
    pub workspace_id: Option<String>,
    pub session_id: String,
    pub source_id: String,
    pub source_generation: u64,
    pub native_session_id: String,
    #[serde(default)]
    pub expected_cwd: Option<PathBuf>,
}

#[derive(Clone)]
pub(crate) struct Catalog {
    registry: Registry,
    database: PathBuf,
}

impl Catalog {
    pub fn open() -> crate::Result<Self> {
        Self::open_in(Registry::open()?, &super::state_home()?, &REBUILT)
    }

    /// The catalog holds only what discovery read from the runtimes' own records (sources, their
    /// sessions and the change log), so one that cannot be opened is moved aside, kept for
    /// inspection, and rebuilt by the next scan; nothing a person wrote lives in it. A transient
    /// failure leaves the catalog alone, and once this process has spent its rebuild, any later
    /// failure reports the catalog as unreadable instead of moving another one aside.
    fn open_in(
        registry: Registry,
        home: &std::path::Path,
        rebuilt: &std::sync::atomic::AtomicBool,
    ) -> crate::Result<Self> {
        let directory = home.join("runtime-catalog");
        let error = match Self::at(registry.clone(), directory.clone()) {
            Ok(catalog) => return Ok(catalog),
            Err(error) => error,
        };
        if transient(&error) {
            return Err(error);
        }
        if rebuilt.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Err(error.context(Unreadable));
        }
        let moved = chrono::Utc::now();
        let aside = home.join(format!(
            "{UNREADABLE_PREFIX}{}",
            moved.format("%Y%m%dT%H%M%S%.6fZ")
        ));
        if let Err(rename) = std::fs::rename(&directory, &aside) {
            return Err(error.context(rename).context(Unreadable));
        }
        eprintln!(
            "agitd: warning: the runtime catalog could not be opened ({error:#}); moved it aside to {} and rebuilding it from the runtimes' own records",
            aside.display()
        );
        prune_unreadable(home, moved);
        Self::at(registry, directory).map_err(|error| error.context(Unreadable))
    }

    fn at(registry: Registry, directory: PathBuf) -> crate::Result<Self> {
        crate::infra::config::create_state_dir(&directory)?;
        #[cfg(windows)]
        crate::infra::windows_security::private_directory(&directory)?;
        let database = directory.join("catalog.sqlite");
        let mut options = crate::infra::config::state_file_options();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let file = options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&database)?;
        ensure!(
            file.metadata()?.is_file(),
            "runtime catalog is not a regular file"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = file.metadata()?;
            ensure!(
                metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0,
                "runtime catalog must be private to this OS account"
            );
        }
        let catalog = Self { registry, database };
        let connection = catalog.connection()?;
        let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        ensure!(
            (0..=3).contains(&version),
            "unsupported runtime catalog schema"
        );
        if version == 0 {
            connection.execute_batch(
            "PRAGMA journal_mode=WAL;
             BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS metadata (id INTEGER PRIMARY KEY CHECK(id=1), revision INTEGER NOT NULL);
             INSERT OR IGNORE INTO metadata VALUES (1,0);
             CREATE TABLE IF NOT EXISTS sources (
                source_id TEXT PRIMARY KEY, generation INTEGER NOT NULL, scope TEXT NOT NULL,
                epoch INTEGER NOT NULL, cursor TEXT, status TEXT NOT NULL, due INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS sessions (
                session_ref TEXT PRIMARY KEY, source_id TEXT NOT NULL, cwd TEXT NOT NULL,
                epoch INTEGER NOT NULL, row TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS sessions_source ON sessions(source_id);
             CREATE INDEX IF NOT EXISTS sessions_cwd ON sessions(cwd);
             PRAGMA user_version=1;
             COMMIT;"
        )?;
        }
        if version < 2 {
            deltas::initialize(&connection)?;
        }
        if version < 3 {
            // Another process may be adding it at the same moment: the check is inside the lock.
            connection.execute_batch("BEGIN IMMEDIATE")?;
            let added = (|| {
                let current: i64 =
                    connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
                if current < 3 {
                    connection.execute_batch(
                        "ALTER TABLE sources ADD COLUMN reason TEXT; PRAGMA user_version=3;",
                    )?;
                }
                connection.execute_batch("COMMIT")
            })();
            if added.is_err() {
                let _ = connection.execute_batch("ROLLBACK");
            }
            added?;
        }
        Ok(catalog)
    }

    fn connection(&self) -> crate::Result<Connection> {
        let connection = Connection::open_with_flags(
            &self.database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        connection.busy_timeout(std::time::Duration::from_millis(100))?;
        Ok(connection)
    }

    /// A failed or interrupted sweep cannot delete rows that its remaining pages have not seen.
    pub fn reconcile(&self, roots: &CanonicalRoots) -> crate::Result<()> {
        self.reconcile_at(roots, chrono::Utc::now().timestamp_millis())
    }

    fn reconcile_at(&self, roots: &CanonicalRoots, now: i64) -> crate::Result<()> {
        self.registry.retire_missing_temporary()?;
        let enrolled = self.registry.list()?;
        let mut connection = self.connection()?;
        let scope = serde_json::to_string(&**roots)?;
        let transaction = connection.transaction()?;
        let known: Vec<String> = transaction
            .prepare("SELECT source_id FROM sources")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut changed = false;
        for id in known {
            if !enrolled
                .iter()
                .any(|source| source.enabled && source.source_id == id)
            {
                transaction.execute("DELETE FROM sessions WHERE source_id=?1", [&id])?;
                transaction.execute("DELETE FROM sources WHERE source_id=?1", [&id])?;
                changed = true;
            }
        }
        for source in enrolled.iter().filter(|source| source.enabled) {
            changed |= transaction.execute(
                "INSERT INTO sources(source_id,generation,scope,epoch,cursor,status,due) VALUES (?1,?2,?3,1,NULL,'scanning',0)
                 ON CONFLICT(source_id) DO UPDATE SET generation=excluded.generation,scope=excluded.scope,
                    epoch=sources.epoch+1,cursor=NULL,status='scanning',due=0
                 WHERE sources.generation!=excluded.generation OR sources.scope!=excluded.scope",
                params![source.source_id, source.generation, scope],
            )? > 0;
        }
        if changed {
            bump(&transaction)?;
        }
        deltas::prune(&transaction)?;
        transaction.commit()?;
        let next: Option<(String, u64, i64, Option<String>)> = connection.query_row(
            "SELECT source_id,generation,epoch,cursor FROM sources WHERE due<=?1 ORDER BY due,source_id LIMIT 1",
            [now], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).optional()?;
        let Some((source_id, generation, epoch, cursor)) = next else {
            return Ok(());
        };
        let page = (|| {
            let context = RuntimeContext::resolve(&self.registry, &source_id)?;
            ensure!(
                context.source.generation == generation,
                "runtime source changed during discovery"
            );
            let page = context.list_page(roots, cursor.as_deref(), SCAN_PAGE)?;
            context.validate()?;
            Ok::<_, anyhow::Error>(page)
        })();
        let transaction = connection.transaction()?;
        let mut sweeps = SWEEPS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = sweeps
            .entry((self.database.clone(), source_id.clone()))
            .or_default();
        match page {
            Ok(page) => {
                if cursor.is_none()
                    || state
                        .sweep
                        .as_ref()
                        .is_none_or(|sweep| sweep.epoch != epoch)
                {
                    state.sweep = Some(Sweep {
                        epoch,
                        seen: Default::default(),
                        whole: cursor.is_none(),
                        changed: false,
                    });
                }
                state.failures = 0;
                let sweep = state.sweep.as_mut().expect("a sweep was just started");
                let mut changed = false;
                for row in page.rows {
                    sweep.seen.insert(row.session_ref.clone());
                    let serialized = serde_json::to_string(&row)?;
                    let previous: Option<String> = transaction
                        .query_row(
                            "SELECT row FROM sessions WHERE session_ref=?1",
                            [&row.session_ref],
                            |r| r.get(0),
                        )
                        .optional()?;
                    // A conversation as it was is not written again: rewriting every row on every
                    // pass is most of what a daemon writes while nothing happens.
                    if previous.as_deref() == Some(&serialized) {
                        continue;
                    }
                    changed = true;
                    transaction.execute(
                        "INSERT INTO sessions VALUES (?1,?2,?3,?4,?5) ON CONFLICT(session_ref)
                         DO UPDATE SET cwd=excluded.cwd,epoch=excluded.epoch,row=excluded.row",
                        params![
                            row.session_ref,
                            source_id,
                            row.cwd.to_string_lossy(),
                            epoch,
                            serialized
                        ],
                    )?;
                }
                let complete = page.next_cursor.is_none();
                if complete && page.reliable && sweep.whole {
                    let held: Vec<String> = transaction
                        .prepare("SELECT session_ref FROM sessions WHERE source_id=?1")?
                        .query_map([&source_id], |r| r.get(0))?
                        .collect::<rusqlite::Result<_>>()?;
                    for gone in held.iter().filter(|held| !sweep.seen.contains(*held)) {
                        changed |= transaction
                            .execute("DELETE FROM sessions WHERE session_ref=?1", [gone])?
                            > 0;
                    }
                }
                let old_status: String = transaction.query_row(
                    "SELECT status FROM sources WHERE source_id=?1",
                    [&source_id],
                    |r| r.get(0),
                )?;
                // A source that is ready stays ready while it is swept again: what the catalog
                // holds for it is still complete, and flipping it to scanning and back would make
                // every idle sweep a change to report.
                let status = if !complete {
                    if old_status == "ready" {
                        "ready"
                    } else {
                        "scanning"
                    }
                } else if page.reliable {
                    "ready"
                } else {
                    "unavailable"
                };
                changed |= old_status != status;
                let sweep_changed = state.sweep.as_mut().is_some_and(|sweep| {
                    sweep.changed |= changed;
                    sweep.changed
                });
                let wait = if !complete {
                    1
                } else if sweep_changed || state.idle_ms == 0 {
                    SWEEP_AGAIN_MS.0
                } else {
                    (state.idle_ms * 2).min(SWEEP_AGAIN_MS.1)
                };
                if complete {
                    state.sweep = None;
                    state.idle_ms = wait;
                }
                transaction.execute(
                    "UPDATE sources SET cursor=?2,epoch=?3,status=?4,due=?5,reason=NULL WHERE source_id=?1",
                    params![
                        source_id,
                        page.next_cursor,
                        epoch + i64::from(complete),
                        status,
                        now + wait
                    ],
                )?;
                if changed {
                    bump(&transaction)?;
                }
            }
            Err(error) => {
                let reason = failure_reason(&error);
                state.failures += 1;
                // A sweep this process is in the middle of keeps its place and tries the same
                // page again: the pages it read stay read. Starting over instead would leave the
                // pages after a page that keeps failing out of reach.
                let resuming = cursor.is_some()
                    && state
                        .sweep
                        .as_ref()
                        .is_some_and(|sweep| sweep.epoch == epoch);
                let due = now
                    + if reason == "busy" {
                        BUSY_RETRY_MS
                    } else {
                        FAILED_RETRY_MS
                    };
                let mut changed = 0;
                if reason != "busy" || state.failures >= BUSY_TRIES {
                    changed = transaction.execute(
                        "UPDATE sources SET status='unavailable',reason=?2 WHERE source_id=?1
                         AND (status!='unavailable' OR reason IS NOT ?2)",
                        params![source_id, reason],
                    )?;
                }
                if resuming {
                    transaction.execute(
                        "UPDATE sources SET due=?2 WHERE source_id=?1",
                        params![source_id, due],
                    )?;
                } else {
                    state.sweep = None;
                    transaction.execute(
                        "UPDATE sources SET cursor=NULL,epoch=epoch+1,due=?2 WHERE source_id=?1",
                        params![source_id, due],
                    )?;
                }
                if changed > 0 {
                    bump(&transaction)?;
                }
            }
        }
        deltas::prune(&transaction)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn list(&self, roots: &CanonicalRoots, request: &ListRequest) -> crate::Result<Page> {
        request.validate()?;
        let sources = self.registry.list()?;
        let mut connection = self.connection()?;
        let transaction = connection.transaction()?;
        let revision =
            transaction.query_row("SELECT revision FROM metadata WHERE id=1", [], |r| r.get(0))?;
        let mut coverage = Vec::new();
        let mut valid = std::collections::HashSet::new();
        for source in sources.into_iter().filter(|source| source.enabled) {
            let recorded: Option<(String, Option<String>)> = transaction
                .query_row(
                    "SELECT status,reason FROM sources WHERE source_id=?1 AND generation=?2",
                    params![source.source_id, source.generation],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let identity_valid = source.validate().is_ok();
            let (status, reason) = if identity_valid {
                valid.insert((source.source_id.clone(), source.generation));
                recorded.unwrap_or_else(|| ("scanning".into(), None))
            } else {
                ("unavailable".to_owned(), Some("source_invalid".to_owned()))
            };
            coverage.push(Coverage {
                source_id: source.source_id,
                source_generation: source.generation,
                reason: reason.filter(|_| status == "unavailable"),
                status,
            });
        }
        let complete = coverage.iter().all(|source| source.status == "ready");
        if let Some(after) = &request.after_revision {
            let delta = deltas::read(&transaction, roots, &valid, after, request.limit)?;
            return Ok(Page {
                rows: delta.rows,
                next_cursor: None,
                revision,
                complete,
                coverage,
                discovery: self.registry.discovery()?,
                changes_cursor: delta.cursor,
                removed: delta.removed,
                reset: delta.reset,
                has_more: delta.more,
            });
        }
        let changes_cursor = deltas::snapshot(&transaction, roots, &valid)?;
        if roots.is_empty() {
            return Ok(Page {
                rows: vec![],
                next_cursor: None,
                revision,
                complete,
                coverage,
                discovery: self.registry.discovery()?,
                changes_cursor,
                removed: vec![],
                reset: false,
                has_more: false,
            });
        }
        let predicates = (0..roots.len())
            .map(|i| {
                format!(
                    "(cwd=?{} OR substr(cwd,1,length(?{})+1)=?{}||?2)",
                    i + 4,
                    i + 4,
                    i + 4
                )
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        let comparison = if request.resolve_session.is_some() {
            "="
        } else {
            ">"
        };
        let sql = format!(
            "SELECT row FROM sessions WHERE session_ref{comparison}?1 AND ({predicates}) ORDER BY session_ref LIMIT ?3"
        );
        let mut args = vec![
            rusqlite::types::Value::Text(
                request
                    .resolve_session
                    .as_ref()
                    .or(request.cursor.as_ref())
                    .cloned()
                    .unwrap_or_default(),
            ),
            rusqlite::types::Value::Text(std::path::MAIN_SEPARATOR.to_string()),
            rusqlite::types::Value::Integer((request.limit + 1) as i64),
        ];
        args.extend(
            roots
                .iter()
                .map(|root| rusqlite::types::Value::Text(root.to_string_lossy().into())),
        );
        let serialized: Vec<String> = transaction
            .prepare(&sql)?
            .query_map(rusqlite::params_from_iter(args), |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut rows = serialized
            .into_iter()
            .map(|row| serde_json::from_str::<CatalogRow>(&row))
            .collect::<serde_json::Result<Vec<_>>>()?;
        let more = rows.len() > request.limit;
        rows.truncate(request.limit);
        let next_cursor = more
            .then(|| rows.last().map(|row| row.session_ref.clone()))
            .flatten();
        rows.retain(|row| {
            valid.contains(&(row.source_id.clone(), row.source_generation))
                && super::policy::is_within(&row.cwd, roots)
        });
        if request.resolve_session.is_some() {
            for row in &rows {
                let context =
                    RuntimeContext::resolve(&self.registry, &row.source_id).context(Unavailable)?;
                if context.source.generation != row.source_generation
                    || context.source.session_ref(&row.native_session_id) != row.session_ref
                {
                    return Err(SourceChanged("conversation source changed").into());
                }
                let thread = context
                    .locate(&row.native_session_id, roots)
                    .context(Unavailable)?;
                if thread.cwd != row.cwd {
                    return Err(SourceChanged("conversation directory changed").into());
                }
                super::local_goal::validate_header(
                    &thread.transcript,
                    &row.native_session_id,
                    &thread.cwd,
                )?;
            }
        }
        Ok(Page {
            rows,
            next_cursor,
            revision,
            complete,
            coverage,
            discovery: self.registry.discovery()?,
            changes_cursor,
            removed: vec![],
            reset: false,
            has_more: false,
        })
    }

    pub(crate) fn lookup(&self, session_ref: &str) -> crate::Result<Option<CatalogRow>> {
        if session_ref.len() != 70 || !session_ref.starts_with("local-") {
            return Ok(None);
        }
        let serialized: Option<String> = self
            .connection()?
            .query_row(
                "SELECT row FROM sessions WHERE session_ref=?1",
                [session_ref],
                |row| row.get(0),
            )
            .optional()?;
        let Some(serialized) = serialized else {
            return Ok(None);
        };
        let row: CatalogRow = serde_json::from_str(&serialized)?;
        let source = self.registry.resolve(&row.source_id).context(Unavailable)?;
        if row.session_ref != session_ref
            || source.generation != row.source_generation
            || source.session_ref(&row.native_session_id) != session_ref
        {
            return Err(SourceChanged("cached conversation source changed").into());
        }
        Ok(Some(row))
    }

    /// Whether a sweep is still due for an enabled source, so a conversation missing from the
    /// catalog may yet appear. A source whose sweep failed does not count: its retained rows
    /// are all the catalog will have until it recovers.
    pub(crate) fn refreshing(&self) -> crate::Result<bool> {
        let connection = self.connection()?;
        for source in self
            .registry
            .list()?
            .into_iter()
            .filter(|source| source.enabled)
        {
            let status: Option<String> = connection
                .query_row(
                    "SELECT status FROM sources WHERE source_id=?1 AND generation=?2",
                    params![source.source_id, source.generation],
                    |row| row.get(0),
                )
                .optional()?;
            if status.as_deref().is_none_or(|status| status == "scanning") {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn settings(
        &self,
        roots: &CanonicalRoots,
        request: &SettingsRequest,
    ) -> crate::Result<serde_json::Value> {
        let context =
            RuntimeContext::resolve(&self.registry, &request.source_id).context(Unavailable)?;
        if context.source.generation != request.source_generation
            || context.source.session_ref(&request.native_session_id) != request.session_id
        {
            return Err(SourceChanged("conversation source identity changed").into());
        }
        let thread = context
            .locate(&request.native_session_id, roots)
            .context(Unavailable)?;
        if request
            .expected_cwd
            .as_ref()
            .is_some_and(|cwd| *cwd != thread.cwd)
        {
            return Err(
                SourceChanged("conversation moved outside its catalog authorization").into(),
            );
        }
        let settings = context.settings(&thread)?;
        context.validate()?;
        Ok(
            serde_json::json!({"session_id":request.session_id,"source_id":request.source_id,"source_generation":request.source_generation,"model":settings.model(),"permission_mode":settings.permission_mode}),
        )
    }
}

/// Each source's sweep status and why it is unavailable, as the daemon last recorded them, by
/// source id. The catalog is read as it is, never created or rebuilt: a listing must not touch it.
pub(crate) fn sweep_states()
-> crate::Result<std::collections::BTreeMap<String, (String, Option<String>)>> {
    let database = super::state_home()?
        .join("runtime-catalog")
        .join("catalog.sqlite");
    if !database.exists() {
        return Ok(Default::default());
    }
    let connection =
        Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(std::time::Duration::from_millis(100))?;
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let reason = if version >= 3 { "reason" } else { "NULL" };
    let states = connection
        .prepare(&format!("SELECT source_id,status,{reason} FROM sources"))?
        .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(states)
}

fn bump(connection: &Connection) -> rusqlite::Result<usize> {
    connection.execute("UPDATE metadata SET revision=revision+1 WHERE id=1", [])
}

pub(crate) struct Worker(tokio::task::JoinHandle<()>);

/// A catalog row that changed: what `session.list`'s filter reads of it. A removed row keeps only
/// its reference and folder.
#[derive(Clone)]
pub(crate) struct ChangedRow {
    pub session_ref: String,
    pub native_session_id: String,
    pub source: Option<crate::protocol::NativeSourceRef>,
    pub runtime: String,
    pub cwd: PathBuf,
    /// The row is in the catalog after this change; a removal has nothing else to say.
    pub present: bool,
}

/// The rows the worker last reported as present, by reference. A reset names the rows the
/// catalog holds now, and also these: a row that went while the journal didn't continue (the
/// catalog rebuilt without it, or its removal pruned) is still on a list read before, and a reader
/// allowed only that session hears of it through its own row and nothing else.
#[derive(Default)]
struct KnownRows(std::collections::HashMap<String, ChangedRow>);

impl KnownRows {
    fn starting_from(rows: Vec<ChangedRow>) -> Self {
        Self(
            rows.into_iter()
                .map(|row| (row.session_ref.clone(), row))
                .collect(),
        )
    }

    /// What to send for `changes`, and the rows known after them.
    fn report(&mut self, changes: CatalogChanges) -> CatalogChanges {
        match changes {
            CatalogChanges::Rows(rows) => {
                for row in &rows {
                    if row.present {
                        self.0.insert(row.session_ref.clone(), row.clone());
                    } else {
                        self.0.remove(&row.session_ref);
                    }
                }
                CatalogChanges::Rows(rows)
            }
            CatalogChanges::Reset(rows) => {
                let now = Self::starting_from(rows.clone());
                let gone = std::mem::replace(self, now)
                    .0
                    .into_values()
                    .filter(|row| !self.0.contains_key(&row.session_ref));
                CatalogChanges::Reset(rows.into_iter().chain(gone).collect())
            }
        }
    }
}

/// How far the worker has read the change journal: which journal, and how far into it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JournalPosition {
    instance: String,
    sequence: u64,
}

/// What one reconciliation round reports to the daemon.
pub(crate) enum CatalogChanges {
    /// Rows found, changed or removed since the last report.
    Rows(Vec<ChangedRow>),
    /// The journal no longer continues from where the last report left off: the catalog was
    /// rebuilt, or its journal was pruned past that point. Which rows changed is unknown, so every
    /// bound project counts as changed once, and so does every row the catalog holds now and
    /// every row known before that is gone ([`KnownRows`]): a reader allowed one session but not
    /// its project hears of that session only through its row. Reporting nothing would leave
    /// lists that no longer poll without the rows found meanwhile.
    Reset(Vec<ChangedRow>),
}

impl Catalog {
    /// Where the change journal is now, by the rule `deltas` uses for list cursors.
    fn journal_position(&self) -> crate::Result<JournalPosition> {
        let (instance, sequence): (String, i64) = self.connection()?.query_row(
            "SELECT instance,max(floor,coalesce((SELECT max(sequence) FROM changes),0)) FROM change_state WHERE id=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(JournalPosition {
            instance,
            sequence: sequence.max(0) as u64,
        })
    }

    /// One round of the worker: runs `reconcile` and reports what changed from `after`, or, on the
    /// first round, from where the journal stood before this round's reconciliation. Starting from
    /// the position after it would swallow the rows the first scan found, and a page that read
    /// its list before that scan finished would never hear of them: later scans finding the same
    /// rows record no change.
    fn reconcile_and_report(
        &self,
        after: Option<&JournalPosition>,
        reconcile: impl FnOnce(&Self) -> crate::Result<()>,
    ) -> crate::Result<(JournalPosition, Option<CatalogChanges>)> {
        let from = match after {
            Some(after) => after.clone(),
            None => self.journal_position()?,
        };
        reconcile(self)?;
        self.changes_after(&from)
    }

    /// What changed after `after`, and the position this report reaches. A journal that doesn't
    /// continue from `after` (another instance, pruned past it, or behind it) is a reset.
    fn changes_after(
        &self,
        after: &JournalPosition,
    ) -> crate::Result<(JournalPosition, Option<CatalogChanges>)> {
        let now = self.journal_position()?;
        let floor: i64 = self.connection()?.query_row(
            "SELECT floor FROM change_state WHERE id=1",
            [],
            |row| row.get(0),
        )?;
        if now.instance != after.instance
            || now.sequence < after.sequence
            || floor.max(0) as u64 > after.sequence
        {
            return Ok((now, Some(CatalogChanges::Reset(self.current_rows()?))));
        }
        let (through, rows) = self.changed_after(after.sequence)?;
        let position = JournalPosition {
            instance: now.instance,
            sequence: through.max(after.sequence),
        };
        Ok((
            position,
            (!rows.is_empty()).then_some(CatalogChanges::Rows(rows)),
        ))
    }

    /// The rows changed after journal sequence `after`, oldest first, and the sequence they reach.
    fn changed_after(&self, after: u64) -> crate::Result<(u64, Vec<ChangedRow>)> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT sequence,session_ref,cwd,row FROM changes WHERE sequence>?1 ORDER BY sequence",
        )?;
        let mut through = after;
        let mut rows = Vec::new();
        let mut found = statement.query([after as i64])?;
        while let Some(found) = found.next()? {
            let sequence: i64 = found.get(0)?;
            through = through.max(sequence.max(0) as u64);
            rows.push(changed_row(found.get(1)?, found.get(2)?, found.get(3)?));
        }
        Ok((through, rows))
    }

    /// Every row the catalog holds now.
    fn current_rows(&self) -> crate::Result<Vec<ChangedRow>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare("SELECT session_ref,cwd,row FROM sessions")?;
        let mut rows = Vec::new();
        let mut found = statement.query([])?;
        while let Some(found) = found.next()? {
            rows.push(changed_row(found.get(0)?, found.get(1)?, found.get(2)?));
        }
        Ok(rows)
    }
}

/// A stored catalog row as `session.list`'s filter reads it; a removed row has no stored row and
/// keeps only its reference and folder.
fn changed_row(session_ref: String, cwd: String, row: Option<String>) -> ChangedRow {
    let present = row.is_some();
    let row = row.and_then(|row| serde_json::from_str::<serde_json::Value>(&row).ok());
    let field = |name: &str| {
        row.as_ref()
            .and_then(|row| row[name].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let source = row.as_ref().and_then(|row| {
        Some(crate::protocol::NativeSourceRef {
            source_id: row["source_id"].as_str()?.into(),
            generation: row["source_generation"].as_u64()?,
        })
    });
    ChangedRow {
        native_session_id: field("native_session_id"),
        runtime: field("runtime"),
        source,
        session_ref,
        cwd: PathBuf::from(cwd),
        present,
    }
}

impl Worker {
    /// Runs discovery and reconciliation. Each round's changed rows go to `changes`, from the
    /// journal position the worker starts at, so a restart doesn't report the catalog's history.
    pub fn start(changes: Option<tokio::sync::mpsc::UnboundedSender<CatalogChanges>>) -> Self {
        Self(tokio::spawn(async move {
            let mut seen: Option<JournalPosition> = None;
            let mut known = KnownRows::default();
            let mut next_discovery = tokio::time::Instant::now();
            let mut next_sweep = tokio::time::Instant::now();
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(250));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let discover = tokio::time::Instant::now() >= next_discovery;
                if discover {
                    next_discovery =
                        tokio::time::Instant::now() + std::time::Duration::from_secs(15);
                }
                let sweep = tokio::time::Instant::now() >= next_sweep;
                if sweep {
                    next_sweep = tokio::time::Instant::now() + RESTORATION_SWEEP;
                }
                let after = seen.clone();
                let reported = tokio::task::spawn_blocking(
                    move || -> crate::Result<(
                        JournalPosition,
                        Option<CatalogChanges>,
                        Option<Vec<ChangedRow>>,
                    )> {
                        let catalog = Catalog::open()?;
                        catalog.registry.enroll_default()?;
                        if sweep {
                            for source in catalog.registry.list()? {
                                if source.enabled && source.runtime == "codex" {
                                    crate::adapter::codex_rollout::sweep_restorations(
                                        &source.home,
                                        RESTORATION_SWEEP,
                                    );
                                }
                            }
                        }
                        let mirror = super::mirror::Mirror::load();
                        let roots = CanonicalRoots::from_verified(
                            mirror
                                .workspaces
                                .keys()
                                .flat_map(|id| mirror.roots(id).to_vec())
                                .collect(),
                        );
                        if discover {
                            let report =
                                super::runtime_discovery::discover(&catalog.registry, &roots)?;
                            catalog.registry.record_discovery(report)?;
                        }
                        // The first round reports from before its own scan; the rows there then
                        // are what later rounds' changes apply to.
                        let baseline = after.is_none().then(|| catalog.current_rows()).transpose()?;
                        let (position, reported) = catalog
                            .reconcile_and_report(after.as_ref(), |catalog| {
                                catalog.reconcile(&roots)
                            })?;
                        Ok((position, reported, baseline))
                    },
                )
                .await;
                if let Ok(Ok((position, reported, baseline))) = reported {
                    seen = Some(position);
                    if let Some(baseline) = baseline {
                        known = KnownRows::starting_from(baseline);
                    }
                    if let Some(reported) = reported.map(|reported| known.report(reported))
                        && let Some(changes) = &changes
                    {
                        let _ = changes.send(reported);
                    }
                }
            }
        }))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_and_read_only_status_follow_the_same_isolated_home() {
        let root = tempfile::tempdir().unwrap();
        crate::rc::with_agit_home(root.path(), || {
            let catalog = Catalog::open().unwrap();
            assert_eq!(
                catalog.database,
                root.path().join("runtime-catalog/catalog.sqlite")
            );
            let registry = Registry::open().unwrap();
            let home = root.path().join("runtime");
            std::fs::create_dir(&home).unwrap();
            let source = registry.register(&home, None, None, None).unwrap();
            catalog.reconcile(&Default::default()).unwrap();
            assert!(sweep_states().unwrap().contains_key(&source.source_id));
        });
    }

    /// The worker's report reaches every row a list could miss: its first round reports the rows
    /// that round's own scan found, a catalog recreated under a new instance reports a reset for
    /// the position read before it, naming the rows the rebuilt catalog already holds, and a row
    /// changed after that is reported from the new position. A worker that started after its
    /// first scan would swallow that scan's rows; one that kept comparing sequences across
    /// instances would read nothing until the new journal passed the old position; a reset that
    /// named no rows would reach only readers of a whole project, never a reader allowed one
    /// session. Either way rows would stay off lists that no longer poll.
    #[test]
    fn changes_reach_lists_from_the_first_scan_and_across_a_rebuild() {
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path().join("runtime");
        let project = temporary.path().join("project");
        for directory in [&home, &project] {
            std::fs::create_dir(directory).unwrap();
        }
        let registry = Registry::at(temporary.path().join("registry")).unwrap();
        let source = registry.register(&home, None, None, None).unwrap();
        let path = temporary.path().join("catalog");
        let insert = |catalog: &Catalog, native: &str| {
            let row = CatalogRow {
                session_ref: source.session_ref(native),
                source_id: source.source_id.clone(),
                source_generation: source.generation,
                runtime: "codex".into(),
                native_session_id: native.into(),
                cwd: project.canonicalize().unwrap(),
                title: None,
                gist: None,
                updated_at_ms: None,
                writer_active: None,
                parent_session_ref: None,
                technical: false,
            };
            catalog
                .connection()
                .unwrap()
                .execute(
                    "INSERT INTO sessions VALUES(?1,?2,?3,1,?4)",
                    params![
                        row.session_ref,
                        row.source_id,
                        row.cwd.to_string_lossy(),
                        serde_json::to_string(&row).unwrap()
                    ],
                )
                .unwrap();
        };
        let reported = |changes: Option<CatalogChanges>| match changes {
            Some(CatalogChanges::Rows(rows)) => rows
                .into_iter()
                .map(|row| row.native_session_id)
                .collect::<Vec<_>>(),
            Some(CatalogChanges::Reset(rows)) => std::iter::once("reset".to_string())
                .chain(rows.into_iter().map(|row| row.native_session_id))
                .collect(),
            None => vec![],
        };

        let catalog = Catalog::at(registry.clone(), path.clone()).unwrap();
        let (read, changes) = catalog
            .reconcile_and_report(None, |catalog| {
                insert(catalog, "before");
                Ok(())
            })
            .unwrap();
        assert_eq!(reported(changes), ["before"], "the first scan's own rows");
        let (read, changes) = catalog.changes_after(&read).unwrap();
        assert!(
            reported(changes).is_empty(),
            "nothing new, nothing reported"
        );

        drop(catalog);
        std::fs::remove_dir_all(&path).unwrap();
        let rebuilt = Catalog::at(registry.clone(), path).unwrap();
        insert(&rebuilt, "again");
        let (fresh, changes) = rebuilt.changes_after(&read).unwrap();
        assert_eq!(
            reported(changes),
            ["reset", "again"],
            "a reset names the rows the rebuilt catalog holds"
        );
        insert(&rebuilt, "after");
        let (_, changes) = rebuilt.changes_after(&fresh).unwrap();
        assert_eq!(reported(changes), ["after"]);
    }

    /// A reset names the rows that went while the journal didn't continue, once, alongside the
    /// rows there now: a row the rebuild dropped, or whose removal was pruned, is still on a list
    /// read before, and a reader allowed only that session hears of it through that row alone. A
    /// row whose removal was already reported isn't named again. A reset of the current rows only
    /// leaves that reader's list showing a conversation that is gone.
    #[test]
    fn a_reset_names_the_rows_that_went_while_the_journal_did_not_continue() {
        let row = |name: &str, present: bool| ChangedRow {
            session_ref: format!("codex:{name}"),
            native_session_id: name.into(),
            source: None,
            runtime: "codex".into(),
            cwd: "/w/p".into(),
            present,
        };
        let names = |changes: CatalogChanges| {
            let (CatalogChanges::Rows(rows) | CatalogChanges::Reset(rows)) = changes;
            let mut names: Vec<_> = rows.into_iter().map(|row| row.native_session_id).collect();
            names.sort();
            names
        };
        let mut known = KnownRows::starting_from(vec![row("kept", true), row("gone", true)]);
        known.report(CatalogChanges::Rows(vec![row("brief", true)]));
        known.report(CatalogChanges::Rows(vec![row("brief", false)]));
        assert_eq!(
            names(known.report(CatalogChanges::Reset(vec![
                row("kept", true),
                row("new", true)
            ]))),
            ["gone", "kept", "new"]
        );
        assert_eq!(
            names(known.report(CatalogChanges::Reset(vec![
                row("kept", true),
                row("new", true)
            ]))),
            ["kept", "new"],
            "a row is named as gone once"
        );
    }

    #[test]
    fn scoped_changes_survive_restart_and_reset_after_scope_or_journal_loss() {
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path().join("runtime");
        let project = temporary.path().join("project");
        let outside = temporary.path().join("project-other");
        for directory in [&home, &project, &outside] {
            std::fs::create_dir(directory).unwrap();
        }
        let roots = CanonicalRoots::from_untrusted([project.clone()]);
        let registry = Registry::at(temporary.path().join("registry")).unwrap();
        let source = registry.register(&home, None, None, None).unwrap();
        let path = temporary.path().join("catalog");
        let catalog = Catalog::at(registry.clone(), path.clone()).unwrap();
        let snapshot = catalog.list(&roots, &request(None)).unwrap();
        let mut row = CatalogRow {
            session_ref: source.session_ref("native"),
            source_id: source.source_id.clone(),
            source_generation: source.generation,
            runtime: "codex".into(),
            native_session_id: "native".into(),
            cwd: project.canonicalize().unwrap(),
            title: Some("Discovered externally".into()),
            gist: None,
            updated_at_ms: None,
            writer_active: Some(true),
            parent_session_ref: None,
            technical: false,
        };
        let connection = catalog.connection().unwrap();
        connection
            .execute(
                "INSERT INTO sessions VALUES(?1,?2,?3,1,?4)",
                params![
                    row.session_ref,
                    row.source_id,
                    row.cwd.to_string_lossy(),
                    serde_json::to_string(&row).unwrap()
                ],
            )
            .unwrap();
        let catalog = Catalog::at(registry.clone(), path).unwrap();
        let mut changes = request(None);
        changes.after_revision = Some(snapshot.changes_cursor);
        let inserted = catalog.list(&roots, &changes).unwrap();
        assert!(!inserted.reset);
        assert_eq!(inserted.rows, vec![row.clone()]);
        changes.after_revision = Some(inserted.changes_cursor.clone());
        let quiet = catalog.list(&roots, &changes).unwrap();
        assert!(quiet.rows.is_empty() && quiet.removed.is_empty());
        assert_eq!(quiet.changes_cursor, inserted.changes_cursor);
        row.cwd = outside.canonicalize().unwrap();
        connection
            .execute(
                "UPDATE sessions SET cwd=?1,row=?2 WHERE session_ref=?3",
                params![
                    row.cwd.to_string_lossy(),
                    serde_json::to_string(&row).unwrap(),
                    row.session_ref
                ],
            )
            .unwrap();
        let moved = catalog.list(&roots, &changes).unwrap();
        assert!(moved.rows.is_empty());
        assert_eq!(moved.removed.len(), 1);
        assert_eq!(moved.removed[0].session_ref, row.session_ref);
        let combined = CanonicalRoots::from_untrusted([project, outside]);
        assert!(catalog.list(&combined, &changes).unwrap().reset);
        let sequence: u64 = serde_json::from_str::<serde_json::Value>(&moved.changes_cursor)
            .unwrap()["sequence"]
            .as_u64()
            .unwrap();
        connection
            .execute("UPDATE change_state SET floor=?1", [sequence])
            .unwrap();
        assert!(catalog.list(&roots, &changes).unwrap().reset);
        changes.after_revision = Some(moved.changes_cursor);
        registry.remove(&source.source_id).unwrap();
        assert!(catalog.list(&roots, &changes).unwrap().reset);
    }

    /// A catalog that cannot be opened is moved aside intact and rebuilt, once per process: a later
    /// failure is reported as unreadable and leaves that catalog where it is, so a disk that keeps
    /// damaging it is not looped on. Only copies past their retention are pruned; removing the
    /// copy just moved, or every copy, would leave nothing to inspect.
    #[test]
    fn an_unopenable_catalog_is_kept_aside_and_rebuilt_once_per_process() {
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path();
        let registry = Registry::at(home.join("registry")).unwrap();
        let directory = home.join("runtime-catalog");
        let garbage = "not a database ".repeat(100);
        let damage = || {
            Catalog::at(registry.clone(), directory.clone()).unwrap();
            for companion in ["catalog.sqlite-wal", "catalog.sqlite-shm"] {
                let _ = std::fs::remove_file(directory.join(companion));
            }
            std::fs::write(directory.join("catalog.sqlite"), &garbage).unwrap();
        };
        let set_aside = || {
            let mut names: Vec<_> = std::fs::read_dir(home)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with(UNREADABLE_PREFIX))
                })
                .collect();
            names.sort();
            names
        };
        let moved_days_ago = |days| {
            let moved = chrono::Utc::now() - chrono::Duration::days(days);
            let path = home.join(format!(
                "{UNREADABLE_PREFIX}{}",
                moved.format("%Y%m%dT%H%M%S%.6fZ")
            ));
            std::fs::create_dir(&path).unwrap();
            path
        };
        let expired = moved_days_ago(8);
        let recent = moved_days_ago(1);
        damage();

        let rebuilt = std::sync::atomic::AtomicBool::new(false);
        let catalog = Catalog::open_in(registry.clone(), home, &rebuilt).unwrap();
        let roots = CanonicalRoots::from_untrusted([home.to_path_buf()]);
        assert!(
            catalog
                .list(&roots, &request(None))
                .unwrap()
                .rows
                .is_empty()
        );
        let kept = set_aside();
        assert!(!expired.exists());
        assert_eq!(kept.len(), 2);
        assert!(kept.contains(&recent));
        let damaged = kept.iter().find(|path| **path != recent).unwrap();
        assert_eq!(
            std::fs::read_to_string(damaged.join("catalog.sqlite")).unwrap(),
            garbage
        );

        damage();
        let error = Catalog::open_in(registry, home, &rebuilt).err().unwrap();
        assert!(error.downcast_ref::<Unreadable>().is_some());
        assert_eq!(set_aside(), kept);
        assert_eq!(
            std::fs::read_to_string(directory.join("catalog.sqlite")).unwrap(),
            garbage
        );
    }

    fn native_store(home: &std::path::Path, project: &std::path::Path, model: &str) -> Connection {
        std::fs::create_dir(home).unwrap();
        let transcript = home.join("thread.jsonl");
        std::fs::write(&transcript, "").unwrap();
        let db = Connection::open(home.join("state_1.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, cwd TEXT, first_user_message TEXT, thread_source TEXT, updated_at_ms INTEGER, archived INTEGER, model TEXT, reasoning_effort TEXT, approval_mode TEXT, sandbox_policy TEXT)").unwrap();
        for n in 0..125 {
            let cwd = if n % 2 == 0 {
                project.to_path_buf()
            } else {
                project.join("nested")
            };
            db.execute("INSERT INTO threads VALUES (?1,?2,?3,'question','cli',123,0,?4,'high','never','{\"type\":\"read-only\"}')", params![format!("thread-{n:03}"), transcript.to_str().unwrap(), cwd.to_str().unwrap(), model]).unwrap();
        }
        db
    }

    fn request(cursor: Option<String>) -> ListRequest {
        ListRequest {
            workspace_id: None,
            project_id: None,
            cursor,
            resolve_session: None,
            after_revision: None,
            limit: 73,
        }
    }

    #[test]
    fn paged_catalog_survives_restart_and_keeps_copied_ids_and_incomplete_sweeps_separate() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        std::fs::create_dir_all(project.join("nested")).unwrap();
        let roots = CanonicalRoots::from_untrusted([project.clone()]);
        let registry = Registry::at(directory.path().join("registry")).unwrap();
        let first_db = native_store(&directory.path().join("alpha"), &project, "model-alpha");
        let _second_db = native_store(&directory.path().join("beta"), &project, "model-beta");
        let first = registry
            .register(&directory.path().join("alpha"), None, None, None)
            .unwrap();
        let second = registry
            .register(&directory.path().join("beta"), None, None, None)
            .unwrap();
        let cache_path = directory.path().join("cache");
        let cache = Catalog::at(registry.clone(), cache_path.clone()).unwrap();
        cache.reconcile_at(&roots, 0).unwrap();
        drop(cache);
        let cache = Catalog::at(registry.clone(), cache_path).unwrap();
        for now in 1..4 {
            cache.reconcile_at(&roots, now).unwrap();
        }
        let mut rows = Vec::new();
        let mut cursor = None;
        loop {
            let page = cache.list(&roots, &request(cursor)).unwrap();
            assert!(page.rows.len() <= 73);
            assert!(page.coverage.iter().all(|source| source.status == "ready"));
            assert!(page.complete);
            rows.extend(page.rows);
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(rows.len(), 250);
        assert_eq!(
            rows.iter()
                .map(|row| &row.session_ref)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            250
        );
        for source in [&first, &second] {
            std::fs::write(source.home.join("thread.jsonl"), format!("{}\n", serde_json::json!({
                "type":"session_meta", "payload":{"id":"thread-000", "cwd":project.canonicalize().unwrap()}
            }))).unwrap();
            let mut exact = request(None);
            exact.resolve_session = Some(source.session_ref("thread-000"));
            let page = cache.list(&roots, &exact).unwrap();
            assert_eq!(page.rows.len(), 1);
            assert_eq!(page.rows[0].source_id, source.source_id);
            assert!(page.next_cursor.is_none());
            assert!(
                cache
                    .list(
                        &CanonicalRoots::from_untrusted([project.join("nested")]),
                        &exact
                    )
                    .unwrap()
                    .rows
                    .is_empty()
            );
            exact.cursor = exact.resolve_session.clone();
            assert!(cache.list(&roots, &exact).is_err());
        }
        let mut exact = request(None);
        exact.resolve_session = Some(first.session_ref("thread-000"));
        first_db
            .execute(
                "UPDATE threads SET cwd=?1 WHERE id='thread-000'",
                [directory.path().to_str()],
            )
            .unwrap();
        assert!(cache.list(&roots, &exact).is_err());
        first_db
            .execute(
                "UPDATE threads SET cwd=?1 WHERE id='thread-000'",
                [project.to_str()],
            )
            .unwrap();
        let mut settings = SettingsRequest {
            workspace_id: None,
            session_id: first.session_ref("thread-000"),
            source_id: first.source_id.clone(),
            source_generation: first.generation,
            native_session_id: "thread-000".into(),
            expected_cwd: Some(project.canonicalize().unwrap()),
        };
        assert_eq!(
            cache.settings(&roots, &settings).unwrap()["model"]["model"],
            "model-alpha"
        );
        settings.source_id = second.source_id.clone();
        assert!(cache.settings(&roots, &settings).is_err());
        settings.session_id = second.session_ref("thread-000");
        assert_eq!(
            cache.settings(&roots, &settings).unwrap()["model"]["model"],
            "model-beta"
        );
        settings.expected_cwd = Some(project.join("nested").canonicalize().unwrap());
        assert!(cache.settings(&roots, &settings).is_err());

        first_db
            .execute("UPDATE threads SET archived=1 WHERE id='thread-000'", [])
            .unwrap();
        cache.reconcile_at(&roots, 3000).unwrap();
        let count: i64 = cache
            .connection()
            .unwrap()
            .query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 250, "an incomplete sweep must retain unseen rows");
        for now in 3001..3004 {
            cache.reconcile_at(&roots, now).unwrap();
        }
        let count: i64 = cache
            .connection()
            .unwrap()
            .query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 249);
        assert_eq!(
            cache
                .lookup(&second.session_ref("thread-000"))
                .unwrap()
                .unwrap()
                .source_id,
            second.source_id
        );
        registry.remove(&first.source_id).unwrap();
        assert!(cache.lookup(&first.session_ref("thread-001")).is_err());
        let mut all = request(None);
        all.limit = 500;
        let page = cache.list(&roots, &all).unwrap();
        assert!(
            page.rows
                .iter()
                .all(|row| row.source_id == second.source_id)
        );
        assert_eq!(
            page.rows.len(),
            125,
            "removal takes effect before the next background scan"
        );
    }

    /// An idle catalog writes no conversation: once a sweep has seen them all, sweeping again
    /// rewrites none, bumps no revision and logs no change, and the sweeps of a source where
    /// nothing changes come further apart. A change is written at the next sweep, and sweeps
    /// come quickly again after it. A sweep found half done after a restart removes nothing; the
    /// next whole sweep removes what is gone.
    #[test]
    fn an_idle_catalog_rewrites_no_conversation_and_sweeps_less_often() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        std::fs::create_dir_all(project.join("nested")).unwrap();
        let roots = CanonicalRoots::from_untrusted([project.clone()]);
        let registry = Registry::at(directory.path().join("registry")).unwrap();
        let native = native_store(&directory.path().join("alpha"), &project, "model-alpha");
        registry
            .register(&directory.path().join("alpha"), None, None, None)
            .unwrap();
        let path = directory.path().join("cache");
        let cache = Catalog::at(registry.clone(), path.clone()).unwrap();
        for now in 0..3 {
            cache.reconcile_at(&roots, now).unwrap();
        }
        let connection = cache.connection().unwrap();
        let count = |sql: &str| -> i64 { connection.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(count("SELECT count(*) FROM sessions"), 125);
        connection
            .execute_batch(
                "CREATE TABLE writes(kind TEXT NOT NULL);
                 CREATE TRIGGER count_updates AFTER UPDATE ON sessions BEGIN
                     INSERT INTO writes VALUES('row'); END;
                 CREATE TRIGGER count_inserts AFTER INSERT ON sessions BEGIN
                     INSERT INTO writes VALUES('row'); END;
                 CREATE TRIGGER count_sources AFTER UPDATE ON sources BEGIN
                     INSERT INTO writes VALUES('source'); END;",
            )
            .unwrap();
        let revision = count("SELECT revision FROM metadata");
        let changes = count("SELECT count(*) FROM changes");

        // Five idle minutes of the worker's 250 ms ticks.
        let mut now = 3;
        let mut commits = 0;
        for _ in 0..(5 * 60 * 4) {
            now += 250;
            let before = count("PRAGMA data_version");
            cache.reconcile_at(&roots, now).unwrap();
            commits += i64::from(count("PRAGMA data_version") != before);
        }
        assert!(commits <= 40, "{commits} commits in five idle minutes");
        assert_eq!(
            count("SELECT count(*) FROM writes WHERE kind='row'"),
            0,
            "an unchanged conversation is never written again"
        );
        assert_eq!(count("SELECT revision FROM metadata"), revision);
        assert_eq!(count("SELECT count(*) FROM changes"), changes);
        // Two pages per sweep; a sweep every 2 s would update the source 300 times.
        let sources = count("SELECT count(*) FROM writes WHERE kind='source'");
        assert!(
            sources <= 40,
            "{sources} source updates in five idle minutes"
        );

        // A change is written once, at the next sweep, and the sweep after it comes quickly.
        native
            .execute(
                "UPDATE threads SET first_user_message='another question' WHERE id='thread-124'",
                [],
            )
            .unwrap();
        let due = count("SELECT due FROM sources");
        assert!(due - now <= SWEEP_AGAIN_MS.1);
        while count("SELECT count(*) FROM writes WHERE kind='row'") == 0 {
            now += 250;
            cache.reconcile_at(&roots, now).unwrap();
        }
        // It was on the sweep's first page; the last page changes nothing, and the next sweep
        // still comes quickly.
        assert_eq!(count("SELECT cursor IS NOT NULL FROM sources"), 1);
        now += 250;
        cache.reconcile_at(&roots, now).unwrap();
        assert_eq!(count("SELECT cursor IS NULL FROM sources"), 1);
        assert!(count("SELECT due FROM sources") - now <= SWEEP_AGAIN_MS.0);
        assert_eq!(count("SELECT count(*) FROM writes WHERE kind='row'"), 1);
        assert_eq!(count("SELECT revision FROM metadata"), revision + 1);

        // The daemon restarts in the middle of a sweep while a conversation goes away.
        let due = count("SELECT due FROM sources");
        cache.reconcile_at(&roots, due).unwrap();
        SWEEPS
            .lock()
            .unwrap()
            .retain(|(database, _), _| *database != cache.database);
        native
            .execute("UPDATE threads SET archived=1 WHERE id='thread-124'", [])
            .unwrap();
        cache.reconcile_at(&roots, due + 1).unwrap();
        assert_eq!(
            count("SELECT count(*) FROM sessions"),
            125,
            "a sweep found half done removes nothing"
        );
        for later in [due + 10_000, due + 10_001] {
            cache.reconcile_at(&roots, later).unwrap();
        }
        assert_eq!(count("SELECT count(*) FROM sessions"), 124);
    }

    /// A sweep reads a source newest first and keeps its place when a page fails. With more
    /// threads than a page holds, the first page already lists the newest, also when Codex held
    /// its index through the first try. A page that meets Codex's lock on its index is tried
    /// again where it stopped, so the sweep finishes on the next try, and the source shows
    /// nothing through a short lock; a lock that lasts makes it unavailable with the reason
    /// "busy", its conversations still listed. A sweep that read oldest first, or that read the
    /// rollout files when the first page met the lock, would lack the newest after one page; one
    /// that started over after a failed page would still lack the oldest after the retry; and
    /// one that gave up at the first lock would show a passing lock as a failure.
    #[test]
    fn a_sweep_lists_the_newest_first_and_resumes_where_the_index_was_locked() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        std::fs::create_dir_all(project.join("nested")).unwrap();
        let roots = CanonicalRoots::from_untrusted([project.clone()]);
        let registry = Registry::at(directory.path().join("registry")).unwrap();
        let home = directory.path().join("alpha");
        let _native = native_store(&home, &project, "model");
        let source = registry.register(&home, None, None, None).unwrap();
        let cache = Catalog::at(registry, directory.path().join("cache")).unwrap();
        let listed = |id: &str| cache.lookup(&source.session_ref(id)).unwrap().is_some();
        let connection = cache.connection().unwrap();
        let state = || -> (String, Option<String>, bool, i64) {
            connection
                .query_row(
                    "SELECT status,reason,cursor IS NOT NULL,due FROM sources",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap()
        };
        // Codex holds its index through the first page: the page is waited for, not read from
        // the rollout files instead.
        let codex = Connection::open(home.join("state_1.sqlite")).unwrap();
        codex.execute_batch("BEGIN EXCLUSIVE").unwrap();
        cache.reconcile_at(&roots, 0).unwrap();
        let (status, reason, mid_sweep, due) = state();
        assert_eq!(
            (status.as_str(), reason, mid_sweep),
            ("scanning", None, false)
        );
        codex.execute_batch("COMMIT").unwrap();
        cache.reconcile_at(&roots, due).unwrap();
        assert!(
            listed("thread-124"),
            "the newest thread is on the first page"
        );
        assert!(!listed("thread-000"));

        // Codex holds its index while the second page is read, then lets go.
        codex.execute_batch("BEGIN EXCLUSIVE").unwrap();
        cache.reconcile_at(&roots, state().3).unwrap();
        let (status, reason, mid_sweep, due) = state();
        assert_eq!(
            (status.as_str(), reason, mid_sweep),
            ("scanning", None, true)
        );
        codex.execute_batch("COMMIT").unwrap();
        cache.reconcile_at(&roots, due).unwrap();
        assert!(
            listed("thread-000"),
            "the retry read the page the lock stopped"
        );
        let (status, _, mid_sweep, due) = state();
        assert_eq!((status.as_str(), mid_sweep), ("ready", false));

        // The next sweep's second page meets a lock that lasts.
        cache.reconcile_at(&roots, due).unwrap();
        codex.execute_batch("BEGIN EXCLUSIVE").unwrap();
        for _ in 0..BUSY_TRIES {
            cache.reconcile_at(&roots, state().3).unwrap();
        }
        let (status, reason, mid_sweep, due) = state();
        assert_eq!(
            (status.as_str(), reason.as_deref(), mid_sweep),
            ("unavailable", Some("busy"), true)
        );
        let mut all = request(None);
        all.limit = 500;
        let page = cache.list(&roots, &all).unwrap();
        assert_eq!(page.coverage[0].reason.as_deref(), Some("busy"));
        assert_eq!(
            page.rows.len(),
            125,
            "an unavailable source keeps its conversations"
        );
        codex.execute_batch("COMMIT").unwrap();
        cache.reconcile_at(&roots, due).unwrap();
        let page = cache.list(&roots, &all).unwrap();
        assert_eq!(
            (
                page.coverage[0].status.as_str(),
                page.coverage[0].reason.as_deref()
            ),
            ("ready", None)
        );
    }

    #[test]
    fn expired_temporary_sources_leave_healthy_conversations_complete_after_restart() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let registry = Registry::at(directory.path().join("registry")).unwrap();
        let healthy_home = directory.path().join("healthy");
        let _db = native_store(&healthy_home, &project, "model");
        let healthy = registry.register(&healthy_home, None, None, None).unwrap();
        let temporary = tempfile::tempdir().unwrap();
        let home = temporary.path().join("home/.codex");
        std::fs::create_dir_all(&home).unwrap();
        let expired = registry.enroll_observed(&home, None).unwrap();
        drop(temporary);
        let path = directory.path().join("catalog");
        let roots = CanonicalRoots::from_untrusted([project]);
        let catalog = Catalog::at(registry.clone(), path.clone()).unwrap();
        for now in 0..3 {
            catalog.reconcile_at(&roots, now).unwrap();
        }
        drop(catalog);
        let restarted = Catalog::at(registry.clone(), path).unwrap();
        let page = restarted.list(&roots, &request(None)).unwrap();
        assert!(page.complete);
        assert_eq!(page.coverage.len(), 1);
        assert_eq!(page.coverage[0].source_id, healthy.source_id);
        assert_eq!(page.coverage[0].status, "ready");
        assert!(!page.rows.is_empty());
        assert!(
            page.rows
                .iter()
                .all(|row| row.source_id == healthy.source_id)
        );
        let retired = registry
            .list()
            .unwrap()
            .into_iter()
            .find(|source| source.source_id == expired.source_id)
            .unwrap();
        assert!(!retired.enabled);
        assert!(healthy_home.join("state_1.sqlite").exists());
    }

    #[test]
    fn source_failure_and_project_boundaries_are_visible_without_hiding_healthy_sources() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        let other = directory.path().join("project-other");
        std::fs::create_dir_all(project.join("nested")).unwrap();
        std::fs::create_dir_all(other.join("nested")).unwrap();
        let registry = Registry::at(directory.path().join("registry")).unwrap();
        let home = directory.path().join("healthy");
        let db = native_store(&home, &project, "model");
        let healthy = registry.register(&home, None, None, None).unwrap();
        let home = directory.path().join("unavailable");
        std::fs::create_dir(&home).unwrap();
        let failed = registry.register(&home, None, None, None).unwrap();
        let cache = Catalog::at(registry, directory.path().join("cache")).unwrap();
        let roots = CanonicalRoots::from_untrusted([project.clone(), other.clone()]);
        for now in 0..4 {
            cache.reconcile_at(&roots, now).unwrap();
        }
        let page = cache
            .list(
                &CanonicalRoots::from_untrusted([project.join("nested")]),
                &request(None),
            )
            .unwrap();
        assert_eq!(page.rows.len(), 62);
        assert!(
            page.rows
                .iter()
                .all(|row| row.source_id == healthy.source_id)
        );
        assert!(
            page.coverage.iter().any(
                |source| source.source_id == failed.source_id && source.status == "unavailable"
            )
        );
        drop(db);
        std::fs::remove_file(directory.path().join("healthy/state_1.sqlite")).unwrap();
        for now in 6000..6002 {
            cache.reconcile_at(&roots, now).unwrap();
        }
        let retained = cache
            .list(
                &CanonicalRoots::from_untrusted([project.join("nested")]),
                &request(None),
            )
            .unwrap();
        assert_eq!(retained.rows.len(), 62);
        assert!(
            retained
                .coverage
                .iter()
                .all(|source| source.status == "unavailable")
        );
        let page = cache
            .list(&CanonicalRoots::from_untrusted([other]), &request(None))
            .unwrap();
        assert!(page.rows.is_empty());
    }
}
