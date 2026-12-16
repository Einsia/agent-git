//! Data-only packaging validates ownership before publishing an immutable local carrier.

use super::{DoubaoWork, native_role};
use crate::Result;
use crate::adapter::{Adapter, native_snapshot};
use anyhow::{Context, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

mod api_projection;

const FORMAT: &str = "agentgit-doubao-work-v1";
const MAX_MANIFEST: usize = 1024 * 1024;

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Scope {
    product: String,
    source_instance: String,
    account_scope: String,
    conversation_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: String,
    value_codec: String,
    application_version: String,
    observed_at: String,
    scope: Scope,
    coverage: Coverage,
    files: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Coverage {
    main_pagination: String,
    lazy_bodies: String,
    trajectory: String,
    resources: String,
    threads: String,
    uploaded_attachments: String,
    environment: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    kind: String,
    bytes: usize,
    sha256: String,
    #[serde(default)]
    owner_message_id: Option<String>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    reference: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    scope: Scope,
    pages: Vec<Page>,
    messages: Vec<Value>,
    resolved_bodies: Vec<Resolved>,
    terminal_message_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    cursor: String,
    next_cursor: Option<String>,
    has_more: bool,
    message_ids: Vec<String>,
    raw: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resolved {
    message_id: String,
    conversation_id: String,
    completed: bool,
    raw: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Trajectory {
    scope: Scope,
    agent_id: String,
    records: Vec<Value>,
}

/// Only validation can construct a materializable observation.
pub struct Observation {
    pub id: String,
    pub raw: String,
    pub coverage: Value,
    digest: String,
}

pub(super) fn carrier_path(id: &str) -> Result<PathBuf> {
    ensure!(
        id.len() == 71
            && id.starts_with("doubao-")
            && id[7..]
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "invalid Doubao observation identity"
    );
    Ok(crate::infra::config::agit_home()?
        .join("sources/doubao-work")
        .join(format!("{id}.jsonl")))
}

impl Observation {
    pub fn materialize(&self) -> Result<PathBuf> {
        ensure!(
            hash(self.raw.as_bytes()) == self.digest,
            "Doubao observation changed after validation"
        );
        ensure!(
            DoubaoWork.parse(&self.raw)?.id == self.id,
            "Doubao observation identity changed after validation"
        );
        let path = carrier_path(&self.id)?;
        self.materialize_at(&path)?;
        Ok(path)
    }

    pub(super) fn materialize_at(&self, path: &Path) -> Result<()> {
        ensure!(
            hash(self.raw.as_bytes()) == self.digest,
            "Doubao observation changed after validation"
        );
        let parent = path.parent().context("Doubao carrier has no directory")?;
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(self.raw.as_bytes())?;
        temporary.as_file().sync_all()?;
        if let Err(error) = temporary.persist_noclobber(path) {
            ensure!(
                error.error.kind() == std::io::ErrorKind::AlreadyExists,
                "cannot publish Doubao observation"
            );
            let existing =
                native_snapshot::read_file_bytes(path, native_snapshot::Limits::default())?;
            ensure!(
                existing == self.raw.as_bytes(),
                "existing Doubao observation differs from validated bytes"
            );
        }
        Ok(())
    }
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn read_entry(root: &Path, name: &str, limit: usize) -> Result<Vec<u8>> {
    ensure!(
        !name.is_empty()
            && !name.contains(['\\', ':', '\0'])
            && name
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != ".."),
        "unsafe Doubao bundle path"
    );
    let relative = Path::new(name);
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_))),
        "unsafe Doubao bundle path"
    );
    ensure!(
        std::fs::symlink_metadata(root)?.is_dir(),
        "Doubao bundle root must be a directory without links"
    );
    #[cfg(unix)]
    {
        read_entry_unix(root, relative, limit)
    }
    #[cfg(not(unix))]
    {
        let mut path = root.to_path_buf();
        for component in relative.components() {
            path.push(component);
            let metadata = std::fs::symlink_metadata(&path)?;
            ensure!(
                !metadata.file_type().is_symlink(),
                "Doubao bundle contains a link"
            );
        }
        let canonical_root = root.canonicalize()?;
        ensure!(
            path.canonicalize()?.starts_with(&canonical_root),
            "Doubao bundle path escapes its root"
        );
        let bytes = native_snapshot::read_file_bytes(
            &path,
            native_snapshot::Limits {
                bytes: limit,
                ..Default::default()
            },
        )?;
        ensure!(
            path.canonicalize()?.starts_with(canonical_root),
            "Doubao bundle changed during read"
        );
        Ok(bytes)
    }
}

#[cfg(unix)]
fn read_entry_unix(root: &Path, relative: &Path, limit: usize) -> Result<Vec<u8>> {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut handle = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root)?;
    let parts: Vec<_> = relative.components().collect();
    for (index, part) in parts.iter().enumerate() {
        let name = CString::new(part.as_os_str().as_bytes())?;
        let directory = index + 1 < parts.len();
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if directory { libc::O_DIRECTORY } else { 0 };
        // SAFETY: the directory handle and NUL-terminated component stay alive for this call.
        let descriptor = unsafe { libc::openat(handle.as_raw_fd(), name.as_ptr(), flags) };
        ensure!(
            descriptor >= 0,
            "Doubao bundle component cannot be opened without following links"
        );
        // SAFETY: openat returned a fresh owned descriptor.
        handle = unsafe { std::fs::File::from_raw_fd(descriptor) };
    }
    let before = handle.metadata()?;
    ensure!(
        before.is_file() && before.nlink() == 1 && before.len() <= limit as u64,
        "Doubao bundle entry is linked, non-regular or exceeds its budget"
    );
    let mut bytes = Vec::new();
    (&handle).take(limit as u64 + 1).read_to_end(&mut bytes)?;
    let after = handle.metadata()?;
    ensure!(
        bytes.len() <= limit
            && bytes.len() as u64 == before.len()
            && before.len() == after.len()
            && before.mtime() == after.mtime()
            && before.mtime_nsec() == after.mtime_nsec()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec(),
        "Doubao bundle changed during read"
    );
    Ok(bytes)
}

fn wrapper(kind: &str, id: &str, raw: Value) -> Value {
    json!({"kind":kind, "session_id":id, "raw":raw})
}

fn append(raw: &mut String, record: &Value) -> Result<()> {
    let line = serde_json::to_string(record)?;
    ensure!(
        raw.len().saturating_add(line.len()).saturating_add(1) <= native_snapshot::MAX_NATIVE_BYTES,
        "Doubao canonical carrier exceeds the byte budget"
    );
    raw.push_str(&line);
    raw.push('\n');
    Ok(())
}

fn validate_pages(history: &History) -> Result<BTreeSet<String>> {
    ensure!(
        !history.pages.is_empty() && history.pages.len() <= native_snapshot::MAX_NATIVE_RECORDS,
        "Doubao main pagination is missing or exceeds its budget"
    );
    let mut cursors = BTreeSet::new();
    let mut ids = BTreeSet::new();
    for (index, page) in history.pages.iter().enumerate() {
        ensure!(
            cursors.insert(&page.cursor),
            "Doubao main pagination repeats a cursor"
        );
        ensure!(page.raw.is_object(), "Doubao page observation is missing");
        if page.has_more {
            let next = page
                .next_cursor
                .as_deref()
                .context("Doubao main pagination has no next cursor")?;
            ensure!(
                next != page.cursor
                    && history
                        .pages
                        .get(index + 1)
                        .is_some_and(|page| page.cursor == next),
                "Doubao main pagination does not advance"
            );
        } else {
            ensure!(
                index + 1 == history.pages.len() && page.next_cursor.is_none(),
                "Doubao main pagination ends inconsistently"
            );
        }
        for id in &page.message_ids {
            ids.insert(id.clone());
        }
    }
    ensure!(
        !history.pages.last().unwrap().has_more,
        "Doubao main pagination is incomplete"
    );
    Ok(ids)
}

fn validate_history<'a>(
    history: &'a History,
    scope: &Scope,
) -> Result<BTreeMap<String, &'a Value>> {
    ensure!(
        &history.scope == scope,
        "Doubao main history scope mismatch"
    );
    ensure!(
        history.messages.len() <= native_snapshot::MAX_NATIVE_RECORDS,
        "Doubao main history exceeds the record budget"
    );
    let page_ids = validate_pages(history)?;
    let mut messages = BTreeMap::new();
    let mut prior = None;
    for message in &history.messages {
        ensure!(
            message["conversation_id"].as_str() == Some(&scope.conversation_id),
            "Doubao message scope mismatch"
        );
        let id = message["message_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("Doubao message has no identity")?;
        let index = message["index_in_conv"]
            .as_str()
            .context("Doubao native order must be a decimal string")?;
        ensure!(
            !index.is_empty() && index.bytes().all(|c| c.is_ascii_digit()),
            "invalid Doubao native order"
        );
        let index = index
            .parse::<u128>()
            .context("Doubao native order exceeds supported precision")?;
        ensure!(
            prior.is_none_or(|prior| prior < index),
            "Doubao native order is not strictly increasing"
        );
        prior = Some(index);
        ensure!(
            messages.insert(id.to_owned(), message).is_none(),
            "duplicate Doubao message identity"
        );
        ensure!(
            message["content_block"].is_array(),
            "Doubao message has no structured body"
        );
    }
    ensure!(
        messages.keys().cloned().collect::<BTreeSet<_>>() == page_ids,
        "Doubao pages and visible messages disagree"
    );
    let mut resolved = BTreeMap::new();
    for body in &history.resolved_bodies {
        ensure!(
            body.conversation_id == scope.conversation_id && body.completed,
            "Doubao lazy body is incomplete or has conflicting ownership"
        );
        let message = messages
            .get(&body.message_id)
            .context("Doubao lazy body has no main message")?;
        ensure!(
            body.raw == **message && message["lazy"] == true,
            "Doubao lazy body does not match its main message"
        );
        ensure!(
            resolved.insert(&body.message_id, body).is_none(),
            "duplicate Doubao lazy body"
        );
    }
    for (id, message) in &messages {
        ensure!(
            message["lazy"] != true || resolved.contains_key(id),
            "Doubao main message has an unresolved lazy body"
        );
    }
    let mut terminals = BTreeSet::new();
    for id in &history.terminal_message_ids {
        let message = messages
            .get(id)
            .context("Doubao completion has no main message")?;
        ensure!(
            native_role(message) == Some("assistant") && message["is_finish"] == true,
            "Doubao completion lacks terminal evidence"
        );
        ensure!(terminals.insert(id), "duplicate Doubao terminal identity");
    }
    Ok(messages)
}

fn validate_resource(
    entry: &Entry,
    bytes: &[u8],
    messages: &BTreeMap<String, &Value>,
) -> Result<()> {
    let owner = entry
        .owner_message_id
        .as_ref()
        .and_then(|id| messages.get(id))
        .context("Doubao resource has no main-message owner")?;
    let reference = entry
        .reference
        .as_deref()
        .filter(|value| !value.is_empty())
        .context("Doubao resource has no owner reference")?;
    ensure!(
        owner["resource_refs"]
            .as_array()
            .is_some_and(|references| references
                .iter()
                .any(|value| value.as_str() == Some(reference))),
        "Doubao resource reference does not belong to its owner"
    );
    let valid = match entry.media_type.as_deref() {
        Some("text/plain" | "text/markdown") => std::str::from_utf8(bytes).is_ok(),
        Some("image/png") => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        Some("image/jpeg") => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        _ => false,
    };
    ensure!(
        valid,
        "Doubao resource type is unsupported or conflicts with its bytes"
    );
    Ok(())
}

/// This is an explicit local read; discovery never calls it or starts the application.
pub fn load_bundle(root: &Path) -> Result<Observation> {
    let manifest_bytes = read_entry(root, "manifest.json", MAX_MANIFEST)?;
    let manifest_value: Value = serde_json::from_slice(&manifest_bytes)
        .map_err(|_| anyhow::anyhow!("invalid Doubao manifest JSON"))?;
    if manifest_value["format"] == api_projection::FORMAT {
        return api_projection::load(root, manifest_bytes, manifest_value);
    }
    let manifest: Manifest = serde_json::from_value(manifest_value.clone())
        .map_err(|_| anyhow::anyhow!("unsupported Doubao manifest schema"))?;
    ensure!(
        manifest.format == FORMAT && manifest.value_codec == "json",
        "unsupported Doubao format or value codec"
    );
    ensure!(
        manifest.scope.product == "doubao-work"
            && [
                &manifest.scope.source_instance,
                &manifest.scope.account_scope,
                &manifest.scope.conversation_id,
                &manifest.application_version,
                &manifest.observed_at
            ]
            .iter()
            .all(|value| !value.is_empty()),
        "Doubao source provenance is incomplete"
    );
    ensure!(
        manifest.coverage.main_pagination == "complete"
            && manifest.coverage.lazy_bodies == "complete",
        "Doubao main history coverage is incomplete"
    );
    ensure!(
        manifest.coverage.threads == "not_captured"
            && manifest.coverage.uploaded_attachments == "not_captured"
            && manifest.coverage.environment == "not_captured",
        "unsupported Doubao coverage claim"
    );
    ensure!(
        ["included", "absent", "not_captured"].contains(&manifest.coverage.trajectory.as_str())
            && ["included", "not_captured"].contains(&manifest.coverage.resources.as_str()),
        "unsupported Doubao optional coverage state"
    );
    ensure!(
        !manifest.files.is_empty() && manifest.files.len() <= 4096,
        "Doubao file inventory is missing or exceeds its budget"
    );
    let mut total = manifest_bytes.len();
    let mut files = BTreeMap::new();
    for entry in &manifest.files {
        ensure!(
            ["history", "trajectory", "resource", "diagnostic"].contains(&entry.kind.as_str()),
            "unsupported mandatory Doubao file kind"
        );
        ensure!(
            entry.path != "manifest.json" && !files.contains_key(&entry.path),
            "duplicate Doubao bundle entry"
        );
        total = total
            .checked_add(entry.bytes)
            .context("Doubao bundle size overflow")?;
        ensure!(
            total <= native_snapshot::MAX_NATIVE_BYTES,
            "Doubao bundle exceeds the byte budget"
        );
        let bytes = read_entry(root, &entry.path, entry.bytes)?;
        ensure!(
            bytes.len() == entry.bytes && hash(&bytes) == entry.sha256,
            "Doubao file size or digest mismatch"
        );
        files.insert(entry.path.clone(), bytes);
    }
    let history_entries: Vec<_> = manifest
        .files
        .iter()
        .filter(|entry| entry.kind == "history")
        .collect();
    ensure!(
        history_entries.len() == 1,
        "Doubao bundle requires one main history"
    );
    let history: History = serde_json::from_slice(&files[&history_entries[0].path])
        .map_err(|_| anyhow::anyhow!("invalid Doubao history schema"))?;
    let messages = validate_history(&history, &manifest.scope)?;
    let mut tools = BTreeMap::<String, Vec<Value>>::new();
    let mut calls = BTreeMap::new();
    let mut results = BTreeSet::new();
    let mut trajectory_count = 0;
    let mut resource_count = 0;
    for entry in &manifest.files {
        if entry.kind == "resource" {
            validate_resource(entry, &files[&entry.path], &messages)?;
            resource_count += 1;
        }
        if entry.kind != "trajectory" {
            continue;
        }
        trajectory_count += 1;
        let trajectory: Trajectory = serde_json::from_slice(&files[&entry.path])
            .map_err(|_| anyhow::anyhow!("invalid Doubao trajectory schema"))?;
        ensure!(
            trajectory.scope == manifest.scope && !trajectory.agent_id.is_empty(),
            "Doubao trajectory scope mismatch"
        );
        ensure!(
            trajectory.records.len() <= native_snapshot::MAX_NATIVE_RECORDS,
            "Doubao trajectory exceeds record budget"
        );
        for record in trajectory.records {
            let owner = record["message_id"]
                .as_str()
                .context("Doubao trajectory has no explicit main-message association")?;
            ensure!(
                record["conversation_id"] == manifest.scope.conversation_id
                    && messages
                        .get(owner)
                        .is_some_and(|value| native_role(value) == Some("assistant")),
                "Doubao trajectory main-message ownership mismatch"
            );
            let kind = record["kind"]
                .as_str()
                .context("Doubao trajectory has no record kind")?;
            match kind {
                "doubao.tool_call" => {
                    let id = record["call_id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .context("Doubao tool call has no identity")?;
                    ensure!(
                        record["name"].is_string()
                            && record.get("input").is_some()
                            && calls.insert(id.to_owned(), owner.to_owned()).is_none(),
                        "invalid or duplicate Doubao tool call"
                    );
                }
                "doubao.tool_result" => {
                    let id = record["call_id"]
                        .as_str()
                        .context("Doubao tool result has no call identity")?;
                    ensure!(
                        calls.get(id).is_some_and(|message| message == owner)
                            && results.insert(id.to_owned())
                            && record["output"].is_string()
                            && record["error"].is_boolean(),
                        "unpaired, duplicate or incomplete Doubao tool result"
                    );
                }
                "doubao.diagnostic" => {}
                _ => anyhow::bail!("unsupported mandatory Doubao trajectory record"),
            }
            tools.entry(owner.into()).or_default().push(record);
        }
    }
    ensure!(
        (trajectory_count > 0) == (manifest.coverage.trajectory == "included")
            && (resource_count > 0) == (manifest.coverage.resources == "included"),
        "Doubao optional coverage contradicts file inventory"
    );
    // The immutable observation identity includes scope and file digests, not a mutable byte prefix.
    let id = format!("doubao-{}", hash(&serde_json::to_vec(&manifest_value)?));
    let coverage = json!({"main_pagination":"complete", "lazy_bodies":"complete", "trajectory":manifest.coverage.trajectory, "resources":manifest.coverage.resources, "threads":"not_captured", "uploaded_attachments":"not_captured", "environment":"not_captured", "messages":history.messages.len(), "tool_calls":calls.len(), "missing_tool_outputs":calls.len() - results.len(), "resource_files":resource_count});
    let mut raw = String::new();
    append(
        &mut raw,
        &wrapper(
            "doubao.header",
            &id,
            json!({"manifest":manifest_value, "coverage":coverage}),
        ),
    )?;
    for (path, bytes) in files {
        append(
            &mut raw,
            &wrapper(
                "doubao.evidence",
                &id,
                json!({"path":path, "encoding":"base64", "data":STANDARD.encode(bytes)}),
            ),
        )?;
    }
    for message in &history.messages {
        append(&mut raw, &wrapper("doubao.message", &id, message.clone()))?;
        let native_id = message["message_id"].as_str().unwrap();
        if let Some(records) = tools.remove(native_id) {
            for record in records {
                let kind = record["kind"].as_str().unwrap().to_owned();
                append(&mut raw, &wrapper(&kind, &id, record))?;
            }
        }
        if history
            .terminal_message_ids
            .iter()
            .any(|id| id == native_id)
        {
            append(
                &mut raw,
                &wrapper("doubao.turn_end", &id, json!({"message_id":native_id})),
            )?;
        }
    }
    finish(raw, coverage)
}

fn finish(mut raw: String, coverage: Value) -> Result<Observation> {
    let session = DoubaoWork.parse(&raw)?;
    ensure!(
        session
            .events
            .iter()
            .any(|event| event.kind == crate::adapter::EventKind::UserPrompt
                && event
                    .text
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty())),
        "Doubao bundle has no readable user turns"
    );
    ensure!(
        raw.lines().count() <= native_snapshot::MAX_NATIVE_RECORDS,
        "Doubao canonical carrier exceeds the record budget"
    );
    let mut values = super::records(&raw)?;
    let id = carrier_identity(&values)?;
    raw.clear();
    for value in &mut values {
        value["session_id"] = json!(id);
        append(&mut raw, value)?;
    }
    let digest = hash(raw.as_bytes());
    Ok(Observation {
        id,
        raw,
        coverage,
        digest,
    })
}

fn carrier_identity(values: &[Value]) -> Result<String> {
    let mut digest = Sha256::new();
    for value in values {
        let mut content = value
            .as_object()
            .context("Doubao carrier record is not an object")?
            .clone();
        content.remove("session_id");
        digest.update(serde_json::to_vec(&content)?);
        digest.update(b"\n");
    }
    Ok(format!("doubao-{:x}", digest.finalize()))
}

pub(super) fn verify_carrier(text: &str, id: &str) -> Result<()> {
    let values = super::records(text)?;
    ensure!(
        values
            .first()
            .is_some_and(|value| value["kind"] == "doubao.header"),
        "Doubao carrier has no observation header"
    );
    ensure!(
        values
            .iter()
            .all(|value| value["session_id"].as_str() == Some(id))
            && carrier_identity(&values)? == id,
        "Doubao carrier content differs from its immutable identity"
    );
    Ok(())
}
