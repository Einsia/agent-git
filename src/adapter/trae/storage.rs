//! Bounded offline captures and stopped-store installation for Trae's native database.

use super::crypto;
use crate::adapter::{
    SessionRef,
    native_snapshot::{self as native, Limits, Snapshot, Source, Unavailable},
    sqlite_native,
};
use anyhow::{Context, bail, ensure};
use rusqlite::{Connection, OptionalExtension, types::Value as SqlValue};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};
use zeroize::Zeroizing;

type Result<T> = crate::Result<T>;
const TABLES: &[&str] = &[
    "chat_message",
    "chat_message_general",
    "chat_message_task",
    "chat_turn",
    "chat_requirement",
    "task",
    "agent_run",
    "history_v2",
    "session_project",
];
// Source allowance bounds disk copies and hashing independently of selected-session output.
const SOURCE_BYTES: usize = 512 * 1024 * 1024;
const SIDECARS: &[&str] = &["", "-wal", "-shm"];

fn runtime(product: &str) -> Result<&'static str> {
    match product {
        "trae" => Ok("trae"),
        "trae-cn" => Ok("trae-cn"),
        _ => bail!("unsupported Trae product"),
    }
}
fn database(product: &str) -> Result<PathBuf> {
    runtime(product)?;
    ensure!(
        cfg!(target_os = "macos"),
        "Trae native storage is supported only on macOS"
    );
    let home = crate::infra::config::user_home().context("home directory unavailable")?;
    Ok(home
        .join("Library/Application Support")
        .join(if product == "trae" { "Trae" } else { "Trae CN" })
        .join("ModularData/ai-agent/database.db"))
}
fn key(product: &str) -> Result<Zeroizing<[u8; 32]>> {
    runtime(product)?;
    let path = crate::infra::config::agit_home()?
        .join("keys")
        .join(format!("{product}.key"));
    ensure!(
        path.exists(),
        "Trae storage unavailable: provision a private raw-profile key at <AGIT_HOME>/keys/{product}.key"
    );
    let (mut file, meta) = native::open_unchanged(&path, |n| {
        if n <= 128 {
            Ok(())
        } else {
            Err(Unavailable::Read)
        }
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o077 == 0,
            "Trae key file must be private (mode 0600)"
        );
    }
    let mut text = Zeroizing::new(String::new());
    (&mut file)
        .take(129)
        .read_to_string(&mut text)
        .context("cannot read Trae key file")?;
    native::finish_unchanged(&file, &path, &meta, text.len())?;
    let text = text.trim();
    ensure!(
        text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid Trae raw-profile key file"
    );
    let mut key = Zeroizing::new([0; 32]);
    hex::decode_to_slice(text, &mut *key)
        .map_err(|_| anyhow::anyhow!("invalid Trae key encoding"))?;
    Ok(key)
}
fn side(path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", path.display()))
}
fn regular(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute() && fs::symlink_metadata(path)?.is_file(),
        "Trae database must be a regular absolute file"
    );
    ensure!(
        fs::canonicalize(path)? == path,
        "Trae database path must not contain symlinks"
    );
    Ok(())
}
type State = BTreeMap<String, Option<[u8; 32]>>;
fn state(path: &Path, cap: usize) -> Result<State> {
    let mut result = BTreeMap::new();
    let mut total = 0usize;
    for suffix in SIDECARS {
        let p = side(path, suffix);
        let data = match fs::symlink_metadata(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !suffix.is_empty() => None,
            Err(e) => return Err(e.into()),
            Ok(_) => {
                let n = usize::try_from(fs::metadata(&p)?.len())?;
                total = total.checked_add(n).context("Trae source size overflow")?;
                ensure!(total <= cap, Unavailable::BudgetExceeded);
                let (mut file, meta) = native::open_unchanged(&p, |_| Ok(()))?;
                regular(&p)?;
                let mut digest = crypto::FileDigest::new()?;
                let mut chunk = [0; 8192];
                let mut count = 0;
                loop {
                    let n = file.read(&mut chunk)?;
                    if n == 0 {
                        break;
                    }
                    count += n;
                    ensure!(count <= cap, Unavailable::BudgetExceeded);
                    digest.update(&chunk[..n])?;
                }
                native::finish_unchanged(&file, &p, &meta, count)?;
                Some(digest.finish()?)
            }
        };
        result.insert((*suffix).into(), data);
    }
    Ok(result)
}
struct Capture {
    con: Connection,
    dir: tempfile::TempDir,
    path: PathBuf,
    before: State,
    cap: usize,
}
impl Capture {
    fn open(path: &Path, key: &[u8; 32], limits: Limits) -> Result<Self> {
        ensure!(
            limits.working_bytes >= 128 * 1024 && limits.lookup_entries > 0,
            Unavailable::BudgetExceeded
        );
        let cap = SOURCE_BYTES;
        let before = state(path, cap)?;
        let dir = tempfile::tempdir_in(fs::canonicalize(std::env::temp_dir())?)?;
        let copied = dir.path().join("database.db");
        for suffix in SIDECARS {
            if before[*suffix].is_some() {
                copy_private(&side(path, suffix), &side(&copied, suffix), cap)?;
            }
        }
        ensure!(
            state(path, cap)? == before && state(&copied, cap)? == before,
            Unavailable::Changed
        );
        let plain_path = dir.path().join("plain.db");
        let wal = side(&copied, "-wal");
        crypto::decrypt_to(
            &copied,
            before["-wal"].is_some().then_some(wal.as_path()),
            &plain_path,
            key,
            cap,
        )?;
        let con = sqlite_native::open(&plain_path, limits)?;
        integrity(&con)?;
        schema(&con)?;
        let capture = Self {
            con,
            dir,
            path: path.into(),
            before,
            cap,
        };
        capture.unchanged()?;
        Ok(capture)
    }
    fn unchanged(&self) -> Result<()> {
        ensure!(
            state(&self.path, self.cap)? == self.before,
            Unavailable::Changed
        );
        Ok(())
    }
}
struct CachedCapture {
    capture: Capture,
    key: Zeroizing<[u8; 32]>,
    limits: Limits,
}
thread_local! {
    // Plaintext lives only for this command thread, never as a persistent cross-command cache.
    static READ_CAPTURE: std::cell::RefCell<Option<CachedCapture>> = const { std::cell::RefCell::new(None) };
}
fn with_capture<T>(
    product: &str,
    limits: Limits,
    read: impl FnOnce(&Capture) -> Result<T>,
) -> Result<T> {
    let source = database(product).and_then(|path| key(product).map(|key| (path, key)));
    let (path, key) = match source {
        Ok(source) => source,
        Err(error) => {
            READ_CAPTURE.with(|slot| *slot.borrow_mut() = None);
            return Err(error);
        }
    };
    with_capture_at(&path, key, limits, read)
}
fn with_capture_at<T>(
    path: &Path,
    key: Zeroizing<[u8; 32]>,
    limits: Limits,
    read: impl FnOnce(&Capture) -> Result<T>,
) -> Result<T> {
    READ_CAPTURE.with(|slot| {
        let mut slot = slot
            .try_borrow_mut()
            .context("nested Trae native capture")?;
        let reusable = slot.as_ref().is_some_and(|saved| {
            saved.capture.path == path
                && *saved.key == *key
                && saved.limits.bytes == limits.bytes
                && saved.limits.working_bytes == limits.working_bytes
                && saved.limits.records == limits.records
                && saved.limits.lookup_entries == limits.lookup_entries
        });
        if !reusable {
            *slot = None;
        }
        if let Some(saved) = slot.as_ref()
            && saved.capture.unchanged().is_err()
        {
            *slot = None;
        }
        if slot.is_none() {
            *slot = Some(CachedCapture {
                capture: Capture::open(path, &key, limits)?,
                key,
                limits,
            });
        }
        let saved = slot.as_ref().context("Trae capture unavailable")?;
        let result = read(&saved.capture).and_then(|value| {
            saved.capture.unchanged()?;
            Ok(value)
        });
        if result.is_err() {
            *slot = None;
        }
        result
    })
}

fn integrity(con: &Connection) -> Result<()> {
    let mut stmt = con.prepare("PRAGMA integrity_check")?;
    let values = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(values == ["ok"], "Trae SQLite integrity check failed");
    Ok(())
}
fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
#[derive(Clone)]
struct Column {
    name: String,
    kind: String,
    pk: bool,
    required: bool,
    defaulted: bool,
}
fn columns(con: &Connection, table: &str) -> Result<Vec<Column>> {
    let kind: Option<(String, i64)> = con
        .query_row(
            "SELECT type,rootpage FROM sqlite_master WHERE name=?",
            [table],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match kind {
        None => return Ok(Vec::new()),
        Some((kind, root)) => ensure!(
            kind == "table" && root > 0,
            "unsupported Trae schema object"
        ),
    }
    let mut stmt = con.prepare(&format!("PRAGMA table_info({})", quote(table)))?;
    Ok(stmt
        .query_map([], |r| {
            Ok(Column {
                name: r.get(1)?,
                kind: r.get(2)?,
                pk: r.get::<_, i64>(5)? != 0,
                required: r.get::<_, i64>(3)? != 0,
                defaulted: r.get::<_, Option<String>>(4)?.is_some(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}
fn has(cols: &[Column], name: &str) -> bool {
    cols.iter().any(|c| c.name == name)
}
fn schema(con: &Connection) -> Result<()> {
    for (table, required) in [
        ("chat_session", &["session_id"][..]),
        (
            "chat_message",
            &["session_id", "message_id", "message_index"][..],
        ),
        ("project", &["project_id", "absolute_path"][..]),
        ("session_project", &["session_id", "project_id"][..]),
    ] {
        let cols = columns(con, table)?;
        ensure!(
            required.iter().all(|c| has(&cols, c)),
            "unsupported Trae schema: {table}"
        );
    }
    Ok(())
}
fn rows(con: &Connection, sql: &str, id: &str, limits: Limits) -> Result<Vec<Value>> {
    let mut stmt = con.prepare(sql)?;
    let mut query = stmt.query([id])?;
    let mut result = Vec::new();
    let mut size = 0usize;
    while let Some(row) = query.next()? {
        ensure!(
            result.len() < limits.records.min(limits.lookup_entries),
            Unavailable::BudgetExceeded
        );
        let row = sqlite_native::row(row, limits)?;
        size = size
            .checked_add(serde_json::to_vec(&row)?.len())
            .context("Trae row size overflow")?;
        ensure!(
            size <= limits.bytes.min(limits.working_bytes / 8),
            Unavailable::BudgetExceeded
        );
        result.push(row);
    }
    Ok(result)
}
fn project(con: &Connection, id: &str) -> Result<Option<String>> {
    let mut stmt = con.prepare("SELECT DISTINCT p.absolute_path FROM project p JOIN session_project sp ON sp.project_id=p.project_id WHERE sp.session_id=? ORDER BY p.absolute_path")?;
    let values = stmt
        .query_map([id], |r| r.get::<_, String>(0))?
        .take(2)
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(values.len() <= 1, "ambiguous Trae session project");
    Ok(values.into_iter().next())
}
fn session(con: &Connection, id: &str, limits: Limits) -> Result<Value> {
    let mut values = rows(
        con,
        "SELECT * FROM chat_session WHERE session_id=? ORDER BY rowid",
        id,
        limits,
    )?;
    ensure!(!values.is_empty(), Unavailable::NotFound);
    ensure!(values.len() == 1, Unavailable::Ambiguous);
    Ok(values.remove(0))
}
fn ownership(con: &Connection, table: &str) -> Result<Option<String>> {
    let cols = columns(con, table)?;
    if cols.is_empty() {
        return Ok(None);
    }
    let condition = match table {
        "chat_message_general" | "chat_message_task" => {
            ensure!(
                has(&cols, "message_id"),
                "unsupported Trae message relationship"
            );
            "t.message_id IN (SELECT message_id FROM chat_message WHERE session_id=?)"
        }
        "chat_requirement" => {
            ensure!(
                has(&cols, "requirement_id") && has(&columns(con, "chat_turn")?, "requirement_id"),
                "unsupported Trae requirement relationship"
            );
            "t.requirement_id IN (SELECT requirement_id FROM chat_turn WHERE session_id=?)"
        }
        "task" => {
            ensure!(
                has(&cols, "task_id") && has(&columns(con, "chat_message_task")?, "task_id"),
                "unsupported Trae task relationship"
            );
            "t.task_id IN (SELECT task_id FROM chat_message_task WHERE message_id IN (SELECT message_id FROM chat_message WHERE session_id=?))"
        }
        _ => {
            ensure!(
                has(&cols, "session_id"),
                "unsupported Trae session relationship: {table}"
            );
            "t.session_id=?"
        }
    };
    Ok(Some(condition.into()))
}
fn export(con: &Connection, product: &str, id: &str, limits: Limits) -> Result<Vec<u8>> {
    let session = session(con, id, limits)?;
    let session_visible = super::live(&session);
    let header = json!({"type":"trae_session","version":1,"runtime":product,"data":session,"cwd":project(con,id)?});
    let mut bytes = Vec::new();
    let mut count = 0;
    sqlite_native::push(&mut bytes, &header, &mut count, limits)?;
    let messages = rows(
        con,
        "SELECT * FROM chat_message WHERE session_id=? ORDER BY message_index,message_id,rowid",
        id,
        limits,
    )?;
    let order: BTreeMap<String, usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(n, v)| v["message_id"].as_str().map(|s| (s.into(), n)))
        .collect();
    let mut records = Vec::new();
    let mut size = 0usize;
    for (rank, table) in TABLES.iter().enumerate() {
        let Some(condition) = ownership(con, table)? else {
            continue;
        };
        let sql = format!(
            "SELECT t.* FROM {} t WHERE {condition} ORDER BY t.rowid",
            quote(table)
        );
        for mut row in rows(con, &sql, id, limits)? {
            for name in ["session_id", "chat_session_id"] {
                if let Some(owner) = row.get(name).and_then(Value::as_str) {
                    ensure!(owner == id, "cross-session Trae relationship");
                }
            }
            let index = ["message_id", "response_message_id", "reply_to_message_id"]
                .iter()
                .find_map(|key| row[*key].as_str().and_then(|s| order.get(s)))
                .copied()
                .unwrap_or(usize::MAX);
            let visible = session_visible
                && match *table {
                    "chat_message" => super::live(&row),
                    "chat_message_general" | "chat_message_task" => {
                        super::live(&row)
                            && row["message_id"]
                                .as_str()
                                .and_then(|m| order.get(m))
                                .is_some_and(|n| super::live(&messages[*n]))
                    }
                    _ => false,
                };
            if visible && *table == "chat_message_general" {
                let mut content = super::decode(&row["content"])?;
                super::media::capture(&mut content, product, limits)?;
                row["content"] = json!(content.to_string());
            }
            let record = json!({"type":"trae_record","session_id":id,"visible":visible,"table":table,"data":row});
            let stable = serde_json::to_string(&record)?;
            size = size
                .checked_add(stable.len())
                .context("Trae export size overflow")?;
            ensure!(
                size <= limits.bytes.min(limits.working_bytes / 8)
                    && records.len() < limits.records,
                Unavailable::BudgetExceeded
            );
            records.push((index, rank, stable, record));
        }
    }
    let orders = super::record_orders(
        &records
            .iter()
            .map(|(_, _, _, record)| record)
            .collect::<Vec<_>>(),
    )?;
    for (record, order) in records.iter_mut().zip(orders) {
        record.0 = order
            .map(|index| usize::try_from(index).context("negative Trae message order"))
            .transpose()?
            .unwrap_or(usize::MAX);
    }
    records.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
    for (_, _, _, record) in records {
        sqlite_native::push(&mut bytes, &record, &mut count, limits)?;
    }
    Ok(bytes)
}
fn unavailable(error: anyhow::Error) -> Unavailable {
    error
        .downcast_ref::<Unavailable>()
        .copied()
        .unwrap_or(Unavailable::Database)
}
pub(super) fn snapshot(product: &str, id: &str, limits: Limits) -> native::Result<Snapshot> {
    if !cfg!(target_os = "macos") {
        return Err(Unavailable::Unsupported);
    }
    native::validate_id(id, limits)?;
    let run = || -> Result<Snapshot> {
        let runtime = runtime(product)?;
        let path = database(product)?;
        let bytes = with_capture(product, limits, |capture| {
            export(&capture.con, product, id, limits)
        })?;
        native::finish(
            Source {
                runtime,
                session_id: id.into(),
                path,
                database: true,
            },
            bytes,
            limits,
        )
        .map_err(Into::into)
    };
    run().map_err(unavailable)
}
pub(super) fn source(product: &str, id: &str, limits: Limits) -> native::Result<Source> {
    if !cfg!(target_os = "macos") {
        return Err(Unavailable::Unsupported);
    }
    native::validate_id(id, limits)?;
    let run = || -> Result<Source> {
        let runtime = runtime(product)?;
        let path = database(product)?;
        with_capture(product, limits, |capture| session(&capture.con, id, limits))?;
        Ok(Source {
            runtime,
            session_id: id.into(),
            path,
            database: true,
        })
    };
    run().map_err(unavailable)
}
pub(super) fn list(product: &str, cwd: Option<&Path>) -> Result<Vec<SessionRef>> {
    let runtime = runtime(product)?;
    if !cfg!(target_os = "macos") {
        return Ok(Vec::new());
    }
    let path = database(product)?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let limits = Limits::default();
    with_capture(product, limits, |capture| {
        let cols = columns(&capture.con, "chat_session")?;
        let title = if has(&cols, "session_title") {
            "s.session_title"
        } else {
            "NULL"
        };
        let time = if has(&cols, "updated_at") {
            "s.updated_at"
        } else if has(&cols, "created_at") {
            "s.created_at"
        } else {
            "0"
        };
        let visible = if has(&cols, "deleted_at") {
            "WHERE (s.deleted_at IS NULL OR s.deleted_at=0)"
        } else {
            ""
        };
        let sql = format!(
            "SELECT s.session_id,{title},{time},p.absolute_path FROM chat_session s LEFT JOIN session_project sp ON sp.session_id=s.session_id LEFT JOIN project p ON p.project_id=sp.project_id {visible} ORDER BY s.session_id,p.absolute_path"
        );
        let mut stmt = capture.con.prepare(&sql)?;
        let mut query = stmt.query([])?;
        let mut result = Vec::new();
        let mut ids = BTreeSet::new();
        let mut size = 0usize;
        let mut visited = 0;
        while let Some(row) = query.next()? {
            visited += 1;
            ensure!(
                visited <= limits.lookup_entries,
                Unavailable::BudgetExceeded
            );
            let id: String = row.get(0)?;
            let title: Option<String> = row.get(1)?;
            let seconds: i64 = row.get::<_, Option<i64>>(2)?.unwrap_or(0);
            let directory: Option<String> = row.get(3)?;
            if let Some(cwd) = cwd
                && directory.as_deref().map(Path::new) != Some(cwd)
            {
                continue;
            }
            ensure!(
                ids.insert(id.clone()),
                "ambiguous native Trae session project"
            );
            size += id.len()
                + title.as_ref().map_or(0, String::len)
                + directory.as_ref().map_or(0, String::len);
            ensure!(
                size <= limits.bytes.min(limits.working_bytes / 8),
                Unavailable::BudgetExceeded
            );
            let cache_path = sqlite_native::cache_path(product, &id)?;
            result.push(SessionRef {
                id,
                path: cache_path,
                runtime,
                cwd: directory,
                mtime: UNIX_EPOCH
                    .checked_add(Duration::from_secs(seconds.max(0) as u64))
                    .context("invalid Trae timestamp")?,
                gist: None,
                title,
            });
        }
        Ok(result)
    })
}

fn canonical(raw: &str) -> Result<Vec<Value>> {
    let limits = Limits::default();
    ensure!(
        raw.len() <= limits.bytes.min(limits.working_bytes / 8),
        "Trae import exceeds byte budget"
    );
    let mut records = Vec::new();
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        ensure!(
            records.len() < limits.records,
            "Trae import exceeds record budget"
        );
        let value: Value = serde_json::from_str(line)?;
        ensure!(
            value.is_object() && value["data"].is_object(),
            "invalid canonical Trae record"
        );
        records.push(value);
    }
    let header = records.first().context("missing Trae header")?;
    ensure!(
        header["type"] == "trae_session" && header["version"] == 1,
        "unsupported Trae header"
    );
    runtime(header["runtime"].as_str().context("missing Trae product")?)?;
    let id = header["data"]["session_id"]
        .as_str()
        .context("missing Trae session identity")?;
    super::valid_id(id)?;
    for record in &records[1..] {
        ensure!(
            record["type"] == "trae_record" && record["session_id"] == id,
            "mixed or unsupported canonical Trae record"
        );
        ensure!(
            TABLES.contains(&record["table"].as_str().unwrap_or("")),
            "unsupported Trae import table"
        );
        for name in ["session_id", "chat_session_id"] {
            if let Some(owner) = record["data"].get(name) {
                ensure!(owner == id, "mixed Trae record ownership");
            }
        }
    }
    Ok(records)
}
fn identity_field(key: &str) -> bool {
    key == "id"
        || key.ends_with("_id")
            && !matches!(
                key,
                "agent_id" | "project_id" | "last_real_project_id" | "model_id" | "provider_id"
            )
}
fn json_field(key: &str) -> bool {
    matches!(
        key,
        "content"
            | "messages"
            | "context"
            | "extra"
            | "additional_context"
            | "user_message_context"
    )
}
fn collect_ids(value: &Value, key: &str, ids: &mut BTreeSet<String>, depth: usize) -> Result<()> {
    ensure!(depth <= 64, "Trae JSON nesting exceeds budget");
    if key == "params" {
        return Ok(());
    }
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                collect_ids(v, k, ids, depth + 1)?;
            }
        }
        Value::Array(array) => {
            for v in array {
                collect_ids(v, key, ids, depth + 1)?;
            }
        }
        Value::String(text) if identity_field(key) && super::valid_id(text).is_ok() => {
            ids.insert(text.clone());
        }
        Value::String(text) if json_field(key) => {
            if let Ok(decoded) = serde_json::from_str::<Value>(text) {
                collect_ids(&decoded, "", ids, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}
fn remap(value: &mut Value, key: &str, ids: &BTreeMap<String, String>, depth: usize) -> Result<()> {
    ensure!(depth <= 64, "Trae JSON nesting exceeds budget");
    if key == "params" {
        return Ok(());
    }
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                remap(v, k, ids, depth + 1)?;
            }
        }
        Value::Array(array) => {
            for v in array {
                remap(v, key, ids, depth + 1)?;
            }
        }
        Value::String(text) if identity_field(key) || key.ends_with("_ids") => {
            if let Some(new) = ids.get(text) {
                *text = new.clone();
            }
        }
        Value::String(text) if json_field(key) => {
            if let Ok(mut decoded) = serde_json::from_str::<Value>(text) {
                remap(&mut decoded, "", ids, depth + 1)?;
                *text = serde_json::to_string(&decoded)?;
            }
        }
        _ => {}
    }
    Ok(())
}
pub(super) fn localize(raw: &str, new_id: &str, cwd: &Path) -> Result<String> {
    super::valid_id(new_id)?;
    ensure!(cwd.is_absolute(), "Trae project must be absolute");
    let mut records = canonical(raw)?;
    let old = records[0]["data"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    if old != new_id {
        let mut identities = BTreeSet::new();
        for record in &records {
            collect_ids(&record["data"], "", &mut identities, 0)?;
        }
        let mut mapping: BTreeMap<String, String> = identities
            .into_iter()
            .map(|id| {
                let new = hex::encode(&Sha256::digest(format!("trae:{new_id}:{id}"))[..12]);
                (id, new)
            })
            .collect();
        mapping.insert(old, new_id.into());
        for record in &mut records {
            remap(&mut record["data"], "", &mapping, 0)?;
        }
    }
    records[0]["cwd"] = json!(cwd.to_str().context("Trae project path must be UTF-8")?);
    for record in &mut records[1..] {
        record["session_id"] = json!(new_id);
    }
    let mut out = String::new();
    for value in records {
        out.push_str(&serde_json::to_string(&value)?);
        out.push('\n');
    }
    Ok(out)
}
fn nonempty(value: &Value) -> bool {
    !match value {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_i64() == Some(0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}
fn validate_content(value: &Value, key: &str, depth: usize) -> Result<()> {
    ensure!(depth <= 64, "Trae JSON nesting exceeds budget");
    if [
        "reference",
        "attachment",
        "snapshot",
        "checkpoint",
        "worktree",
        "remote",
        "resource",
        "file_path",
        "workspace_folder",
        "command_execution",
        "model_config",
        "connection",
        "credential",
        "api_key",
        "server_task_id",
        "model_settings",
        "provider_config",
        "connection_config",
        "access_token",
        "secret",
    ]
    .iter()
    .any(|s| key.contains(s))
    {
        ensure!(
            !nonempty(value),
            "Trae import contains unsupported external resource or worktree references"
        );
    }
    if matches!(
        key,
        "function_calls" | "reasoning_content" | "parent_agent_run_ids"
    ) {
        ensure!(
            !nonempty(value),
            "Trae native installation cannot restore opaque reasoning or execution context"
        );
    }
    if value["type"] == "image" {
        ensure!(
            value.as_object().is_some_and(|m| m
                .keys()
                .all(|k| matches!(k.as_str(), "type" | "image_id" | "source"))),
            "unsupported native image fields"
        );
        super::media::image(value)?;
        super::media::registered_resource(
            value["image_id"]
                .as_str()
                .context("missing image resource")?,
        )?;
        return Ok(());
    }
    if value["type"] == "image_url" {
        ensure!(
            value.as_object().is_some_and(|m| m.len() == 2)
                && value["image_url"].as_object().is_some_and(|m| m.len() == 1),
            "unsupported native model image fields"
        );
        super::media::registered_resource(
            value["image_url"]["url"]
                .as_str()
                .context("missing model image resource")?,
        )?;
        return Ok(());
    }
    if key == "function_call" && !value.is_null() {
        return super::restore::validate_model_call(value);
    }
    if key == "tool_call_info" && !value.is_null() {
        let map = value.as_object().context("invalid Trae tool record")?;
        ensure!(
            map.keys().all(|key| matches!(
                key.as_str(),
                "id" | "name"
                    | "params"
                    | "result"
                    | "meta"
                    | "already_emitted_generating_event"
                    | "already_emitted_run_event"
            )),
            "unsupported Trae tool record fields"
        );
        for (field, child) in map {
            // Historical arguments are data, not resource handles used by the installer.
            if field != "params" {
                validate_content(child, field, depth + 1)?;
            }
        }
        return Ok(());
    }
    match value {
        Value::Object(map) => {
            if key == "plan_item" && nonempty(&value["tool_call_info"]["name"]) {
                ensure!(
                    value["agent_status"]["status"] == "completed",
                    "Trae restoration cannot resume an in-progress tool execution"
                );
            }
            if let Some(kind) = map.get("type").and_then(Value::as_str) {
                ensure!(
                    matches!(kind, "text" | "plan_item" | "function"),
                    "Trae native installation contains unsupported content"
                );
            }
            if let Some(role) = map.get("role").and_then(Value::as_str) {
                ensure!(
                    matches!(role, "user" | "assistant" | "tool"),
                    "Trae import contains non-text model history"
                );
            }
            for (k, v) in map {
                validate_content(v, k, depth + 1)?;
            }
        }
        Value::Array(array) => {
            for v in array {
                validate_content(v, key, depth + 1)?;
            }
        }
        Value::String(s)
            if json_field(key) && !s.is_empty() && (s.starts_with('{') || s.starts_with('[')) =>
        {
            let decoded: Value =
                serde_json::from_str(s).context("invalid Trae structured content")?;
            validate_content(&decoded, "", depth + 1)?;
        }
        _ => {}
    }
    Ok(())
}
fn validate_graph(records: &[Value]) -> Result<()> {
    let mut definitions: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for record in &records[1..] {
        let table = record["table"].as_str().unwrap();
        let field = match table {
            "chat_message" => "message_id",
            "task" => "task_id",
            "agent_run" => "agent_run_id",
            "chat_turn" => "turn_id",
            "chat_requirement" => "requirement_id",
            "history_v2" => "history_v2_id",
            _ => continue,
        };
        let id = record["data"][field]
            .as_str()
            .context("missing Trae native record identity")?;
        super::valid_id(id)?;
        ensure!(
            definitions.entry(field).or_default().insert(id.into()),
            "duplicate Trae native identity"
        );
    }
    let messages = definitions
        .get("message_id")
        .context("Trae history has no messages")?;
    let mut content = BTreeSet::new();
    for record in &records[1..] {
        let table = record["table"].as_str().unwrap();
        let row = &record["data"];
        for (key, value) in row.as_object().unwrap() {
            if !nonempty(value)
                || !identity_field(key)
                || key == "id"
                || matches!(key.as_str(), "session_id" | "chat_session_id")
            {
                continue;
            }
            let target = match key.as_str() {
                "message_id" | "reply_to_message_id" | "response_message_id" => "message_id",
                "parent_agent_run_id" => "agent_run_id",
                "parent_session_id" => {
                    bail!("Trae parent session cannot be installed independently")
                }
                k => k,
            };
            if let Some(set) = definitions.get(target) {
                ensure!(
                    value.as_str().is_some_and(|v| set.contains(v)),
                    "dangling Trae native relationship: {key}"
                );
            } else {
                bail!("unsupported or dangling Trae native relationship: {key}");
            }
        }
        if matches!(table, "chat_message_general" | "chat_message_task") {
            let mid = row["message_id"]
                .as_str()
                .context("missing Trae message content owner")?;
            ensure!(
                messages.contains(mid) && content.insert(mid),
                "duplicate or orphan Trae message content"
            );
        }
        if table == "chat_message" {
            ensure!(
                matches!(row["message_role"].as_str(), Some("user" | "assistant"))
                    && row["message_index"].as_i64().is_some(),
                "unsupported Trae message"
            );
        }
    }
    ensure!(
        messages.len() == content.len(),
        "Trae history has missing message content"
    );
    Ok(())
}
fn require_stopped(product: &str) -> Result<()> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-axo", "comm="])
        .output()
        .context("cannot inspect Trae process state")?;
    ensure!(
        output.status.success(),
        "cannot establish that Trae is stopped"
    );
    stopped_output(
        product,
        std::str::from_utf8(&output.stdout).context("invalid process listing")?,
    )
}
fn stopped_output(product: &str, output: &str) -> Result<()> {
    let app = if product == "trae" { "Trae" } else { "Trae CN" };
    let marker = format!("/{app}.app/");
    ensure!(
        !output.lines().any(|line| line.contains(&marker)),
        "{app} is running; quit the application before installing history"
    );
    Ok(())
}
fn sql_value(value: &Value) -> Result<SqlValue> {
    Ok(match value {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                SqlValue::Integer(i)
            } else {
                SqlValue::Real(n.as_f64().context("invalid Trae number")?)
            }
        }
        Value::String(s) => SqlValue::Text(s.clone()),
        Value::Object(map) if map.len() == 1 && map.contains_key("$sqlite_blob_hex") => {
            SqlValue::Blob(hex::decode(
                map["$sqlite_blob_hex"]
                    .as_str()
                    .context("invalid SQLite blob")?,
            )?)
        }
        _ => bail!("Trae SQL fields must preserve native scalar encoding"),
    })
}
fn insert(con: &Connection, table: &str, row: &Value) -> Result<()> {
    let cols = columns(con, table)?;
    ensure!(
        !cols.is_empty(),
        "Trae target lacks required table: {table}"
    );
    let map = row.as_object().context("invalid Trae row")?;
    let mut names = Vec::new();
    let mut values = Vec::new();
    for (name, value) in map {
        let col = cols
            .iter()
            .find(|c| c.name == *name)
            .with_context(|| format!("Trae target lacks imported column: {table}.{name}"))?;
        if col.pk && col.kind.eq_ignore_ascii_case("INTEGER") {
            continue;
        }
        names.push(quote(name));
        values.push(sql_value(value)?);
    }
    for col in &cols {
        if !map.contains_key(&col.name) && col.required && !col.defaulted && !col.pk {
            names.push(quote(&col.name));
            values.push(
                if col.kind.to_ascii_uppercase().contains("INT")
                    || col.kind.eq_ignore_ascii_case("BOOLEAN")
                {
                    SqlValue::Integer(0)
                } else {
                    SqlValue::Text(String::new())
                },
            );
        }
    }
    ensure!(!names.is_empty(), "empty Trae native row");
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        quote(table),
        names.join(","),
        vec!["?"; values.len()].join(",")
    );
    con.execute(&sql, rusqlite::params_from_iter(values))?;
    Ok(())
}
fn preserve_business_rows(con: &Connection, original: &Path) -> Result<()> {
    con.execute(
        "ATTACH DATABASE ? AS original",
        [original.to_str().context("invalid isolated path")?],
    )?;
    let mut stmt = con.prepare("SELECT name FROM original.sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'fts_%'")?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for name in names {
        let name = quote(&name);
        let missing: bool = con.query_row(
            &format!(
                "SELECT EXISTS(SELECT * FROM original.{name} EXCEPT SELECT * FROM main.{name})"
            ),
            [],
            |r| r.get(0),
        )?;
        ensure!(
            !missing,
            "Trae installation would change an existing business row"
        );
    }
    drop(stmt);
    con.execute_batch("DETACH DATABASE original")?;
    Ok(())
}
pub(super) fn image_rows(product: &str, raw: &str, cwd: &Path) -> Result<()> {
    image_target(product, cwd)?;
    let path = database(product)?;
    let key = key(product)?;
    let capture = Capture::open(&path, &key, Limits::default())?;
    let mut records = canonical(raw)?;
    let project_columns = columns(&capture.con, "project")?;
    let condition = if has(&project_columns, "deleted_at") {
        " AND (deleted_at IS NULL OR deleted_at=0)"
    } else {
        ""
    };
    let project: String = capture.con.query_row(
        &format!("SELECT project_id FROM project WHERE absolute_path=?{condition}"),
        [cwd.to_str().context("project must be UTF-8")?],
        |r| r.get(0),
    )?;
    for record in &records {
        validate_content(&record["data"], "", 0)?;
    }
    validate_graph(&records)?;
    super::restore::validate_tool_history(&records)?;
    super::restore::validate_image_history(&records)?;
    let session_columns = columns(&capture.con, "chat_session")?;
    if has(&session_columns, "project_id") {
        records[0]["data"]["project_id"] = json!(project);
    }
    if has(&session_columns, "context") {
        records[0]["data"]["context"]=json!(json!({"last_real_project_id":project,"has_remote_counterpart":false,"is_worktree":false}).to_string());
    }

    let staged = capture.dir.path().join("preflight.db");
    fs::copy(capture.dir.path().join("plain.db"), &staged)?;
    let con = Connection::open(&staged)?;
    con.execute_batch("PRAGMA journal_mode=DELETE; BEGIN IMMEDIATE;")?;
    for record in &records {
        let table = if record["type"] == "trae_session" {
            "chat_session"
        } else {
            record["table"].as_str().context("missing native table")?
        };
        insert(&con, table, &record["data"])?;
    }
    insert(
        &con,
        "session_project",
        &json!({"session_id":records[0]["data"]["session_id"],"project_id":project}),
    )?;
    integrity(&con)?;
    con.execute_batch("ROLLBACK")?;
    Ok(())
}

pub(super) fn image_target(product: &str, cwd: &Path) -> Result<()> {
    runtime(product)?;
    require_stopped(product)?;
    let path = database(product)?;
    let key = key(product)?;
    let capture = Capture::open(&path, &key, Limits::default())?;
    let pcols = columns(&capture.con, "project")?;
    let condition = if has(&pcols, "deleted_at") {
        " AND (deleted_at IS NULL OR deleted_at=0)"
    } else {
        ""
    };
    let n: i64 = capture.con.query_row(
        &format!("SELECT count(*) FROM project WHERE absolute_path=?{condition}"),
        [cwd.to_str().context("project must be UTF-8")?],
        |r| r.get(0),
    )?;
    ensure!(
        n == 1,
        "Trae native project is missing or ambiguous; open the project in Trae first, then quit and retry"
    );
    Ok(())
}

pub(super) fn install(product: &str, raw: &str, new_id: &str, cwd: &Path) -> Result<PathBuf> {
    let path = database(product)?;
    let key = key(product)?;
    install_at(product, raw, new_id, cwd, &path, &key, || {
        require_stopped(product)
    })
}
fn install_at(
    product: &str,
    raw: &str,
    new_id: &str,
    cwd: &Path,
    path: &Path,
    key: &[u8; 32],
    stopped: impl Fn() -> Result<()>,
) -> Result<PathBuf> {
    runtime(product)?;
    super::valid_id(new_id)?;
    let mut records = canonical(&localize(raw, new_id, cwd)?)?;
    for record in &records {
        validate_content(&record["data"], "", 0)?;
    }
    validate_graph(&records)?;
    super::restore::validate_tool_history(&records)?;
    super::restore::validate_image_history(&records)?;
    super::parse(&localize(raw, new_id, cwd)?, product)?;
    stopped()?;
    regular(path)?;
    let root = path.parent().context("Trae data directory unavailable")?;
    let lock_path = root.join(".agit-install.lock");
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let lock = options.open(&lock_path)?;
    ensure!(lock.metadata()?.is_file(), "invalid Trae coordination lock");
    fs2::FileExt::try_lock_exclusive(&lock).context("another Trae installation is in progress")?;
    stopped()?;
    let limits = Limits::default();
    let capture = Capture::open(path, key, limits)?;
    let exists: bool = capture.con.query_row(
        "SELECT EXISTS(SELECT 1 FROM chat_session WHERE session_id=?)",
        [new_id],
        |r| r.get(0),
    )?;
    ensure!(
        !exists,
        "Trae target session ID already exists; refusing overwrite"
    );
    let pcols = columns(&capture.con, "project")?;
    let condition = if has(&pcols, "deleted_at") {
        " AND (deleted_at IS NULL OR deleted_at=0)"
    } else {
        ""
    };
    let mut stmt = capture.con.prepare(&format!(
        "SELECT project_id FROM project WHERE absolute_path=?{condition}"
    ))?;
    let projects = stmt
        .query_map([cwd.to_str().context("Trae project must be UTF-8")?], |r| {
            r.get::<_, String>(0)
        })?
        .take(2)
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        projects.len() == 1,
        "Trae native project is missing or ambiguous; open this project in Trae first, then quit Trae and retry"
    );
    drop(stmt);
    let pid = &projects[0];
    records[0]["runtime"] = json!(product);
    let scols = columns(&capture.con, "chat_session")?;
    if has(&scols, "project_id") {
        records[0]["data"]["project_id"] = json!(pid);
    }
    if has(&scols, "context") {
        records[0]["data"]["context"] = json!(
            json!({"last_real_project_id":pid,"has_remote_counterpart":false,"is_worktree":false})
                .to_string()
        );
    }
    let prepared = capture.dir.path().join("prepared.db");
    fs::copy(capture.dir.path().join("plain.db"), &prepared)?;
    let con = Connection::open(&prepared)?;
    con.execute_batch("PRAGMA journal_mode=DELETE; BEGIN IMMEDIATE;")?;
    insert(&con, "chat_session", &records[0]["data"])?;
    // Integer primary keys belong to the target database; only native text identities travel.
    for table in [
        "chat_message",
        "chat_message_general",
        "task",
        "agent_run",
        "chat_message_task",
        "chat_requirement",
        "chat_turn",
        "history_v2",
    ] {
        for record in &records[1..] {
            if record["table"] == table {
                insert(&con, table, &record["data"])?;
            }
        }
    }
    insert(
        &con,
        "session_project",
        &json!({"session_id":new_id,"project_id":pid}),
    )?;
    con.execute_batch("COMMIT")?;
    integrity(&con)?;
    preserve_business_rows(&con, &capture.dir.path().join("plain.db"))?;
    drop(con);
    let encrypted = capture.dir.path().join("encrypted.db");
    crypto::encrypt_to(&prepared, &encrypted, key, capture.cap)?;
    let check = capture.dir.path().join("verified.db");
    crypto::decrypt_to(&encrypted, None, &check, key, capture.cap)?;
    ensure!(
        digest(&prepared)? == digest(&check)?,
        "Trae encrypted replacement readback differs"
    );
    let check = sqlite_native::open(&check, limits)?;
    integrity(&check)?;
    session(&check, new_id, limits)?;
    drop(check);
    replace(&capture, &encrypted, &stopped)?;
    Ok(path.into())
}
fn sync_dir(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}
fn replace(capture: &Capture, encrypted: &Path, stopped: &impl Fn() -> Result<()>) -> Result<()> {
    let path = &capture.path;
    let root = path.parent().unwrap();
    let mut staged = tempfile::NamedTempFile::new_in(root)?;
    std::io::copy(&mut File::open(encrypted)?, &mut staged)?;
    staged.as_file().sync_all()?;
    let backup = tempfile::Builder::new()
        .prefix("agit-trae-backup-")
        .tempdir_in(root)?
        .keep();
    // Durable copies precede renames, so interrupted rollback still has recoverable originals.
    for suffix in SIDECARS {
        if capture.before[*suffix].is_some() {
            copy_private(
                &side(path, suffix),
                &backup.join(format!("database.db{suffix}")),
                capture.cap,
            )?;
        }
    }
    ensure!(
        state(&backup.join("database.db"), capture.cap)? == capture.before,
        "Trae backup verification failed"
    );
    sync_dir(&backup)?;
    sync_dir(root)?;
    stopped()?;
    capture.unchanged()?;
    let mut moved = Vec::new();
    let outcome = (|| -> Result<()> {
        for suffix in SIDECARS {
            if capture.before[*suffix].is_some() {
                fs::rename(
                    side(path, suffix),
                    backup.join(format!("original.db{suffix}")),
                )?;
                moved.push(*suffix);
            }
        }
        staged.persist_noclobber(path).map_err(|e| e.error)?;
        sync_dir(root)?;
        sync_dir(&backup)?;
        Ok(())
    })();
    if let Err(error) = outcome {
        let mut failures = Vec::new();
        for suffix in moved.into_iter().rev() {
            if let Err(e) = fs::rename(
                backup.join(format!("original.db{suffix}")),
                side(path, suffix),
            ) {
                failures.push(e.to_string());
            }
        }
        let _ = sync_dir(root);
        ensure!(
            failures.is_empty(),
            "Trae replacement and rollback failed; recover the durable backup at {}",
            backup.display()
        );
        return Err(error.context(format!(
            "Trae replacement rolled back; backup retained at {}",
            backup.display()
        )));
    }
    Ok(())
}

fn copy_private(source: &Path, target: &Path, cap: usize) -> Result<()> {
    regular(source)?;
    let (input, meta) = native::open_unchanged(source, |n| {
        if n <= cap {
            Ok(())
        } else {
            Err(Unavailable::BudgetExceeded)
        }
    })?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = options.open(target)?;
    let count = std::io::copy(&mut (&input).take(cap as u64 + 1), &mut output)?;
    ensure!(count <= cap as u64, Unavailable::BudgetExceeded);
    native::finish_unchanged(&input, source, &meta, count as usize)?;
    output.sync_all()?;
    Ok(())
}
fn digest(path: &Path) -> Result<[u8; 32]> {
    let mut input = File::open(path)?;
    let mut hash = crypto::FileDigest::new()?;
    let mut buf = [0; 8192];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n])?;
    }
    hash.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{Adapter, Event, EventKind, Session};
    use std::io::Write;
    const OLD: &str = "0123456789abcdef01234567";
    const NEW: &str = "abcdef0123456789abcdef01";
    fn sample() -> String {
        let s = Session {
            id: "source".into(),
            runtime: "claude-code".into(),
            cwd: None,
            events: vec![
                Event::text(EventKind::UserPrompt, "Remember a synthetic marker", None),
                Event::text(EventKind::AssistantReply, "Marker remembered", None),
            ],
        };
        let mut s = s;
        let mut call = Event::text(EventKind::ToolUse, "", None);
        call.tool = Some("Shell".into());
        s.events.insert(1, call);
        s.events.insert(
            2,
            Event::text(EventKind::ToolResult, "native tool output", None),
        );
        let mut details = crate::adapter::ToolDetails::default();
        details.insert(
            1,
            crate::adapter::ToolDetail {
                input: Some(json!({"command":"echo synthetic","session_id":OLD})),
                output: Some("native tool output".into()),
                error: false,
            },
        );
        let image=crate::adapter::UserImage{mime_type:"image/png".into(),data:"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC".into()};
        let digest = super::super::media::validate_user(&image).unwrap();
        details.insert_images(
            0,
            vec![
                crate::adapter::UserContent::Text("Remember a synthetic marker".into()),
                crate::adapter::UserContent::Image(image),
            ],
        );
        super::super::render_registered_images(
            &s,
            OLD,
            Path::new("/project"),
            "trae",
            &details,
            &BTreeMap::from([(digest, "bucket/i18n/account/image/content_png_1x1".into())]),
        )
        .unwrap()
    }
    fn fixture(root: &Path, raw: &str) -> PathBuf {
        let plain = root.join("initial.db");
        let con = Connection::open(&plain).unwrap();
        con.execute_batch("PRAGMA page_size=4096;").unwrap();
        let mut reserve: std::ffi::c_int = 80;
        let result = unsafe {
            rusqlite::ffi::sqlite3_file_control(
                con.handle(),
                c"main".as_ptr(),
                38,
                (&mut reserve as *mut std::ffi::c_int).cast(),
            )
        };
        assert_eq!(result, rusqlite::ffi::SQLITE_OK);
        let records = canonical(raw).unwrap();
        let mut schemas: BTreeMap<String, BTreeMap<String, &str>> = BTreeMap::new();
        for (n, record) in records.iter().enumerate() {
            let table = if n == 0 {
                "chat_session"
            } else {
                record["table"].as_str().unwrap()
            };
            let cols = schemas.entry(table.into()).or_default();
            for (k, v) in record["data"].as_object().unwrap() {
                cols.insert(k.clone(), if v.is_number() { "INTEGER" } else { "TEXT" });
            }
        }
        schemas
            .entry("chat_session".into())
            .or_default()
            .insert("project_id".into(), "TEXT");
        for (table, cols) in schemas {
            let fields = cols
                .into_iter()
                .map(|(name, kind)| format!("{} {kind}", quote(&name)))
                .collect::<Vec<_>>();
            con.execute_batch(&format!(
                "CREATE TABLE {} (id INTEGER PRIMARY KEY, {});",
                quote(&table),
                fields.join(",")
            ))
            .unwrap();
        }
        con.execute_batch("CREATE TABLE project(project_id TEXT PRIMARY KEY, absolute_path TEXT); CREATE TABLE session_project(id INTEGER PRIMARY KEY,session_id TEXT,project_id TEXT); INSERT INTO project VALUES('native-project','/project'); INSERT INTO chat_session(session_id,session_title) VALUES('existing','Keep this conversation'); INSERT INTO session_project(session_id,project_id) VALUES('existing','native-project');").unwrap();
        drop(con);
        let path = root.join("database.db");
        crypto::encrypt_to(&plain, &path, &[0x92; 32], SOURCE_BYTES).unwrap();
        path
    }
    #[test]
    fn stopped_import_preserves_other_sessions_and_remaps_text_history() {
        let root = tempfile::tempdir_in(fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let raw = sample();
        let path = fixture(root.path(), &raw);
        let key = [0x92; 32];
        let original = digest(&path).unwrap();
        assert!(
            install_at(
                "trae",
                &raw,
                NEW,
                Path::new("/project"),
                &path,
                &key,
                || bail!("running")
            )
            .is_err()
        );
        assert_eq!(digest(&path).unwrap(), original);
        let localized = localize(&raw, NEW, Path::new("/project")).unwrap();
        assert_eq!(
            localized,
            localize(&localized, NEW, Path::new("/project")).unwrap()
        );
        let mut identities = BTreeSet::new();
        for record in canonical(&localized).unwrap() {
            collect_ids(&record["data"], "", &mut identities, 0).unwrap();
        }
        assert!(!identities.contains(OLD));
        install_at(
            "trae",
            &localized,
            NEW,
            Path::new("/project"),
            &path,
            &key,
            || Ok(()),
        )
        .unwrap();
        let capture = Capture::open(&path, &key, Limits::default()).unwrap();
        let existing = session(&capture.con, "existing", Limits::default()).unwrap();
        assert_eq!(existing["session_title"], "Keep this conversation");
        let bytes = export(&capture.con, "trae", NEW, Limits::default()).unwrap();
        let parsed = super::super::parse(std::str::from_utf8(&bytes).unwrap(), "trae").unwrap();
        assert_eq!(parsed.session.id, NEW);
        assert_eq!(parsed.session.counts().tools, 1);
        let image_details = super::super::Trae.tool_details(
            std::str::from_utf8(&bytes).unwrap(),
            &parsed.session,
            true,
        );
        assert_eq!(image_details.images(0).len(), 2);
        let detail = super::super::Trae.tool_details(
            std::str::from_utf8(&bytes).unwrap(),
            &parsed.session,
            true,
        );
        let index = parsed
            .session
            .events
            .iter()
            .position(|e| e.kind == EventKind::ToolUse)
            .unwrap();
        assert_eq!(
            detail.get(index).unwrap().output.as_deref(),
            Some("native tool output")
        );
        assert_eq!(
            detail.get(index).unwrap().input.as_ref().unwrap()["session_id"],
            OLD
        );
        assert_eq!(
            parsed.session.events[0].text.as_deref(),
            Some("Remember a synthetic marker")
        );
        let rows = canonical(std::str::from_utf8(&bytes).unwrap()).unwrap();
        assert!(
            rows.iter()
                .filter(|v| v["table"] == "chat_message_general")
                .all(|v| v["visible"] == true)
        );
        assert!(
            install_at(
                "trae",
                &raw,
                NEW,
                Path::new("/project"),
                &path,
                &key,
                || Ok(())
            )
            .is_err()
        );
        let backups = fs::read_dir(root.path())
            .unwrap()
            .filter_map(|e| {
                let e = e.unwrap();
                e.file_name()
                    .to_string_lossy()
                    .starts_with("agit-trae-backup-")
                    .then_some(e.path())
            })
            .collect::<Vec<_>>();
        assert_eq!(backups.len(), 1);
        assert_eq!(digest(&backups[0].join("database.db")).unwrap(), original);
        let tiny = Limits {
            bytes: 16,
            ..Limits::default()
        };
        assert!(export(&capture.con, "trae", NEW, tiny).is_err());
        // A retained offline capture cannot become evidence for a changed source generation.
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"changed")
            .unwrap();
        assert!(capture.unchanged().is_err());
    }
    // A completed prefix must retain the native evidence needed to restore its tool calls.
    #[test]
    fn completed_tool_prefixes_restore_after_native_snapshot_ordering() {
        let session = Session {
            id: "source".into(),
            runtime: "pi".into(),
            cwd: None,
            events: vec![
                Event::text(EventKind::UserPrompt, "First tool request", None),
                Event {
                    tool: Some("Shell".into()),
                    ..Event::text(EventKind::ToolUse, "", None)
                },
                Event::text(EventKind::ToolResult, "first output", None),
                Event::text(EventKind::AssistantReply, "First reply", None),
                Event::text(EventKind::UserPrompt, "Second tool request", None),
                Event {
                    tool: Some("Shell".into()),
                    ..Event::text(EventKind::ToolUse, "", None)
                },
                Event::text(EventKind::ToolResult, "second output", None),
                Event::text(EventKind::AssistantReply, "Second reply", None),
            ],
        };
        let mut details = crate::adapter::ToolDetails::default();
        for (index, output) in [(1, "first output"), (5, "second output")] {
            details.insert(
                index,
                crate::adapter::ToolDetail {
                    input: Some(json!({"command":output})),
                    output: Some(output.into()),
                    error: false,
                },
            );
        }
        let root = tempfile::tempdir_in(fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        for product in ["trae", "trae-cn"] {
            let adapter = crate::adapter::get(product).unwrap();
            let raw = adapter
                .render_with(&session, OLD, Path::new("/project"), &details)
                .unwrap();
            let source = tempfile::tempdir_in(root.path()).unwrap();
            let path = fixture(source.path(), &raw);
            install_at(
                product,
                &raw,
                NEW,
                Path::new("/project"),
                &path,
                &[0x92; 32],
                || Ok(()),
            )
            .unwrap();
            let capture = Capture::open(&path, &[0x92; 32], Limits::default()).unwrap();
            let snapshot =
                String::from_utf8(export(&capture.con, product, NEW, Limits::default()).unwrap())
                    .unwrap();
            for sequence in [&raw, &snapshot] {
                let parsed = adapter.parse(sequence).unwrap();
                let ends: Vec<_> = parsed
                    .events
                    .iter()
                    .filter(|e| e.kind == EventKind::TurnEnd)
                    .collect();
                assert_eq!(ends.len(), 2);
                for (index, end) in ends.iter().enumerate() {
                    let prefix = sequence
                        .lines()
                        .take(end.line.unwrap() + 1)
                        .map(|line| format!("{line}\n"))
                        .collect::<String>();
                    #[cfg(feature = "cli")]
                    assert_eq!(
                        crate::commands::commit::completed_native_boundary(product, &prefix)
                            .unwrap(),
                        Some(prefix.len() as u64)
                    );
                    let records = canonical(&prefix).unwrap();
                    validate_graph(&records).unwrap();
                    super::super::restore::validate_tool_history(&records).unwrap();
                    assert_eq!(
                        crate::domain::turn::completed_count(&adapter.parse(&prefix).unwrap()),
                        index + 1
                    );
                    if index == 0 {
                        assert!(!prefix.contains("Second tool request"));
                    }
                    let destination = tempfile::tempdir_in(root.path()).unwrap();
                    let destination_path = fixture(destination.path(), &raw);
                    install_at(
                        product,
                        &prefix,
                        NEW,
                        Path::new("/project"),
                        &destination_path,
                        &[0x92; 32],
                        || Ok(()),
                    )
                    .unwrap();
                    let restored =
                        Capture::open(&destination_path, &[0x92; 32], Limits::default()).unwrap();
                    let restored = String::from_utf8(
                        export(&restored.con, product, NEW, Limits::default()).unwrap(),
                    )
                    .unwrap();
                    let parsed = adapter.parse(&restored).unwrap();
                    assert_eq!(parsed.counts().prompts, index + 1);
                    assert_eq!(parsed.counts().tools, index + 1);
                    let actual = adapter.tool_details(&restored, &parsed, true);
                    let outputs: Vec<_> = parsed
                        .events
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| e.kind == EventKind::ToolUse)
                        .map(|(n, _)| {
                            let detail = actual.get(n).unwrap();
                            let output = detail.output.as_deref().unwrap();
                            assert_eq!(detail.input.as_ref().unwrap()["command"], output);
                            output
                        })
                        .collect();
                    assert_eq!(outputs, &["first output", "second output"][..index + 1]);
                }
            }
        }
    }
    #[test]
    fn import_rejects_external_authority_and_cross_session_ownership() {
        let mut records = canonical(&sample()).unwrap();
        records[0]["data"]["context"] = json!(json!({"is_worktree":true}).to_string());
        assert!(validate_content(&records[0]["data"], "", 0).is_err());
        records[0]["data"]["context"] = json!(json!({"api_key":"synthetic-private"}).to_string());
        assert!(validate_content(&records[0]["data"], "", 0).is_err());
        records[1]["session_id"] = json!(NEW);
        let raw = records.iter().map(|v| format!("{v}\n")).collect::<String>();
        assert!(canonical(&raw).is_err());
        assert!(stopped_output("trae", "/Applications/Trae.app/Contents/MacOS/Trae\n").is_err());
        assert!(
            stopped_output("trae", "/Applications/Trae CN.app/Contents/MacOS/Trae CN\n").is_ok()
        );
    }
    #[test]
    fn reused_capture_revalidates_source_and_key_and_never_serves_deleted_data() {
        let root = tempfile::tempdir_in(fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        let path = fixture(root.path(), &sample());
        let limits = Limits::default();
        let first = with_capture_at(&path, Zeroizing::new([0x92; 32]), limits, |capture| {
            Ok(capture.dir.path().to_owned())
        })
        .unwrap();
        let second = with_capture_at(&path, Zeroizing::new([0x92; 32]), limits, |capture| {
            Ok(capture.dir.path().to_owned())
        })
        .unwrap();
        assert_eq!(first, second);
        assert!(with_capture_at(&path, Zeroizing::new([0x93; 32]), limits, |_| Ok(())).is_err());
        assert!(!first.exists());
        let third = with_capture_at(&path, Zeroizing::new([0x92; 32]), limits, |capture| {
            Ok(capture.dir.path().to_owned())
        })
        .unwrap();
        assert_ne!(first, third);
        let plain = root.path().join("initial.db");
        {
            let con =
                Connection::open_with_flags(&plain, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
                    .unwrap();
            con.execute(
                "UPDATE chat_session SET session_title=? WHERE session_id=?",
                ["Updated title", "existing"],
            )
            .unwrap();
        }
        let replacement = root.path().join("replacement.db");
        crypto::encrypt_to(&plain, &replacement, &[0x92; 32], SOURCE_BYTES).unwrap();
        fs::rename(replacement, &path).unwrap();
        let updated = with_capture_at(&path, Zeroizing::new([0x92; 32]), limits, |capture| {
            Ok((
                capture.dir.path().to_owned(),
                session(&capture.con, "existing", limits)?,
            ))
        })
        .unwrap();
        assert!(!third.exists());
        assert_ne!(updated.0, third);
        assert_eq!(updated.1["session_title"], "Updated title");
        fs::remove_file(&path).unwrap();
        assert!(with_capture_at(&path, Zeroizing::new([0x92; 32]), limits, |_| Ok(())).is_err());
        assert!(!updated.0.exists());
    }
}
