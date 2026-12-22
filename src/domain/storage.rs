//! The byte-level contract of the v0/v1 session storage formats.
//!
//! v0 stores the whole [`Envelope`] as JSONL; v1 puts every canonical envelope in
//! `events/a/b/c/d/<event-id>` and keeps only the event id sequence in `LOG` / `VIEW`.
//! `_object_hash` still addresses `content` alone; `event-id` covers the full envelope and its
//! trailing LF, so same-content events from different session/source pairs never share the wrong
//! bytes.

use crate::Result;
use crate::domain::meta::{self, LayoutVersion};
use crate::domain::repo::ReadPolicy;
use crate::domain::transcript::{self, Envelope};
use anyhow::Context;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

mod validation;

#[cfg(test)]
pub(crate) fn without_validation_cache<T>(f: impl FnOnce() -> T) -> T {
    validation::without(f)
}

#[cfg(test)]
pub(crate) fn clear_validation_cache() {
    validation::clear();
}

#[cfg(feature = "cli")]
mod local_read;
#[cfg(feature = "cli")]
mod native;
#[cfg(feature = "cli")]
pub(crate) use local_read::LocalReadBudget;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ReadLimitExceeded(String);

fn read_limit(condition: bool, message: impl FnOnce() -> String) -> Result<()> {
    if !condition {
        return Err(ReadLimitExceeded(message()).into());
    }
    Ok(())
}

fn immutable_local_oid(commit: &str) -> Result<()> {
    anyhow::ensure!(
        matches!(commit.len(), 40 | 64) && commit.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "local evidence reads require an immutable commit object id"
    );
    Ok(())
}

/// Read limit for one event object.
pub const MAX_EVENT_BYTES: usize = 64 * 1024 * 1024;

/// Total byte limit for one materialization result (one LOG or one VIEW).
///
/// A paired read returns two independent results, so the process-level bound on result buffers is
/// twice this value; the deduplicated event union stays bounded by this value on its own, and each
/// event body is read once.
pub const MAX_MATERIALIZED_BYTES: usize = 512 * 1024 * 1024;

/// Maximum sequence length allowed in one LOG / VIEW.
pub const MAX_SEQUENCE_EVENTS: usize = 1_000_000;

/// The attributes block agit manages. It sits after the user's existing rules, which is what
/// protects the raw bytes of v1 content-addressed files.
const LEGACY_ATTRIBUTES_BEGIN: &str = "# agit:storage-v1 begin";
const LEGACY_ATTRIBUTES_END: &str = "# agit:storage-v1 end";
const DEFAULTS_BEGIN: &str = "# agit:storage-v1 defaults begin";
const DEFAULTS_END: &str = "# agit:storage-v1 defaults end";
const OBJECTS_BEGIN: &str = "# agit:storage-v1 objects begin";
const OBJECTS_END: &str = "# agit:storage-v1 objects end";

const DEFAULTS_CONTENT: &str = "# agit:storage-v1 defaults begin\n\
# Normalize ordinary text to LF.\n\
* text=auto eol=lf\n\
# agit:storage-v1 defaults end\n";

const OBJECTS_CONTENT: &str = "# agit:storage-v1 objects begin\n\
# Content-addressed data must remain byte-for-byte stable.\n\
LOG        -text -merge\n\
VIEW       -text -merge\n\
events/**  -text -merge -diff\n\
# agit:storage-v1 objects end\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SequenceKind {
    Log,
    View,
}

impl SequenceKind {
    fn parse(path: &str) -> Result<Self> {
        match path {
            meta::LOG_FILE | meta::LEGACY_LOG_FILE => Ok(Self::Log),
            meta::VIEW_FILE | meta::LEGACY_VIEW_FILE => Ok(Self::View),
            _ => anyhow::bail!(
                "sequence file must be `{}` or `{}`; got `{path}`",
                meta::LOG_FILE,
                meta::VIEW_FILE
            ),
        }
    }

    const fn path(self, layout: LayoutVersion) -> &'static str {
        match (layout, self) {
            (LayoutVersion::V0, Self::Log) => meta::LEGACY_LOG_FILE,
            (LayoutVersion::V0, Self::View) => meta::LEGACY_VIEW_FILE,
            (LayoutVersion::V1, Self::Log) => meta::LOG_FILE,
            (LayoutVersion::V1, Self::View) => meta::VIEW_FILE,
        }
    }
}

/// Serialize an envelope into its one wire form: single-line JSON plus exactly one LF.
pub fn envelope_line(envelope: &Envelope) -> String {
    let mut line = serde_json::to_string(envelope)
        .unwrap_or_else(|e| unreachable!("Envelope serialization cannot fail: {e}"));
    line.push('\n');
    line
}

/// Parse one envelope strictly.
///
/// Beyond the JSON shape this checks the canonical bytes, the trailing LF, the session id and
/// `_object_hash = hash(content)`, so the returned envelope is safe to compute an event id from.
pub fn parse_envelope_line(line: &str) -> Result<Envelope> {
    parse_envelope_line_with_fingerprint(line, validation::fingerprint(line))
}

fn parse_envelope_line_with_fingerprint(
    line: &str,
    fingerprint: Option<[u8; 32]>,
) -> Result<Envelope> {
    if fingerprint.as_ref().is_some_and(validation::contains) {
        return parse_authenticated_envelope(line);
    }
    let envelope = parse_legacy_envelope_line(line)?;
    let canonical = envelope_line(&envelope);
    if canonical != line {
        anyhow::bail!("envelope is valid JSON but not in canonical wire form");
    }
    if let Some(fingerprint) = fingerprint {
        validation::remember(fingerprint);
    }
    Ok(envelope)
}

/// Parse a historical v0 envelope while tolerating its old JSON object field order.
///
/// Some legacy synthetic marker/summary writers serialized through `serde_json::Value`, whose map
/// order differed from the declared [`Envelope`] wire order. Shape, provenance and content hash
/// remain strict; only reserialization order/insignificant JSON whitespace are normalized.
pub(crate) fn parse_legacy_envelope_line(line: &str) -> Result<Envelope> {
    let Some(json) = line.strip_suffix('\n') else {
        anyhow::bail!("envelope must end with exactly one LF");
    };
    if json.is_empty() {
        anyhow::bail!("envelope must not be empty");
    }
    if json.contains(['\n', '\r']) {
        anyhow::bail!("envelope must be one LF-terminated line (CRLF is not canonical)");
    }

    let envelope: Envelope = serde_json::from_str(json).context("invalid envelope JSON")?;
    if envelope.source.is_empty() {
        anyhow::bail!("envelope `_source` must not be empty");
    }
    if !meta::is_bare_id(&envelope.session_id) {
        anyhow::bail!("envelope `_session_id` must be `agit-` plus 40 lowercase hex characters");
    }
    if !meta::is_event_id(&envelope.object_hash) {
        anyhow::bail!("envelope `_object_hash` must be 40 lowercase hex characters");
    }
    let expected_object_hash = transcript::object_hash(&envelope.content);
    if envelope.object_hash != expected_object_hash {
        anyhow::bail!(
            "envelope `_object_hash` mismatch: expected {expected_object_hash}, got {}",
            envelope.object_hash
        );
    }
    Ok(envelope)
}

/// Parse envelope JSONL strictly. An empty file is valid; every line of a non-empty file is a
/// canonical envelope.
pub fn parse_envelopes(text: &str) -> Result<Vec<Envelope>> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let Some(body) = text.strip_suffix('\n') else {
        anyhow::bail!("envelope JSONL must end with LF");
    };
    body.split('\n')
        .enumerate()
        .map(|(index, json)| {
            let mut line = json.to_owned();
            line.push('\n');
            parse_envelope_line(&line)
                .with_context(|| format!("invalid envelope at line {}", index + 1))
        })
        .collect()
}

/// event id = `SHA256(canonical full envelope line, trailing LF included)[..40]`.
pub fn event_id(envelope_line: &str) -> Result<String> {
    let fingerprint = validation::fingerprint(envelope_line);
    parse_envelope_line_with_fingerprint(envelope_line, fingerprint)?;
    Ok(fingerprint.map_or_else(
        || canonical_event_id(envelope_line),
        |digest| hex::encode(digest)[..meta::EVENT_ID_HEX_LEN].to_owned(),
    ))
}

/// [`event_id`] of a line already known to be a canonical envelope. Hashing unvalidated bytes
/// names them without proving they are an envelope.
pub fn canonical_event_id(envelope_line: &str) -> String {
    hex::encode(Sha256::digest(envelope_line.as_bytes()))[..meta::EVENT_ID_HEX_LEN].to_owned()
}

/// The envelope of a line whose bytes are already authenticated, by matching its event ID or by
/// being produced by a validating canonicalizer. A reader that only extracts content needs the
/// shape; repeating the writer's canonical-form and `_object_hash` checks would re-serialize and
/// re-hash every record without telling it anything the authentication did not.
pub(crate) fn parse_authenticated_envelope(line: &str) -> Result<Envelope> {
    let json = line
        .strip_suffix('\n')
        .context("envelope must end with exactly one LF")?;
    let envelope: Envelope = serde_json::from_str(json).context("invalid envelope JSON")?;
    anyhow::ensure!(
        !envelope.source.is_empty() && meta::is_bare_id(&envelope.session_id),
        "envelope source or session identity is invalid"
    );
    Ok(envelope)
}

/// Parse `LOG` / `VIEW` strictly. An empty sequence is valid; every line of a non-empty sequence
/// is an event id of 40 lowercase hex characters, and the file ends with LF.
pub fn parse_sequence(text: &str) -> Result<Vec<String>> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let Some(body) = text.strip_suffix('\n') else {
        anyhow::bail!("event sequence must end with LF");
    };
    let mut ids = Vec::new();
    for (index, id) in body.split('\n').enumerate() {
        if ids.len() == MAX_SEQUENCE_EVENTS {
            return Err(ReadLimitExceeded(format!(
                "event sequence exceeds {MAX_SEQUENCE_EVENTS} entries"
            ))
            .into());
        }
        if !meta::is_event_id(id) {
            anyhow::bail!(
                "event sequence line {} must be exactly 40 lowercase hex characters; got `{id}`",
                index + 1
            );
        }
        ids.push(id.to_owned());
    }
    Ok(ids)
}

/// Encode an event id sequence into canonical `LOG` / `VIEW` bytes.
pub fn sequence_text(ids: &[String]) -> Result<String> {
    let mut text = String::new();
    for (index, id) in ids.iter().enumerate() {
        if index == MAX_SEQUENCE_EVENTS {
            anyhow::bail!("event sequence exceeds {MAX_SEQUENCE_EVENTS} entries");
        }
        meta::event_path(id).with_context(|| format!("invalid event id at index {index}"))?;
        text.push_str(id);
        text.push('\n');
    }
    Ok(text)
}

/// Normalize the agit-managed v1 attributes block to the end of the file.
///
/// A managed block already present is replaced and unrelated user rules stay ahead of it. The
/// return value always ends with LF, and repeating the call on the same input is idempotent.
pub fn attributes_text(existing: Option<&str>) -> String {
    attributes_text_impl(existing, false).expect("lenient attributes normalization cannot fail")
}

/// Strict attributes normalization for every path that will write a tree or worktree.
///
/// An unmatched/nested managed marker is corruption, not permission to discard everything after
/// it. Callers that mutate storage must propagate this error and leave the original file intact.
pub fn attributes_text_strict(existing: Option<&str>) -> Result<String> {
    attributes_text_impl(existing, true)
}

fn attributes_text_impl(existing: Option<&str>, reject_malformed: bool) -> Result<String> {
    let original = existing.unwrap_or_default();
    let blocks = [
        (LEGACY_ATTRIBUTES_BEGIN, LEGACY_ATTRIBUTES_END),
        (DEFAULTS_BEGIN, DEFAULTS_END),
        (OBJECTS_BEGIN, OBJECTS_END),
    ];
    for (begin, end) in blocks {
        if let Err(error) = validate_attributes_blocks(original, begin, end) {
            if reject_malformed {
                return Err(error);
            }
            // The compatibility/preview API remains infallible, but it must never reproduce the
            // historical data-loss behavior. Preserve every original byte and append a clean
            // managed block; strict mutation callers will still refuse until the bad marker is
            // repaired by the user.
            return Ok(render_attributes_preserving(original));
        }
    }

    let mut unrelated = existing.unwrap_or_default().to_owned();
    for (begin, end) in blocks {
        remove_attributes_block(&mut unrelated, begin, end);
    }
    Ok(render_attributes(&unrelated))
}

fn render_attributes(unrelated: &str) -> String {
    let unrelated = unrelated.trim_matches(['\r', '\n']);
    if unrelated.is_empty() {
        format!("{DEFAULTS_CONTENT}\n{OBJECTS_CONTENT}")
    } else {
        // Git attributes are last-match-wins per attribute. Put the ordinary-text default first,
        // user rules second, and the content-addressed storage exceptions last. This preserves
        // e.g. a user's `*.bin binary` while still making events unconditionally byte-stable.
        format!("{DEFAULTS_CONTENT}\n{unrelated}\n\n{OBJECTS_CONTENT}")
    }
}

fn render_attributes_preserving(unrelated: &str) -> String {
    if unrelated.is_empty() {
        return format!("{DEFAULTS_CONTENT}\n{OBJECTS_CONTENT}");
    }
    let separator = if unrelated.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    format!("{DEFAULTS_CONTENT}\n{unrelated}{separator}{OBJECTS_CONTENT}")
}

fn validate_attributes_blocks(text: &str, begin: &str, end: &str) -> Result<()> {
    let mut cursor = 0usize;
    let mut open = false;
    loop {
        let next_begin = text[cursor..].find(begin).map(|offset| cursor + offset);
        let next_end = text[cursor..].find(end).map(|offset| cursor + offset);
        let next = match (next_begin, next_end) {
            (None, None) => break,
            (Some(position), None) => (position, true),
            (None, Some(position)) => (position, false),
            (Some(begin_position), Some(end_position)) if begin_position < end_position => {
                (begin_position, true)
            }
            (Some(_), Some(end_position)) => (end_position, false),
        };
        match (open, next.1) {
            (false, true) => open = true,
            (true, false) => open = false,
            (false, false) => anyhow::bail!("managed attributes end marker `{end}` has no begin"),
            (true, true) => anyhow::bail!("managed attributes begin marker `{begin}` is nested"),
        }
        cursor = next.0 + if next.1 { begin.len() } else { end.len() };
    }
    if open {
        anyhow::bail!("managed attributes begin marker `{begin}` has no end marker `{end}`");
    }
    Ok(())
}

fn remove_attributes_block(text: &mut String, begin: &str, end_marker: &str) {
    while let Some(start) = text.find(begin) {
        let search_from = start + begin.len();
        let end = text[search_from..]
            .find(end_marker)
            .map(|relative| search_from + relative + end_marker.len())
            .unwrap_or(text.len());
        let end = if text.as_bytes().get(end) == Some(&b'\r')
            && text.as_bytes().get(end + 1) == Some(&b'\n')
        {
            end + 2
        } else if text.as_bytes().get(end) == Some(&b'\n') {
            end + 1
        } else {
            end
        };
        text.replace_range(start..end, "");
    }
}

/// Write the agit-managed `.gitattributes` rules.
pub fn ensure_attributes(root: &Path) -> Result<PathBuf> {
    ensure_storage_root(root)?;
    let path = root.join(meta::ATTRS_FILE);
    let current = read_optional_regular_text(&path)?.unwrap_or_default();
    let next = attributes_text_strict(Some(&current))?;
    write_if_changed(&path, next.as_bytes())?;
    Ok(path)
}

/// Compatibility alias for [`ensure_attributes`].
pub fn ensure_gitattributes(root: &Path) -> Result<PathBuf> {
    ensure_attributes(root)
}

/// VIEW markers must close in nesting order with their original kind and source identity.
pub fn unbalanced_view_markers(view: &str) -> Result<usize> {
    let mut open = Vec::new();
    let mut unmatched = 0;
    validate_envelope_input_bounds("VIEW", view)?;
    for (index, line) in view.split_inclusive('\n').enumerate() {
        let envelope = parse_envelope_line(line)
            .with_context(|| format!("invalid VIEW envelope at line {}", index + 1))?;
        let subtype = envelope
            .content
            .get("subtype")
            .and_then(serde_json::Value::as_str);
        let (kind, opening) = match subtype {
            Some("agit:__merge_start__") => ("merge", true),
            Some("agit:__merge_end__") => ("merge", false),
            Some("agit:__cherry_pick_start__") => ("cherry-pick", true),
            Some("agit:__cherry_pick_end__") => ("cherry-pick", false),
            _ => continue,
        };
        let identity = (
            kind,
            envelope.source,
            envelope.session_id,
            envelope.content.get("source").cloned(),
        );
        if opening {
            open.push(identity);
        } else if open.last() == Some(&identity) {
            open.pop();
        } else {
            unmatched += 1;
        }
    }
    Ok(unmatched + open.len())
}

/// Pure-function v1 snapshot encoding.
///
/// Returns the LOG / VIEW sequence blobs and the deduplicated event files; meta and
/// `.gitattributes` are managed separately by the caller (the latter merges into the existing tree
/// content through [`attributes_text`]).
pub fn snapshot_files(
    log_envelopes: &str,
    view_envelopes: &str,
) -> Result<BTreeMap<String, Vec<u8>>> {
    validate_envelope_input_bounds("LOG", log_envelopes)?;
    validate_envelope_input_bounds("VIEW", view_envelopes)?;

    let mut log: SnapshotLog = SnapshotLog::default();
    for (index, line) in log_envelopes.split_inclusive('\n').enumerate() {
        log.push(line)
            .with_context(|| format!("invalid LOG envelope at line {}", index + 1))?;
    }
    let (log_ids, mut files) = log.into_parts();
    let log_sequence = sequence_text(&log_ids)?.into_bytes();
    let view_sequence = if log_envelopes == view_envelopes {
        log_sequence.clone()
    } else {
        let mut view_ids = Vec::new();
        for (index, line) in view_envelopes.split_inclusive('\n').enumerate() {
            let id = event_id(line)
                .with_context(|| format!("invalid VIEW envelope at line {}", index + 1))?;
            let path = meta::event_path(&id)?;
            match files.get(&path) {
                Some(log_line) if log_line.as_slice() == line.as_bytes() => {}
                Some(_) => anyhow::bail!("event id collision for {id}"),
                None => anyhow::bail!("VIEW references event {id} which is not reachable from LOG"),
            }
            view_ids.push(id);
        }
        sequence_text(&view_ids)?.into_bytes()
    };
    files.insert(meta::LOG_FILE.to_owned(), log_sequence);
    files.insert(meta::VIEW_FILE.to_owned(), view_sequence);
    Ok(files)
}

/// What a [`SnapshotLog`] keeps of each event besides its id: the bytes themselves, or only a
/// digest of them for a caller that writes each body later from where it came.
pub(crate) trait Retained: PartialEq + Sized {
    const STORES_BODY: bool;
    fn of(line: &str) -> Self;
}

impl Retained for Vec<u8> {
    const STORES_BODY: bool = true;
    fn of(line: &str) -> Self {
        line.as_bytes().to_vec()
    }
}

impl Retained for [u8; 32] {
    const STORES_BODY: bool = false;
    fn of(line: &str) -> Self {
        Sha256::digest(line.as_bytes()).into()
    }
}

/// A bounded, strictly validated LOG whose events are kept without parsed JSON trees, each as
/// `R`. What is kept is also what tells a reused id with other bytes from the same event seen
/// again.
pub(crate) struct SnapshotLog<R = Vec<u8>> {
    ids: Vec<String>,
    files: BTreeMap<String, R>,
    bytes: usize,
}

impl<R> Default for SnapshotLog<R> {
    fn default() -> Self {
        Self {
            ids: Vec::new(),
            files: BTreeMap::new(),
            bytes: 0,
        }
    }
}

impl<R: Retained> SnapshotLog<R> {
    /// Prepare an append from authenticated event ids. The old bodies stay in Git.
    #[cfg(feature = "cli")]
    pub(crate) fn after(ids: Vec<String>) -> Result<Self> {
        anyhow::ensure!(
            ids.len() <= MAX_SEQUENCE_EVENTS,
            "LOG exceeds the snapshot event limit"
        );
        Ok(Self {
            ids,
            ..Self::default()
        })
    }

    pub(crate) fn push(&mut self, line: &str) -> Result<()> {
        anyhow::ensure!(
            line.len() <= MAX_EVENT_BYTES,
            "LOG event exceeds the event byte limit"
        );
        let bytes = if R::STORES_BODY {
            let bytes = self
                .bytes
                .checked_add(line.len())
                .context("LOG size overflow")?;
            anyhow::ensure!(
                bytes <= MAX_MATERIALIZED_BYTES,
                "LOG exceeds the snapshot byte limit"
            );
            bytes
        } else {
            0
        };
        anyhow::ensure!(
            self.ids.len() < MAX_SEQUENCE_EVENTS,
            "LOG exceeds the snapshot event limit"
        );
        let id = event_id(line)?;
        let path = meta::event_path(&id)?;
        let retained = R::of(line);
        match self.files.entry(path) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(retained);
            }
            std::collections::btree_map::Entry::Occupied(entry) if *entry.get() != retained => {
                anyhow::bail!("event id collision for {id}");
            }
            std::collections::btree_map::Entry::Occupied(_) => {}
        }
        self.ids.push(id);
        self.bytes = bytes;
        Ok(())
    }

    /// The event ids in order, and what was kept of each event by its path.
    pub(crate) fn into_parts(self) -> (Vec<String>, BTreeMap<String, R>) {
        (self.ids, self.files)
    }
}

fn validate_envelope_input_bounds(label: &str, text: &str) -> Result<()> {
    validate_envelope_input_bounds_with_limits(
        label,
        text,
        MAX_EVENT_BYTES,
        MAX_MATERIALIZED_BYTES,
        MAX_SEQUENCE_EVENTS,
    )
}

/// Bound every raw line before serde sees it. In particular, the aggregate snapshot limit is not
/// a substitute for the per-event limit: otherwise a single nearly-512 MiB JSON value would be
/// parsed and allocated before [`snapshot_files`] eventually rejected its serialized envelope.
fn validate_envelope_input_bounds_with_limits(
    label: &str,
    text: &str,
    max_event_bytes: usize,
    max_materialized_bytes: usize,
    max_events: usize,
) -> Result<()> {
    if text.len() > max_materialized_bytes {
        anyhow::bail!("{label} exceeds the {max_materialized_bytes}-byte snapshot limit");
    }

    let mut line_start = 0;
    for (index, newline) in memchr::memchr_iter(b'\n', text.as_bytes()).enumerate() {
        let line_end = newline + 1;
        if line_end - line_start > max_event_bytes {
            anyhow::bail!("{label} event exceeds the {max_event_bytes}-byte limit");
        }
        if index >= max_events {
            anyhow::bail!("{label} exceeds {max_events} events");
        }
        line_start = line_end;
    }
    if text.len() - line_start > max_event_bytes {
        anyhow::bail!("{label} event exceeds the {max_event_bytes}-byte limit");
    }
    Ok(())
}

/// Append the envelopes a legacy layout holds only in VIEW to LOG, so it satisfies the v1
/// reachability constraint.
///
/// Under v0, merge/cherry-pick/revert may leave a marker, a summary or a selected source line
/// present only in VIEW. Appending follows VIEW order, and one full envelope needs to appear in LOG
/// only once; VIEW's own order and repeats are kept unchanged by the caller.
pub fn make_view_reachable(log: &str, view: &str) -> Result<String> {
    let mut out = log.to_owned();
    let mut reachable: HashSet<String> = parse_envelopes(log)?
        .iter()
        .map(envelope_line)
        .map(|line| event_id(&line))
        .collect::<Result<_>>()?;
    for envelope in parse_envelopes(view)? {
        let line = envelope_line(&envelope);
        if reachable.insert(event_id(&line)?) {
            out.push_str(&line);
        }
    }
    Ok(out)
}

/// Write two full envelope JSONL inputs as a v1 worktree.
///
/// Event files are add-only: one that already exists with identical bytes is skipped; differing
/// bytes under the same id fail immediately. Every event id VIEW references must be reachable from
/// LOG.
pub fn write_snapshot(root: &Path, log_env: &str, view_env: &str) -> Result<()> {
    let files = snapshot_files(log_env, view_env)?;
    ensure_storage_root(root)?;
    meta::ensure_write_safe(root)?;

    // Validate every mutable destination and the attributes source before publishing even one
    // immutable object. A symlinked `.gitattributes`/LOG/VIEW must not be followed, and malformed
    // managed markers must leave both user bytes and storage bytes untouched.
    let attributes_path = root.join(meta::ATTRS_FILE);
    let existing_attributes = read_optional_regular_text(&attributes_path)?.unwrap_or_default();
    let next_attributes = attributes_text_strict(Some(&existing_attributes))?;
    for sequence in [meta::LOG_FILE, meta::VIEW_FILE] {
        ensure_regular_file_or_missing(&root.join(sequence))?;
    }
    let legacy_paths = [meta::LEGACY_LOG_FILE, meta::LEGACY_VIEW_FILE].map(|relative| {
        let path = root.join(relative);
        ensure_regular_file_or_missing(&path).map(|exists| (path, exists))
    });
    let legacy_paths = legacy_paths
        .into_iter()
        .collect::<Result<Vec<(PathBuf, bool)>>>()?;

    // Inspect every existing object before writing anything, including each ancestor via
    // symlink_metadata. Missing shard directories are created only later, one component at a
    // time, by write_event_once.
    for (relative, bytes) in files.iter().filter(|(path, _)| path.starts_with("events/")) {
        let id = relative
            .rsplit('/')
            .next()
            .expect("event path has filename");
        let path = event_destination(root, id, false)?;
        if ensure_regular_file_or_missing(&path)? {
            let existing = read_bytes_capped(&path, MAX_EVENT_BYTES)?;
            if existing != *bytes {
                anyhow::bail!("existing event {} has different bytes", path.display());
            }
        }
    }

    // Publish immutable objects before either sequence can name them. Individual files are also
    // atomically installed below, so an interrupted refresh can be retried without accepting a
    // partially-written object at its final content address.
    for (relative, bytes) in files.iter().filter(|(path, _)| path.starts_with("events/")) {
        let id = relative
            .rsplit('/')
            .next()
            .expect("event path has filename");
        write_event_once(root, id, bytes)?;
    }
    for (relative, bytes) in files
        .iter()
        .filter(|(path, _)| !path.starts_with("events/"))
    {
        write_if_changed(&root.join(relative), bytes)?;
    }
    for (path, existed) in legacy_paths {
        if !existed {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot remove legacy storage {}", path.display()));
            }
        }
    }
    write_if_changed(&attributes_path, next_attributes.as_bytes())?;
    Ok(())
}

/// Materialize LOG / VIEW back into full envelope JSONL, following the layout in the worktree
/// meta.
pub fn materialize_worktree(root: &Path, seq_file: &str) -> Result<String> {
    SequenceKind::parse(seq_file)?;
    let layout = meta::resolve(root)?.layout;
    materialize_worktree_with_layout(root, seq_file, layout)
}

/// A caller with validated metadata can inspect storage without rereading mutable metadata.
pub(crate) fn materialize_worktree_with_layout(
    root: &Path,
    seq_file: &str,
    layout: LayoutVersion,
) -> Result<String> {
    let kind = SequenceKind::parse(seq_file)?;
    match layout {
        LayoutVersion::V0 => {
            let path = root.join(kind.path(layout));
            ensure_regular_file_or_missing(&path)?;
            let text = read_sequence_file(&path)?;
            canonical_v0(&text).with_context(|| format!("invalid v0 file {}", path.display()))
        }
        LayoutVersion::V1 => {
            let path = root.join(kind.path(layout));
            ensure_regular_file_or_missing(&path)?;
            let sequence = read_sequence_file(&path)?;
            let ids = parse_sequence(&sequence)
                .with_context(|| format!("invalid v1 sequence {}", path.display()))?;
            if kind == SequenceKind::View {
                let log_path = root.join(meta::LOG_FILE);
                ensure_regular_file_or_missing(&log_path)?;
                let log_sequence = read_sequence_file(&log_path)?;
                let log_ids = parse_sequence(&log_sequence)
                    .with_context(|| format!("invalid v1 sequence {}", log_path.display()))?;
                ensure_view_reachable(&ids, &log_ids)?;
            }
            materialize_worktree_ids(root, &ids)
        }
    }
}

/// Materialize LOG / VIEW back into full envelope JSONL, following the layout in the meta at a
/// Git ref.
///
/// v1 events are read in bulk through one `git cat-file --batch` process and a repeated id is read
/// once, while the output still preserves the order and the repeats of the sequence exactly.
pub fn materialize_at(repo_root: &Path, git_ref: &str, seq_file: &str) -> Result<String> {
    if git_ref.is_empty()
        || git_ref.len() > 1024
        || git_ref.starts_with('-')
        || git_ref.contains(['\n', '\r'])
    {
        anyhow::bail!("git ref must be a bounded non-option string without newlines");
    }
    // Freeze symbolic refs once. Otherwise a concurrently moving branch could supply meta/LOG from
    // one commit and event objects from another; using the short immutable OID also bounds every
    // batch input record independently of caller-controlled ref text.
    let commit = resolve_commit(repo_root, git_ref)?;
    let kind = SequenceKind::parse(seq_file)?;
    let meta_bytes = git_blob_at(repo_root, &commit, meta::FILE, MAX_EVENT_BYTES)?;
    let snapshot: meta::Meta = serde_json::from_slice(&meta_bytes)
        .context("invalid session/meta.json at requested ref")?;

    match snapshot.layout {
        LayoutVersion::V0 => {
            let path = kind.path(LayoutVersion::V0);
            let bytes = git_blob_at(repo_root, &commit, path, MAX_MATERIALIZED_BYTES)?;
            let text = String::from_utf8(bytes)
                .with_context(|| format!("{git_ref}:{path} is not UTF-8"))?;
            canonical_v0(&text).with_context(|| format!("invalid v0 file {git_ref}:{path}"))
        }
        LayoutVersion::V1 => {
            let path = kind.path(LayoutVersion::V1);
            let bytes = git_blob_at(repo_root, &commit, path, MAX_MATERIALIZED_BYTES)?;
            let sequence = String::from_utf8(bytes)
                .with_context(|| format!("{git_ref}:{path} is not UTF-8"))?;
            let ids = parse_sequence(&sequence)
                .with_context(|| format!("invalid v1 sequence {git_ref}:{path}"))?;
            if kind == SequenceKind::View {
                let log_bytes =
                    git_blob_at(repo_root, &commit, meta::LOG_FILE, MAX_MATERIALIZED_BYTES)?;
                let log_sequence = String::from_utf8(log_bytes)
                    .with_context(|| format!("{git_ref}:{} is not UTF-8", meta::LOG_FILE))?;
                let log_ids = parse_sequence(&log_sequence)
                    .with_context(|| format!("invalid v1 sequence {git_ref}:{}", meta::LOG_FILE))?;
                ensure_view_reachable(&ids, &log_ids)?;
            }
            materialize_ids_at(repo_root, &commit, &ids)
        }
    }
}

/// Identity evidence reads immutable local objects with a bound on both source and expanded bytes.
pub(crate) fn identity_log_at(
    repo_root: &Path,
    commit: &str,
    layout: LayoutVersion,
    maximum: usize,
) -> Result<String> {
    identity_log_at_profiled(repo_root, commit, layout, maximum, &mut |_, _| {})
}

pub(crate) fn identity_log_at_profiled(
    repo_root: &Path,
    commit: &str,
    layout: LayoutVersion,
    maximum: usize,
    record_timing: &mut dyn FnMut(&'static str, f64),
) -> Result<String> {
    immutable_local_oid(commit)?;
    let policy = ReadPolicy::LocalOnly;
    let started = std::time::Instant::now();
    let bytes = git_blob_with_policy(
        repo_root,
        commit,
        SequenceKind::Log.path(layout),
        maximum,
        policy,
    )?;
    let text = String::from_utf8(bytes).context("identity evidence LOG is not UTF-8")?;
    record_timing(
        "identity_seed_sequence_ms",
        started.elapsed().as_secs_f64() * 1000.0,
    );
    if layout == LayoutVersion::V0 {
        let canonical = canonical_v0(&text)?;
        anyhow::ensure!(
            canonical.len() <= maximum,
            "identity evidence exceeds its expansion limit"
        );
        return Ok(canonical);
    }
    let ids = parse_sequence(&text)?;
    #[cfg(feature = "cli")]
    if let Some(snapshot) = native::Snapshot::open(repo_root, commit)
        && let Ok(text) = snapshot.materialize_bounded_profiled(&ids, maximum, record_timing)
    {
        return Ok(text);
    }
    materialize_pair_ids_with_limits(
        &ids,
        &[],
        maximum.min(MAX_EVENT_BYTES),
        maximum,
        maximum,
        |unique| inspect_git_event_sizes_with_policy(repo_root, commit, unique, policy),
        |unique, sizes, offsets, output| {
            read_git_events_into_output_with_policy(
                repo_root, commit, unique, sizes, offsets, output, policy,
            )
        },
    )
    .map(|(log, _)| log)
}

/// Native visitors validate the full sequence before their caller accepts any provisional evidence.
#[cfg(feature = "cli")]
pub(crate) fn visit_native_identity_log_at(
    repo_root: &Path,
    commit: &str,
    layout: LayoutVersion,
    maximum: usize,
    visit: impl FnMut(&Envelope) -> Result<()>,
    record_timing: &mut dyn FnMut(&'static str, f64),
) -> Option<Result<usize>> {
    if layout != LayoutVersion::V1 {
        return None;
    }
    let snapshot = native::Snapshot::open(repo_root, commit)?;
    Some((|| {
        immutable_local_oid(commit)?;
        let started = std::time::Instant::now();
        let sequence = snapshot.blob(meta::LOG_FILE, maximum)?;
        let ids = parse_sequence(std::str::from_utf8(&sequence)?)?;
        record_timing(
            "identity_seed_sequence_ms",
            started.elapsed().as_secs_f64() * 1000.0,
        );
        snapshot.visit_envelopes_bounded(&ids, maximum, visit, record_timing)
    })())
}

/// Read saved history from a validated immutable snapshot without consulting VIEW or fetching.
/// The limit covers both unique object bytes and the expanded LOG, including repeated events.
#[cfg(feature = "cli")]
pub(crate) fn materialize_log_local(
    repo_root: &Path,
    commit: &str,
    layout: LayoutVersion,
    maximum: usize,
    maximum_events: usize,
    work: &mut LocalReadBudget,
) -> Result<String> {
    immutable_local_oid(commit)?;
    let maximum = maximum.min(MAX_MATERIALIZED_BYTES);
    let policy = ReadPolicy::LocalRepository(work.deadline());
    let bytes = git_blob_with_policy(
        repo_root,
        commit,
        SequenceKind::Log.path(layout),
        maximum,
        policy,
    )?;
    work.record_read(bytes.len())?;
    let text = String::from_utf8(bytes).context("saved LOG is not UTF-8")?;
    match layout {
        LayoutVersion::V0 => {
            let mut output = String::new();
            for (position, line) in text.split_inclusive('\n').enumerate() {
                read_limit(position < maximum_events, || {
                    "saved LOG exceeds the event budget".into()
                })?;
                work.json(line)?;
                let envelope = parse_legacy_envelope_line(line)?;
                let canonical = envelope_line(&envelope);
                read_limit(
                    canonical.len() <= maximum.saturating_sub(output.len()),
                    || "canonical saved LOG exceeds the read budget".into(),
                )?;
                output.push_str(&canonical);
            }
            Ok(output)
        }
        LayoutVersion::V1 => {
            let mut ids = Vec::new();
            if !text.is_empty() {
                let body = text
                    .strip_suffix('\n')
                    .context("saved LOG must end with LF")?;
                for id in body.split('\n') {
                    work.spend(1)?;
                    read_limit(ids.len() < maximum_events, || {
                        "saved LOG exceeds the event budget".into()
                    })?;
                    anyhow::ensure!(
                        meta::is_event_id(id),
                        "saved LOG contains an invalid event id"
                    );
                    ids.push(id.to_owned());
                }
            }
            let (log, _) = materialize_pair_ids_with_limits(
                &ids,
                &[],
                maximum.min(MAX_EVENT_BYTES),
                maximum,
                maximum,
                |unique| inspect_git_event_sizes_with_policy(repo_root, commit, unique, policy),
                |unique, sizes, offsets, output| {
                    read_git_events_into_output_with_policy(
                        repo_root, commit, unique, sizes, offsets, output, policy,
                    )?;
                    for size in sizes {
                        work.record_read(*size)?;
                    }
                    // Validate structure before canonical envelope hashing allocates JSON values.
                    for (&offset, &size) in offsets.iter().zip(sizes) {
                        let body = output
                            .get(offset..offset + size)
                            .context("saved event bounds are invalid")?;
                        work.json(std::str::from_utf8(body).context("saved event is not UTF-8")?)?;
                    }
                    Ok(())
                },
            )?;
            Ok(log)
        }
    }
}

/// Materialize only the **first event** of the sequence (v1 reads only the hash list and the
/// first object; v0 streams to the first newline and canonicalizes only the first envelope).
/// Picking up the Codex bootstrap needs just this line, and materializing the whole LOG for it
/// swallows back the startup cost the compact VIEW saves.
pub fn materialize_head_at(
    repo_root: &Path,
    git_ref: &str,
    seq_file: &str,
) -> Result<Option<String>> {
    if git_ref.is_empty()
        || git_ref.len() > 1024
        || git_ref.starts_with('-')
        || git_ref.contains(['\n', '\r'])
    {
        anyhow::bail!("git ref must be a bounded non-option string without newlines");
    }
    let commit = resolve_commit(repo_root, git_ref)?;
    let kind = SequenceKind::parse(seq_file)?;
    let meta_bytes = git_blob_at(repo_root, &commit, meta::FILE, MAX_EVENT_BYTES)?;
    let snapshot: meta::Meta = serde_json::from_slice(&meta_bytes)
        .context("invalid session/meta.json at requested ref")?;
    match snapshot.layout {
        LayoutVersion::V0 => {
            // v0 is a single-file layout, but taking the first line still must not read the
            // whole blob into memory: stream up to the first newline, with the single-line budget
            // taken from the event limit.
            let path = kind.path(LayoutVersion::V0);
            let Some(first) = git_blob_first_line(repo_root, &commit, path, MAX_EVENT_BYTES)?
            else {
                return Ok(None);
            };
            let envelope = parse_legacy_envelope_line(&format!("{first}\n"))
                .with_context(|| format!("invalid v0 first line at {git_ref}:{path}"))?;
            Ok(Some(envelope_line(&envelope).trim_end().to_string()))
        }
        LayoutVersion::V1 => {
            let path = kind.path(LayoutVersion::V1);
            let bytes = git_blob_at(repo_root, &commit, path, MAX_MATERIALIZED_BYTES)?;
            let sequence = String::from_utf8(bytes)
                .with_context(|| format!("{git_ref}:{path} is not UTF-8"))?;
            let ids = parse_sequence(&sequence)
                .with_context(|| format!("invalid v1 sequence {git_ref}:{path}"))?;
            let Some(first) = ids.first() else {
                return Ok(None);
            };
            let one = materialize_ids_at(repo_root, &commit, std::slice::from_ref(first))?;
            Ok(one.lines().next().map(str::to_string))
        }
    }
}

/// Materialize LOG and VIEW from one frozen commit under independent result budgets.
///
/// v1 checks the union of referenced objects once and reads every unique body once. v0 performs a
/// streaming canonical-size pass before allocating either result, then streams the same immutable
/// blobs a second time into their exact final buffers. Each result is bounded by
/// [`MAX_MATERIALIZED_BYTES`], so a pair may retain at most twice that amount of result data; the
/// deduplicated v1 event union remains bounded by [`MAX_MATERIALIZED_BYTES`].
pub fn materialize_pair_at(repo_root: &Path, git_ref: &str) -> Result<(String, String)> {
    materialize_pair_at_with_limits(
        repo_root,
        git_ref,
        MAX_MATERIALIZED_BYTES,
        MAX_MATERIALIZED_BYTES,
    )
}

fn materialize_pair_at_with_limits(
    repo_root: &Path,
    git_ref: &str,
    max_sequence_bytes: usize,
    max_unique_event_bytes: usize,
) -> Result<(String, String)> {
    materialize_pair_with_policy(
        repo_root,
        git_ref,
        max_sequence_bytes,
        max_unique_event_bytes,
        ReadPolicy::AllowTransport,
    )
}

/// Candidate discovery reads bounded existing evidence without invoking a Git transport.
#[cfg(feature = "secret-vault")]
pub(crate) fn materialize_pair_local(
    repo_root: &Path,
    commit: &str,
    max_sequence_bytes: usize,
    max_unique_event_bytes: usize,
) -> Result<(String, String)> {
    immutable_local_oid(commit)?;
    materialize_pair_with_policy(
        repo_root,
        commit,
        max_sequence_bytes,
        max_unique_event_bytes,
        ReadPolicy::LocalOnly,
    )
}

/// Retains validated ranges from the preceding snapshot for the duration of a publication.
#[cfg(feature = "cli")]
#[derive(Default)]
pub(crate) struct DeliveryMaterializer {
    log: zeroize::Zeroizing<String>,
    events: HashMap<String, (String, std::ops::Range<usize>)>,
}

#[cfg(feature = "cli")]
impl DeliveryMaterializer {
    pub(crate) fn materialize_pair(
        &mut self,
        repo_root: &Path,
        commit: &str,
        limit: usize,
    ) -> Result<(String, String)> {
        immutable_local_oid(commit)?;
        let policy = ReadPolicy::LocalOnly;
        let mut next = Self::default();
        let (log, view) = read_materialization_pair(
            repo_root,
            commit,
            limit,
            policy,
            |commit, log_ids, view_ids| {
                let max_event = limit.min(MAX_EVENT_BYTES);
                materialize_validated_pair(
                    log_ids,
                    view_ids,
                    max_event,
                    limit,
                    limit,
                    |unique| {
                        let objects = inspect_git_event_objects_with_policy(
                            repo_root, commit, unique, policy,
                        )?;
                        let sizes = objects.iter().map(|(_, size)| *size).collect();
                        Ok((sizes, objects))
                    },
                    |unique, _, offsets, output, objects| {
                        let mut missing = Vec::new();
                        let mut missing_sizes = Vec::new();
                        let mut missing_offsets = Vec::new();
                        for ((id, (blob, size)), &offset) in
                            unique.iter().zip(&objects).zip(offsets)
                        {
                            if let Some((_, range)) = self
                                .events
                                .get(*id)
                                .filter(|(cached, range)| cached == blob && range.len() == *size)
                            {
                                output[offset..offset + size]
                                    .copy_from_slice(&self.log.as_bytes()[range.clone()]);
                            } else {
                                missing.push(*id);
                                missing_sizes.push(*size);
                                missing_offsets.push(offset);
                            }
                        }
                        if !missing.is_empty() {
                            read_git_events_into_output_with_policy(
                                repo_root,
                                commit,
                                &missing,
                                &missing_sizes,
                                &missing_offsets,
                                output,
                                policy,
                            )?;
                            validate_unique_output(
                                &missing,
                                &missing_sizes,
                                &missing_offsets,
                                output,
                                max_event,
                            )?;
                        }
                        const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
                        const INDEX_BYTES_PER_EVENT: usize = 256;
                        if output
                            .len()
                            .saturating_add(unique.len() * INDEX_BYTES_PER_EVENT)
                            <= MAX_CACHE_BYTES
                        {
                            next.events = unique
                                .iter()
                                .zip(objects)
                                .zip(offsets)
                                .map(|((id, (blob, size)), &offset)| {
                                    ((*id).to_owned(), (blob, offset..offset + size))
                                })
                                .collect();
                        }
                        Ok(())
                    },
                )
            },
        )?;
        if !next.events.is_empty() {
            next.log = zeroize::Zeroizing::new(log.clone());
        }
        *self = next;
        Ok((log, view))
    }
}

/// A sequence file cannot exceed the longest legal sequence of SHA-256 IDs and their LFs.
#[cfg(feature = "cli")]
const MAX_SEQUENCE_FILE_BYTES: usize = MAX_SEQUENCE_EVENTS * 65;
/// One validation read holds at most this many event bytes unless a single event is larger.
#[cfg(feature = "cli")]
const VALIDATION_READ_BYTES: usize = 8 * 1024 * 1024;

/// Validates v1 snapshots without materializing them. Every snapshot's VIEW must stay inside its
/// LOG, and every LOG ID must name a stored blob within the event limit whose bytes hash to that
/// ID. Git names a blob by its bytes, so a blob already checked against an ID needs no second read
/// when a later snapshot carries it; different bytes stored under a known ID form another blob and
/// are read and checked like any other.
#[cfg(feature = "cli")]
#[derive(Default)]
pub(crate) struct SnapshotValidator {
    /// Checked event blobs and the event ID each one hashes to.
    validated: HashMap<String, String>,
    /// The tree objects read so far. Successive snapshots of a conversation share most of their
    /// event directories; looking every event up afresh for every snapshot costs time quadratic
    /// in the length of the conversation.
    trees: native::TreeCache,
}

#[cfg(feature = "cli")]
impl SnapshotValidator {
    /// Returns the LOG and VIEW lengths of an immutable local v1 snapshot.
    pub(crate) fn validate_local(
        &mut self,
        repo_root: &Path,
        commit: &str,
    ) -> Result<(usize, usize)> {
        immutable_local_oid(commit)?;
        let policy = ReadPolicy::LocalOnly;
        let log_ids = read_local_sequence(repo_root, commit, meta::LOG_FILE)?;
        let view_ids = read_local_sequence(repo_root, commit, meta::VIEW_FILE)?;
        let (unique, indexes) = index_unique_ids(&log_ids)?;
        if let Some(id) = view_ids
            .iter()
            .find(|id| !indexes.contains_key(id.as_str()))
        {
            anyhow::bail!("VIEW references event {id} which is not reachable from LOG");
        }
        // Resolving every event path through Git costs a tree walk per event for each snapshot,
        // so a long history reads its earlier events once per later snapshot; the native reader
        // reuses decoded trees and reads sizes only for events not validated yet.
        let objects = match native::Snapshot::open(repo_root, commit) {
            Some(snapshot) => snapshot
                .event_blob_ids_cached(&unique, &mut self.trees)?
                .into_iter()
                .map(|blob| {
                    let size = if self.validated.contains_key(&blob) {
                        0
                    } else {
                        snapshot.blob_size(&blob)?
                    };
                    Ok((blob, size))
                })
                .collect::<Result<Vec<_>>>()?,
            None => inspect_git_event_objects_with_policy(repo_root, commit, &unique, policy)?,
        };
        let (mut pending, mut sizes, mut blobs) = (Vec::new(), Vec::new(), Vec::new());
        for (id, (blob, size)) in unique.iter().zip(objects) {
            match self.validated.get(&blob) {
                Some(checked) if checked == id => {}
                Some(checked) => anyhow::bail!(
                    "event id mismatch: sequence names {id}, envelope hashes to {checked}"
                ),
                None => {
                    pending.push(*id);
                    sizes.push(size);
                    blobs.push(blob);
                }
            }
        }
        validate_event_sizes(&pending, &sizes, MAX_EVENT_BYTES)?;
        let mut start = 0;
        while start < pending.len() {
            let mut end = start + 1;
            let mut bytes = sizes[start];
            while end < pending.len() {
                match bytes.checked_add(sizes[end]) {
                    Some(next) if next <= VALIDATION_READ_BYTES => bytes = next,
                    _ => break,
                }
                end += 1;
            }
            let (ids, group) = (&pending[start..end], &sizes[start..end]);
            let mut offsets = Vec::with_capacity(group.len());
            let mut offset = 0usize;
            for size in group {
                offsets.push(offset);
                offset += size;
            }
            let mut output = allocate_materialization_output(bytes)?;
            read_git_events_into_output_with_policy(
                repo_root,
                commit,
                ids,
                group,
                &offsets,
                &mut output,
                policy,
            )?;
            validate_unique_output(ids, group, &offsets, &output, MAX_EVENT_BYTES)?;
            for (id, blob) in ids.iter().zip(&blobs[start..end]) {
                self.validated.insert(blob.clone(), (*id).to_owned());
            }
            start = end;
        }
        Ok((log_ids.len(), view_ids.len()))
    }
}

/// The blob ID and size stored for each event ID at `git_ref`, in request order.
#[cfg(feature = "cli")]
fn inspect_git_event_objects_with_policy(
    repo_root: &Path,
    git_ref: &str,
    ids: &[&str],
    policy: ReadPolicy,
) -> Result<Vec<(String, usize)>> {
    with_event_batch(
        repo_root,
        git_ref,
        ids,
        "--batch-check",
        policy,
        None,
        |reader| {
            let mut objects = Vec::new();
            objects
                .try_reserve_exact(ids.len())
                .context("cannot allocate git event objects")?;
            for id in ids {
                let header = read_batch_header(reader)?;
                let size = event_size_from_header(git_ref, id, &header)?;
                let blob = header
                    .split_whitespace()
                    .next()
                    .context("batch header omitted object id")?;
                objects.push((blob.to_owned(), size));
            }
            Ok(objects)
        },
    )
}

#[cfg(feature = "cli")]
fn read_local_sequence(repo_root: &Path, commit: &str, path: &str) -> Result<Vec<String>> {
    let bytes = git_blob_with_policy(
        repo_root,
        commit,
        path,
        MAX_SEQUENCE_FILE_BYTES,
        ReadPolicy::LocalOnly,
    )?;
    let text = String::from_utf8(bytes).with_context(|| format!("{commit}:{path} is not UTF-8"))?;
    parse_sequence(&text).with_context(|| format!("invalid v1 sequence {commit}:{path}"))
}

/// The LOG and VIEW event ids of an immutable local v1 snapshot, read without materializing any
/// event, or `None` for a v0 snapshot. Every VIEW id must be one the LOG names, as
/// [`materialize_pair_local`] requires.
#[cfg(feature = "cli")]
pub(crate) fn local_v1_sequences(
    repo_root: &Path,
    commit: &str,
) -> Result<Option<(Vec<String>, Vec<String>)>> {
    immutable_local_oid(commit)?;
    let meta_bytes = git_blob_with_policy(
        repo_root,
        commit,
        meta::FILE,
        meta::MAX_BYTES,
        ReadPolicy::LocalOnly,
    )?;
    let snapshot: meta::Meta = serde_json::from_slice(&meta_bytes)
        .context("invalid session/meta.json at requested ref")?;
    if snapshot.layout != LayoutVersion::V1 {
        return Ok(None);
    }
    let log = read_local_sequence(repo_root, commit, meta::LOG_FILE)?;
    let view = read_local_sequence(repo_root, commit, meta::VIEW_FILE)?;
    let named = log.iter().map(String::as_str).collect::<HashSet<_>>();
    if let Some(id) = view.iter().find(|id| !named.contains(id.as_str())) {
        anyhow::bail!("VIEW references event {id} which is not reachable from LOG");
    }
    Ok(Some((log, view)))
}

/// The stored size of each event `ids` names in the immutable local snapshot `commit`, read
/// without their bodies. An event past [`MAX_EVENT_BYTES`], or one that is missing, refuses the
/// whole read, as materializing the snapshot would.
#[cfg(feature = "cli")]
pub(crate) fn local_event_sizes(
    repo_root: &Path,
    commit: &str,
    ids: &[&str],
) -> Result<Vec<usize>> {
    immutable_local_oid(commit)?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sizes = inspect_git_event_sizes_with_policy(repo_root, commit, ids, ReadPolicy::LocalOnly)?;
    validate_event_sizes(ids, &sizes, MAX_EVENT_BYTES)?;
    Ok(sizes)
}

/// Each event `ids` names in the immutable local snapshot `commit`, in order, as its validated
/// envelope line, one at a time: no more than one event is held at once. `sizes` are the ones
/// [`local_event_sizes`] returned for the same ids. An event whose bytes are not the envelope
/// its id names, or that changed size since, refuses the read; nothing is fetched.
#[cfg(feature = "cli")]
pub(crate) fn for_each_local_event(
    repo_root: &Path,
    commit: &str,
    ids: &[&str],
    sizes: &[usize],
    mut each: impl FnMut(&str, &str) -> Result<()>,
) -> Result<()> {
    immutable_local_oid(commit)?;
    anyhow::ensure!(
        sizes.len() == ids.len(),
        "event sizes differ from the events"
    );
    if ids.is_empty() {
        return Ok(());
    }
    with_event_batch(
        repo_root,
        commit,
        ids,
        "--batch",
        ReadPolicy::LocalOnly,
        Some(sizes),
        |reader| {
            let mut body = Vec::new();
            for (id, expected) in ids.iter().zip(sizes) {
                let header = read_batch_header(reader)?;
                let actual = event_size_from_header(commit, id, &header)?;
                anyhow::ensure!(
                    actual == *expected,
                    "event {id} changed size between git batch passes: expected {expected}, found {actual}"
                );
                body.clear();
                body.try_reserve_exact(actual)
                    .context("cannot allocate an event body")?;
                body.resize(actual, 0);
                reader
                    .read_exact(&mut body)
                    .with_context(|| format!("cannot read event {id} from git cat-file"))?;
                let mut separator = [0u8; 1];
                reader.read_exact(&mut separator)?;
                anyhow::ensure!(
                    separator == *b"\n",
                    "git cat-file --batch omitted the separator after event {id}"
                );
                let line = std::str::from_utf8(&body)
                    .with_context(|| format!("event {id} is not UTF-8"))?;
                validate_event_for_id(id, line, MAX_EVENT_BYTES)?;
                each(id, line)?;
            }
            Ok(())
        },
    )
}

/// Status keeps all metadata, sequence and event reads inside its page's Git deadline.
#[cfg(feature = "cli")]
pub(crate) fn materialize_pair_status(
    repo_root: &Path,
    commit: &str,
    max_sequence_bytes: usize,
    max_unique_event_bytes: usize,
    deadline: crate::infra::local_git::Deadline,
) -> Result<(String, String)> {
    immutable_local_oid(commit)?;
    materialize_pair_with_policy(
        repo_root,
        commit,
        max_sequence_bytes,
        max_unique_event_bytes,
        ReadPolicy::LocalInspection(deadline),
    )
}

fn materialize_pair_with_policy(
    repo_root: &Path,
    git_ref: &str,
    max_sequence_bytes: usize,
    max_unique_event_bytes: usize,
    policy: ReadPolicy,
) -> Result<(String, String)> {
    let event_limit = if matches!(policy, ReadPolicy::AllowTransport) {
        MAX_EVENT_BYTES
    } else {
        max_unique_event_bytes.min(MAX_EVENT_BYTES)
    };
    read_materialization_pair(
        repo_root,
        git_ref,
        max_sequence_bytes,
        policy,
        |commit, log, view| {
            materialize_pair_ids_with_limits(
                log,
                view,
                event_limit,
                max_sequence_bytes,
                max_unique_event_bytes,
                |unique| inspect_git_event_sizes_with_policy(repo_root, commit, unique, policy),
                |unique, sizes, offsets, output| {
                    read_git_events_into_output_with_policy(
                        repo_root, commit, unique, sizes, offsets, output, policy,
                    )
                },
            )
        },
    )
}

fn read_materialization_pair(
    repo_root: &Path,
    git_ref: &str,
    max_sequence_bytes: usize,
    policy: ReadPolicy,
    materialize_v1: impl FnOnce(&str, &[String], &[String]) -> Result<(String, String)>,
) -> Result<(String, String)> {
    if git_ref.is_empty()
        || git_ref.len() > 1024
        || git_ref.starts_with('-')
        || git_ref.contains(['\n', '\r'])
    {
        anyhow::bail!("git ref must be a bounded non-option string without newlines");
    }
    let commit = resolve_commit_with_policy(repo_root, git_ref, policy)?;
    let local = !matches!(policy, ReadPolicy::AllowTransport);
    let meta_limit = if local {
        meta::MAX_BYTES
    } else {
        MAX_EVENT_BYTES
    };
    let sequence_limit = if local {
        max_sequence_bytes.min(MAX_MATERIALIZED_BYTES)
    } else {
        MAX_MATERIALIZED_BYTES
    };
    let meta_bytes = git_blob_with_policy(repo_root, &commit, meta::FILE, meta_limit, policy)?;
    let snapshot: meta::Meta = serde_json::from_slice(&meta_bytes)
        .context("invalid session/meta.json at requested ref")?;

    match snapshot.layout {
        LayoutVersion::V0 => materialize_v0_pair_at(repo_root, &commit, max_sequence_bytes, policy)
            .with_context(|| format!("invalid v0 storage at {git_ref}")),
        LayoutVersion::V1 => {
            let log_bytes =
                git_blob_with_policy(repo_root, &commit, meta::LOG_FILE, sequence_limit, policy)?;
            let log_sequence = String::from_utf8(log_bytes)
                .with_context(|| format!("{git_ref}:{} is not UTF-8", meta::LOG_FILE))?;
            let log_ids = parse_sequence(&log_sequence)
                .with_context(|| format!("invalid v1 sequence {git_ref}:{}", meta::LOG_FILE))?;
            drop(log_sequence);

            let view_bytes =
                git_blob_with_policy(repo_root, &commit, meta::VIEW_FILE, sequence_limit, policy)?;
            let view_sequence = String::from_utf8(view_bytes)
                .with_context(|| format!("{git_ref}:{} is not UTF-8", meta::VIEW_FILE))?;
            let view_ids = parse_sequence(&view_sequence)
                .with_context(|| format!("invalid v1 sequence {git_ref}:{}", meta::VIEW_FILE))?;
            drop(view_sequence);

            materialize_v1(&commit, &log_ids, &view_ids)
        }
    }
}

fn materialize_v0_pair_at(
    repo_root: &Path,
    commit: &str,
    max_sequence_bytes: usize,
    policy: ReadPolicy,
) -> Result<(String, String)> {
    let mut sizes = [0usize; 2];
    visit_v0_pair(
        repo_root,
        commit,
        max_sequence_bytes,
        policy,
        |sequence, canonical| {
            sizes[sequence] = sizes[sequence]
                .checked_add(canonical.len())
                .context("canonical v0 sequence size overflow")?;
            read_limit(sizes[sequence] <= max_sequence_bytes, || {
                format!("materialized transcript exceeds the {max_sequence_bytes}-byte limit")
            })?;
            Ok(())
        },
    )?;
    validate_pair_result_bound(sizes[0], sizes[1], max_sequence_bytes)?;

    let mut log = allocate_materialization_output(sizes[0])?;
    let mut view = allocate_materialization_output(sizes[1])?;
    let mut offsets = [0usize; 2];
    visit_v0_pair(
        repo_root,
        commit,
        max_sequence_bytes,
        policy,
        |sequence, canonical| {
            let (output, offset) = match sequence {
                0 => (&mut log, &mut offsets[0]),
                1 => (&mut view, &mut offsets[1]),
                _ => unreachable!("v0 pair has exactly LOG and VIEW"),
            };
            let end = offset
                .checked_add(canonical.len())
                .context("canonical v0 output offset overflow")?;
            output
                .get_mut(*offset..end)
                .context("canonical v0 output exceeded its preflight size")?
                .copy_from_slice(canonical.as_bytes());
            *offset = end;
            Ok(())
        },
    )?;
    anyhow::ensure!(
        offsets == sizes,
        "canonical v0 output size changed between immutable passes"
    );
    Ok((
        String::from_utf8(log).context("canonical v0 LOG is not UTF-8")?,
        String::from_utf8(view).context("canonical v0 VIEW is not UTF-8")?,
    ))
}

fn visit_v0_pair(
    repo_root: &Path,
    commit: &str,
    max_sequence_bytes: usize,
    policy: ReadPolicy,
    mut visit: impl FnMut(usize, &str) -> Result<()>,
) -> Result<()> {
    let local = !matches!(policy, ReadPolicy::AllowTransport);
    visit_v0_pair_with_policy(
        repo_root,
        commit,
        (
            if local {
                max_sequence_bytes.min(MAX_EVENT_BYTES)
            } else {
                MAX_EVENT_BYTES
            },
            if local {
                max_sequence_bytes.min(MAX_MATERIALIZED_BYTES)
            } else {
                MAX_MATERIALIZED_BYTES
            },
            MAX_SEQUENCE_EVENTS,
        ),
        policy,
        |kind, _, canonical| {
            visit(
                match kind {
                    SequenceKind::Log => 0,
                    SequenceKind::View => 1,
                },
                canonical,
            )
        },
    )
}

/// Stream both legacy transcript blobs from one immutable commit and one Git batch process.
///
/// Every raw line is bounded before JSON parsing and only its canonical v1 wire form is passed to
/// the visitor. Migration uses the limit-aware entry point to spool a complete v1 snapshot without
/// ever materializing either legacy sequence in memory.
#[cfg(any(feature = "cli", test))]
pub(crate) fn visit_v0_pair_at_with_limits(
    repo_root: &Path,
    commit: &str,
    max_event_bytes: usize,
    max_blob_bytes: usize,
    max_events: usize,
    visit: impl FnMut(SequenceKind, usize, &str) -> Result<()>,
) -> Result<()> {
    visit_v0_pair_with_policy(
        repo_root,
        commit,
        (max_event_bytes, max_blob_bytes, max_events),
        ReadPolicy::AllowTransport,
        visit,
    )
}

fn visit_v0_pair_with_policy(
    repo_root: &Path,
    commit: &str,
    limits: (usize, usize, usize),
    policy: ReadPolicy,
    mut visit: impl FnMut(SequenceKind, usize, &str) -> Result<()>,
) -> Result<()> {
    let (max_event_bytes, max_blob_bytes, max_events) = limits;
    anyhow::ensure!(
        matches!(commit.len(), 40 | 64) && commit.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "legacy pair reader requires an immutable commit object id"
    );
    const PATHS: [(SequenceKind, &str); 2] = [
        (SequenceKind::Log, meta::LEGACY_LOG_FILE),
        (SequenceKind::View, meta::LEGACY_VIEW_FILE),
    ];
    with_legacy_pair_batch(repo_root, commit, policy, max_blob_bytes, |reader| {
        for (sequence, path) in PATHS {
            let spec = format!("{commit}:{path}");
            let header = read_batch_header(reader)?;
            let mut remaining = legacy_blob_size_from_header(&spec, &header, max_blob_bytes)?;
            let mut line_number = 0usize;
            while let Some(raw) = read_bounded_blob_line(reader, &mut remaining, max_event_bytes)? {
                if line_number == max_events {
                    return Err(
                        ReadLimitExceeded(format!("{path} exceeds {max_events} events")).into(),
                    );
                }
                line_number += 1;
                let line = std::str::from_utf8(&raw)
                    .with_context(|| format!("{spec} line {line_number} is not UTF-8"))?;
                let envelope = parse_legacy_envelope_line(line)
                    .with_context(|| format!("invalid {spec} envelope at line {line_number}"))?;
                let canonical = envelope_line(&envelope);
                read_limit(canonical.len() <= max_event_bytes, || {
                    format!(
                        "{spec} line {line_number} canonicalizes above the {max_event_bytes}-byte event limit"
                    )
                })?;
                visit(sequence, raw.len(), &canonical)?;
            }
            let mut separator = [0u8; 1];
            reader
                .read_exact(&mut separator)
                .with_context(|| format!("cannot read git batch separator after {spec}"))?;
            anyhow::ensure!(
                separator == *b"\n",
                "git cat-file --batch omitted the separator after {spec}"
            );
        }
        Ok(())
    })
}

fn with_legacy_pair_batch<T>(
    repo_root: &Path,
    commit: &str,
    policy: ReadPolicy,
    _max_blob_bytes: usize,
    consume: impl FnOnce(&mut dyn BufRead) -> Result<T>,
) -> Result<T> {
    let specs = [
        format!("{commit}:{}", meta::LEGACY_LOG_FILE),
        format!("{commit}:{}", meta::LEGACY_VIEW_FILE),
    ];
    let mut command = read_command(repo_root, policy);
    #[cfg(feature = "cli")]
    if let ReadPolicy::LocalInspection(deadline) | ReadPolicy::LocalRepository(deadline) = policy {
        let limit = _max_blob_bytes
            .checked_add(MAX_BATCH_HEADER_BYTES + 1)
            .and_then(|limit| limit.checked_mul(specs.len()))
            .context("legacy pair response budget overflow")?;
        let input = format!("{}\n", specs.join("\n"));
        command.args(["cat-file", "--batch"]);
        let output = deadline.output(command, Some(input.as_bytes()), limit)?;
        anyhow::ensure!(
            output.status.success() && output.stderr.is_empty(),
            "legacy pair inspection is unavailable"
        );
        let mut reader = std::io::Cursor::new(output.stdout);
        let value = consume(&mut reader)?;
        anyhow::ensure!(
            reader.position() == reader.get_ref().len() as u64,
            "legacy pair inspection has trailing bytes"
        );
        return Ok(value);
    }
    let mut child = command
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot start git cat-file --batch for v0 pair")?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let writer = std::thread::spawn(move || -> Result<()> {
        for spec in specs {
            stdin
                .write_all(spec.as_bytes())
                .context("cannot send v0 request to git cat-file")?;
            stdin
                .write_all(b"\n")
                .context("cannot terminate v0 request to git cat-file")?;
        }
        stdin
            .flush()
            .context("cannot flush v0 git cat-file requests")
    });
    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::new(stdout);
    let parsed = consume(&mut reader);
    if parsed.is_err() {
        let _ = child.kill();
    }
    let writer_result = writer
        .join()
        .map_err(|_| anyhow::anyhow!("v0 git cat-file input writer panicked"))?;
    let output = child
        .wait_with_output()
        .context("cannot wait for v0 git cat-file --batch")?;
    let value = parsed?;
    writer_result?;
    if !output.status.success() {
        anyhow::bail!(
            "v0 git cat-file --batch failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(value)
}

fn legacy_blob_size_from_header(spec: &str, header: &str, max_blob_bytes: usize) -> Result<usize> {
    if header.ends_with(" missing") {
        anyhow::bail!("{spec} is missing");
    }
    let mut fields = header.split_whitespace();
    let oid = fields.next().context("v0 batch header omitted object id")?;
    let object_type = fields
        .next()
        .context("v0 batch header omitted object type")?;
    let size: u64 = fields
        .next()
        .context("v0 batch header omitted object size")?
        .parse()
        .context("v0 batch header contained an invalid object size")?;
    anyhow::ensure!(
        fields.next().is_none()
            && matches!(oid.len(), 40 | 64)
            && oid.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "unexpected v0 git cat-file batch header `{header}`"
    );
    anyhow::ensure!(
        object_type == "blob",
        "{spec} is a {object_type}, not a blob"
    );
    read_limit(size <= max_blob_bytes as u64, || {
        format!("{spec} exceeds the {max_blob_bytes}-byte read cap")
    })?;
    usize::try_from(size).context("v0 blob size does not fit memory")
}

fn read_bounded_blob_line<R: BufRead + ?Sized>(
    reader: &mut R,
    remaining: &mut usize,
    max_line_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    if *remaining == 0 {
        return Ok(None);
    }
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        anyhow::ensure!(!available.is_empty(), "git cat-file ended inside a v0 blob");
        let available = &available[..available.len().min(*remaining)];
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(available.len(), |index| index + 1);
        read_limit(line.len().saturating_add(take) <= max_line_bytes, || {
            format!("v0 event exceeds the {max_line_bytes}-byte limit")
        })?;
        line.try_reserve(take)
            .context("cannot allocate bounded v0 event line")?;
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        *remaining -= take;
        if newline.is_some() || *remaining == 0 {
            return Ok(Some(line));
        }
    }
}

fn ensure_view_reachable(view: &[String], log: &[String]) -> Result<()> {
    let reachable: HashSet<&str> = log.iter().map(String::as_str).collect();
    if let Some(id) = view.iter().find(|id| !reachable.contains(id.as_str())) {
        anyhow::bail!("VIEW references event {id} which is not reachable from LOG");
    }
    Ok(())
}

fn resolve_commit(repo_root: &Path, git_ref: &str) -> Result<String> {
    resolve_commit_with_policy(repo_root, git_ref, ReadPolicy::AllowTransport)
}

fn read_command(repo_root: &Path, policy: ReadPolicy) -> Command {
    let mut command = crate::infra::git_runtime::command();
    command.arg("--no-replace-objects").arg("-C").arg(repo_root);
    policy.apply_at_root(&mut command);
    #[cfg(feature = "cli")]
    if matches!(policy, ReadPolicy::LocalInspection(_)) {
        command.args(["--git-dir", ".git", "--work-tree", "."]);
    }
    command
}

fn resolve_commit_with_policy(
    repo_root: &Path,
    git_ref: &str,
    policy: ReadPolicy,
) -> Result<String> {
    #[cfg(feature = "cli")]
    if matches!(policy, ReadPolicy::AllowTransport)
        && let Some(commit) = crate::domain::repo::Repo::at(repo_root).native_commit_object(git_ref)
    {
        return Ok(commit);
    }
    let expression = format!("{git_ref}^{{commit}}");
    let output = read_output(
        repo_root,
        policy,
        &["rev-parse", "--verify", &expression],
        128,
    )
    .with_context(|| format!("cannot resolve {git_ref}"))?;
    if !output.status.success() {
        anyhow::bail!(
            "cannot resolve {git_ref}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let commit = String::from_utf8(output.stdout)
        .context("git rev-parse returned non-UTF-8 output")?
        .trim()
        .to_owned();
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        anyhow::bail!("git rev-parse returned an invalid commit object id");
    }
    Ok(commit)
}

pub(crate) fn canonical_v0(text: &str) -> Result<String> {
    if text.is_empty() {
        return Ok(String::new());
    }
    if !text.ends_with('\n') {
        anyhow::bail!("legacy envelope JSONL must end with LF");
    }
    text.split_inclusive('\n')
        .enumerate()
        .map(|(index, line)| {
            parse_legacy_envelope_line(line)
                .map(|envelope| envelope_line(&envelope))
                .with_context(|| format!("invalid legacy envelope at line {}", index + 1))
        })
        .collect()
}

/// Size every unique event before allocating its expanded output, then read each unique body once
/// directly into that output. Duplicate occurrences are copied from the already-validated first
/// occurrence, so the materializer never keeps a second transcript-sized body cache alive.
fn materialize_ids_with_limits<'a>(
    ids: &'a [String],
    max_event_bytes: usize,
    max_total_bytes: usize,
    inspect: impl FnOnce(&[&'a str]) -> Result<Vec<usize>>,
    fill: impl FnOnce(&[&'a str], &[usize], &[usize], &mut [u8]) -> Result<()>,
) -> Result<String> {
    if ids.is_empty() {
        return Ok(String::new());
    }

    let (unique, indexes) = index_unique_ids(ids)?;
    let sizes = inspect(&unique)?;
    validate_event_sizes(&unique, &sizes, max_event_bytes)?;
    let (first_offsets, total) = sequence_layout(ids, &indexes, &sizes, max_total_bytes)?;
    let mut output = allocate_materialization_output(total)?;
    fill(&unique, &sizes, &first_offsets, &mut output)?;
    validate_unique_output(&unique, &sizes, &first_offsets, &output, max_event_bytes)?;
    expand_sequence(ids, &indexes, &sizes, &first_offsets, &mut output)?;
    String::from_utf8(output).context("validated events did not compose as UTF-8")
}

fn materialize_pair_ids_with_limits<'a>(
    log_ids: &'a [String],
    view_ids: &[String],
    max_event_bytes: usize,
    max_sequence_bytes: usize,
    max_unique_event_bytes: usize,
    inspect: impl FnOnce(&[&'a str]) -> Result<Vec<usize>>,
    fill_log: impl FnOnce(&[&'a str], &[usize], &[usize], &mut [u8]) -> Result<()>,
) -> Result<(String, String)> {
    materialize_validated_pair(
        log_ids,
        view_ids,
        max_event_bytes,
        max_sequence_bytes,
        max_unique_event_bytes,
        |unique| Ok((inspect(unique)?, ())),
        |unique, sizes, offsets, output, ()| {
            fill_log(unique, sizes, offsets, output)?;
            validate_unique_output(unique, sizes, offsets, output, max_event_bytes)
        },
    )
}

fn materialize_validated_pair<'a, T>(
    log_ids: &'a [String],
    view_ids: &[String],
    max_event_bytes: usize,
    max_sequence_bytes: usize,
    max_unique_event_bytes: usize,
    inspect: impl FnOnce(&[&'a str]) -> Result<(Vec<usize>, T)>,
    fill_validated_log: impl FnOnce(&[&'a str], &[usize], &[usize], &mut [u8], T) -> Result<()>,
) -> Result<(String, String)> {
    let (unique, indexes) = index_unique_ids(log_ids)?;
    if let Some(id) = view_ids
        .iter()
        .find(|id| !indexes.contains_key(id.as_str()))
    {
        anyhow::bail!("VIEW references event {id} which is not reachable from LOG");
    }
    let (sizes, inspected) = if unique.is_empty() {
        (Vec::new(), None)
    } else {
        let (sizes, inspected) = inspect(&unique)?;
        (sizes, Some(inspected))
    };
    validate_event_sizes(&unique, &sizes, max_event_bytes)?;
    validate_unique_event_bytes(&sizes, max_unique_event_bytes)?;
    let (log_first_offsets, log_bytes) =
        sequence_layout(log_ids, &indexes, &sizes, max_sequence_bytes)?;
    let view_bytes = expanded_sequence_size(view_ids, &indexes, &sizes, max_sequence_bytes)?;
    validate_pair_result_bound(log_bytes, view_bytes, max_sequence_bytes)?;

    // Both allocations happen only after the independent sequence sizes and the explicit 2x
    // process bound are known. If either reservation fails, no event body has been requested yet
    // and the other allocation is dropped on return. Unique bodies are then read only into their
    // first LOG occurrence; VIEW copies from those validated ranges without a second body cache.
    let mut log = allocate_materialization_output(log_bytes)?;
    let mut view = allocate_materialization_output(view_bytes)?;
    if let Some(inspected) = inspected {
        fill_validated_log(&unique, &sizes, &log_first_offsets, &mut log, inspected)?;
        expand_sequence(log_ids, &indexes, &sizes, &log_first_offsets, &mut log)?;
    }

    let mut offset = 0usize;
    for id in view_ids {
        let index = indexes[id.as_str()];
        let size = sizes[index];
        let source = log_first_offsets[index];
        let source_end = source
            .checked_add(size)
            .context("VIEW event source range overflow")?;
        let target_end = offset
            .checked_add(size)
            .context("VIEW event target range overflow")?;
        view.get_mut(offset..target_end)
            .context("VIEW event target range is out of bounds")?
            .copy_from_slice(
                log.get(source..source_end)
                    .context("VIEW event source range is out of bounds")?,
            );
        offset = target_end;
    }

    Ok((
        String::from_utf8(log).context("validated LOG events did not compose as UTF-8")?,
        String::from_utf8(view).context("validated VIEW events did not compose as UTF-8")?,
    ))
}

fn index_unique_ids(ids: &[String]) -> Result<(Vec<&str>, HashMap<&str, usize>)> {
    let mut unique = Vec::new();
    let mut indexes = HashMap::new();
    for id in ids {
        indexes
            .try_reserve(1)
            .context("cannot allocate materialization event index")?;
        if let std::collections::hash_map::Entry::Vacant(entry) = indexes.entry(id.as_str()) {
            unique
                .try_reserve(1)
                .context("cannot allocate unique event index")?;
            let index = unique.len();
            entry.insert(index);
            unique.push(id.as_str());
        }
    }
    Ok((unique, indexes))
}

fn validate_event_sizes(ids: &[&str], sizes: &[usize], max_event_bytes: usize) -> Result<()> {
    anyhow::ensure!(
        sizes.len() == ids.len(),
        "event size preflight returned {} results for {} unique events",
        sizes.len(),
        ids.len()
    );
    for (id, size) in ids.iter().zip(sizes) {
        if *size > max_event_bytes {
            return Err(ReadLimitExceeded(format!(
                "event {id} is {size} bytes, above the {max_event_bytes}-byte limit"
            ))
            .into());
        }
    }
    Ok(())
}

fn validate_unique_event_bytes(sizes: &[usize], max_unique_event_bytes: usize) -> Result<()> {
    let mut total = 0usize;
    for size in sizes {
        total = total
            .checked_add(*size)
            .context("unique event byte count overflow")?;
        read_limit(total <= max_unique_event_bytes, || {
            format!("unique event bytes exceed the {max_unique_event_bytes}-byte snapshot limit")
        })?;
    }
    Ok(())
}

fn validate_pair_result_bound(
    log_bytes: usize,
    view_bytes: usize,
    max_sequence_bytes: usize,
) -> Result<()> {
    let pair_bytes = log_bytes
        .checked_add(view_bytes)
        .context("LOG and VIEW materialized size overflow")?;
    let max_pair_bytes = max_sequence_bytes
        .checked_mul(2)
        .context("paired materialization byte limit overflow")?;
    read_limit(pair_bytes <= max_pair_bytes, || {
        format!(
            "LOG and VIEW require {pair_bytes} result bytes, above the explicit {max_pair_bytes}-byte process bound"
        )
    })?;
    Ok(())
}

fn sequence_layout(
    ids: &[String],
    indexes: &HashMap<&str, usize>,
    sizes: &[usize],
    max_total_bytes: usize,
) -> Result<(Vec<usize>, usize)> {
    let mut first_offsets = Vec::new();
    first_offsets
        .try_reserve_exact(sizes.len())
        .context("cannot allocate first-occurrence index")?;
    first_offsets.resize(sizes.len(), usize::MAX);
    let mut total = 0usize;
    for id in ids {
        let index = *indexes
            .get(id.as_str())
            .with_context(|| format!("event {id} was not indexed"))?;
        if first_offsets[index] == usize::MAX {
            first_offsets[index] = total;
        }
        total = total
            .checked_add(sizes[index])
            .context("materialized size overflow")?;
        if total > max_total_bytes {
            return Err(ReadLimitExceeded(format!(
                "materialized transcript exceeds the {max_total_bytes}-byte limit"
            ))
            .into());
        }
    }
    Ok((first_offsets, total))
}

fn expanded_sequence_size(
    ids: &[String],
    indexes: &HashMap<&str, usize>,
    sizes: &[usize],
    max_total_bytes: usize,
) -> Result<usize> {
    let mut total = 0usize;
    for id in ids {
        let index = *indexes.get(id.as_str()).with_context(|| {
            format!("VIEW references event {id} which is not reachable from LOG")
        })?;
        total = total
            .checked_add(sizes[index])
            .context("materialized size overflow")?;
        if total > max_total_bytes {
            return Err(ReadLimitExceeded(format!(
                "materialized transcript exceeds the {max_total_bytes}-byte limit"
            ))
            .into());
        }
    }
    Ok(total)
}

fn allocate_materialization_output(total: usize) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    output
        .try_reserve_exact(total)
        .context("cannot allocate bounded materialization output")?;
    output.resize(total, 0);
    Ok(output)
}

fn validate_unique_output(
    ids: &[&str],
    sizes: &[usize],
    first_offsets: &[usize],
    output: &[u8],
    max_event_bytes: usize,
) -> Result<()> {
    for (index, id) in ids.iter().enumerate() {
        let start = first_offsets[index];
        let end = start
            .checked_add(sizes[index])
            .context("event output range overflow")?;
        let bytes = output
            .get(start..end)
            .with_context(|| format!("event {id} output range is out of bounds"))?;
        let line =
            std::str::from_utf8(bytes).with_context(|| format!("event {id} is not UTF-8"))?;
        validate_event_for_id(id, line, max_event_bytes)?;
    }
    Ok(())
}

/// Expand first occurrences in-place. Every duplicate follows its immutable source range, so no
/// copy can overwrite a source needed by a later occurrence.
fn expand_sequence(
    ids: &[String],
    indexes: &HashMap<&str, usize>,
    sizes: &[usize],
    first_offsets: &[usize],
    output: &mut [u8],
) -> Result<()> {
    let mut offset = 0usize;
    for id in ids {
        let index = indexes[id.as_str()];
        let size = sizes[index];
        let source = first_offsets[index];
        if source != offset {
            let end = source
                .checked_add(size)
                .context("event source range overflow")?;
            output.copy_within(source..end, offset);
        }
        offset = offset
            .checked_add(size)
            .context("materialized offset overflow")?;
    }
    Ok(())
}

fn validate_event_for_id(id: &str, line: &str, max_event_bytes: usize) -> Result<()> {
    if line.len() > max_event_bytes {
        anyhow::bail!(
            "event {id} is {} bytes, above the {max_event_bytes}-byte limit",
            line.len()
        );
    }
    let actual = event_id(line).with_context(|| format!("event {id} is not a valid envelope"))?;
    if actual != id {
        anyhow::bail!("event id mismatch: sequence names {id}, envelope hashes to {actual}");
    }
    Ok(())
}

fn ensure_storage_root(root: &Path) -> Result<()> {
    ensure_real_directory(root, false)
        .with_context(|| format!("unsafe repository root {}", root.display()))
}

/// Return whether `path` exists as a real regular file. Symlinks, directories and special files
/// are errors rather than alternate spellings of a writable destination.
fn ensure_regular_file_or_missing(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() && !metadata.file_type().is_symlink() => {
            Ok(true)
        }
        Ok(_) => anyhow::bail!(
            "refusing storage path {}: expected a regular file, not a symlink/directory/special file",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

fn read_optional_regular_text(path: &Path) -> Result<Option<String>> {
    if !ensure_regular_file_or_missing(path)? {
        return Ok(None);
    }
    std::fs::read_to_string(path)
        .with_context(|| format!("cannot read {} as UTF-8", path.display()))
        .map(Some)
}

fn ensure_real_directory(path: &Path, create_if_missing: bool) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() => {
            Ok(())
        }
        Ok(_) => anyhow::bail!(
            "refusing storage directory {}: an ancestor is a symlink or non-directory",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && create_if_missing => {
            match std::fs::create_dir(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("cannot create directory {}", path.display()));
                }
            }
            // Re-inspect after creation/AlreadyExists so a raced-in symlink is never accepted.
            ensure_real_directory(path, false)
        }
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

/// Resolve an event destination without following any path component below the repository root.
/// In preflight mode missing directories remain untouched; publish mode creates each missing shard
/// in its already-validated real parent and verifies it again afterwards.
fn event_destination(root: &Path, id: &str, create_parents: bool) -> Result<PathBuf> {
    ensure_storage_root(root)?;
    let relative = meta::event_path(id)?;
    let relative = Path::new(&relative);
    let mut current = root.to_path_buf();
    let parent = relative.parent().expect("event path has a parent");
    for component in parent.components() {
        let std::path::Component::Normal(component) = component else {
            anyhow::bail!("event path contains a non-repository component");
        };
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() => {
            }
            Ok(_) => anyhow::bail!(
                "refusing event path {}: an ancestor is a symlink or non-directory",
                current.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && create_parents => {
                ensure_real_directory(&current, true)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot inspect event path {}", current.display()));
            }
        }
    }
    Ok(root.join(relative))
}

fn write_event_once(root: &Path, id: &str, bytes: &[u8]) -> Result<()> {
    let path = event_destination(root, id, true)?;
    let parent = path.parent().expect("event path always has a parent");

    if ensure_regular_file_or_missing(&path)? {
        let existing = read_bytes_capped(&path, MAX_EVENT_BYTES)?;
        anyhow::ensure!(
            existing == bytes,
            "existing event {} does not match its event id {id}",
            path.display()
        );
        return Ok(());
    }

    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("cannot create temporary event in {}", parent.display()))?;
    temporary
        .write_all(bytes)
        .with_context(|| format!("cannot write temporary event for {id}"))?;
    temporary
        .as_file()
        .sync_all()
        .with_context(|| format!("cannot sync temporary event for {id}"))?;
    match temporary.into_temp_path().persist_noclobber(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure_regular_file_or_missing(&path)?;
            let existing = read_bytes_capped(&path, MAX_EVENT_BYTES)?;
            anyhow::ensure!(
                existing == bytes,
                "existing event {} does not match its event id {id}",
                path.display()
            );
            Ok(())
        }
        Err(error) => {
            Err(error.error).with_context(|| format!("cannot publish event {}", path.display()))
        }
    }
}

fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<()> {
    if ensure_regular_file_or_missing(path)? {
        let file =
            std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let size = file
            .metadata()
            .with_context(|| format!("cannot stat open file {}", path.display()))?
            .len();
        if size == bytes.len() as u64 && read_bytes_capped(path, bytes.len())? == bytes {
            return Ok(());
        }
    }
    if let Some(parent) = path.parent() {
        ensure_real_directory(parent, false)?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("cannot create temporary file in {}", parent.display()))?;
        temporary
            .write_all(bytes)
            .with_context(|| format!("cannot write temporary file for {}", path.display()))?;
        temporary
            .as_file()
            .sync_all()
            .with_context(|| format!("cannot sync temporary file for {}", path.display()))?;
        temporary
            .into_temp_path()
            .persist(path)
            .map_err(|error| error.error)
            .with_context(|| format!("cannot publish {}", path.display()))?;
        return Ok(());
    }
    anyhow::bail!("{} has no parent directory", path.display())
}

/// A checked-out LOG or VIEW sequence, bounded as agit bounds a materialized sequence.
fn read_sequence_file(path: &Path) -> Result<String> {
    let bytes = read_bytes_within(path, MAX_MATERIALIZED_BYTES, |message| {
        ReadLimitExceeded(message).into()
    })?;
    String::from_utf8(bytes).with_context(|| format!("cannot read {} as UTF-8", path.display()))
}

fn open_regular_file(path: &Path) -> Result<(std::fs::File, std::fs::Metadata)> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("cannot stat open file {}", path.display()))?;
    anyhow::ensure!(
        metadata.is_file() && !metadata.is_symlink(),
        "refusing storage path {}: expected a regular file",
        path.display()
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        anyhow::ensure!(
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "refusing reparse-point storage path {}",
            path.display()
        );
    }
    Ok((file, metadata))
}

pub(crate) fn read_bytes_capped(path: &Path, limit: usize) -> Result<Vec<u8>> {
    read_bytes_within(path, limit, anyhow::Error::msg)
}

/// `over` builds the error for a file past `limit`. Only agit's own read limits report
/// `ReadLimitExceeded`: a caller's private cap reported that way would tell an inspector that agit
/// cannot read a file it reads.
fn read_bytes_within(
    path: &Path,
    limit: usize,
    over: impl Fn(String) -> anyhow::Error,
) -> Result<Vec<u8>> {
    let (mut file, metadata) = open_regular_file(path)?;
    if metadata.len() > limit as u64 {
        return Err(over(format!(
            "{} exceeds the {limit}-byte limit",
            path.display()
        )));
    }

    // Read from the same open handle that was inspected above. The extra byte closes the
    // metadata/read growth race without ever allocating an attacker-controlled file size.
    let mut bytes = Vec::with_capacity((metadata.len() as usize).min(limit));
    Read::by_ref(&mut file)
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read {}", path.display()))?;
    if bytes.len() > limit {
        return Err(over(format!(
            "{} exceeds the {limit}-byte limit",
            path.display()
        )));
    }
    Ok(bytes)
}

fn materialize_worktree_ids(root: &Path, ids: &[String]) -> Result<String> {
    materialize_ids_with_limits(
        ids,
        MAX_EVENT_BYTES,
        MAX_MATERIALIZED_BYTES,
        |unique| inspect_worktree_event_sizes(root, unique),
        |unique, sizes, first_offsets, output| {
            read_worktree_events_into_output(root, unique, sizes, first_offsets, output)
        },
    )
}

fn inspect_worktree_event_sizes(root: &Path, ids: &[&str]) -> Result<Vec<usize>> {
    let mut sizes = Vec::new();
    sizes
        .try_reserve_exact(ids.len())
        .context("cannot allocate worktree event sizes")?;
    for id in ids {
        let path = event_destination(root, id, false)?;
        anyhow::ensure!(
            ensure_regular_file_or_missing(&path)?,
            "event {id} is missing at {}",
            path.display()
        );
        let (_file, metadata) = open_regular_file(&path)
            .with_context(|| format!("cannot inspect event {}", path.display()))?;
        let size = metadata.len();
        let size = usize::try_from(size).context("event size does not fit memory")?;
        sizes.push(size);
    }
    Ok(sizes)
}

fn read_worktree_events_into_output(
    root: &Path,
    ids: &[&str],
    sizes: &[usize],
    first_offsets: &[usize],
    output: &mut [u8],
) -> Result<()> {
    for (index, id) in ids.iter().enumerate() {
        let path = event_destination(root, id, false)?;
        anyhow::ensure!(
            ensure_regular_file_or_missing(&path)?,
            "event {id} is missing at {}",
            path.display()
        );
        let (mut file, metadata) = open_regular_file(&path)
            .with_context(|| format!("cannot open event {}", path.display()))?;
        let actual = usize::try_from(metadata.len()).context("event size does not fit memory")?;
        let expected = sizes[index];
        anyhow::ensure!(
            actual == expected,
            "event {id} changed size during materialization: expected {expected}, found {actual}"
        );
        let start = first_offsets[index];
        let end = start
            .checked_add(expected)
            .context("event output range overflow")?;
        let destination = output
            .get_mut(start..end)
            .with_context(|| format!("event {id} output range is out of bounds"))?;
        file.read_exact(destination)
            .with_context(|| format!("cannot read event {}", path.display()))?;
        let mut extra = [0u8; 1];
        anyhow::ensure!(
            file.read(&mut extra)
                .with_context(|| format!("cannot finish reading event {}", path.display()))?
                == 0,
            "event {id} grew during materialization"
        );
    }
    Ok(())
}

/// Stream the first line of a blob (up to the first newline or EOF); reaching `limit` with no
/// newline fails as over the limit. The child is killed as soon as the line is in hand: not one
/// byte of the remainder enters memory.
fn git_blob_first_line(
    repo_root: &Path,
    git_ref: &str,
    path: &str,
    limit: usize,
) -> Result<Option<String>> {
    use std::io::Read as _;
    let spec = format!("{git_ref}:{path}");
    let mut child = crate::infra::git_runtime::command()
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(repo_root)
        .args(["cat-file", "blob", &spec])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("cannot read {spec}"))?;
    let mut out = child.stdout.take().context("no stdout from git cat-file")?;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let line = loop {
        let n = out
            .read(&mut chunk)
            .with_context(|| format!("cannot read {spec}"))?;
        if n == 0 {
            break if buf.is_empty() { None } else { Some(buf) };
        }
        // The budget covers the trailing LF (the same accounting the event limit uses), and both
        // branches check **before** appending — if the newline branch skipped the check, a first
        // line over budget would go on into JSON parsing.
        if let Some(pos) = chunk[..n].iter().position(|b| *b == b'\n') {
            if buf.len() + pos + 1 > limit {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("first line of {spec} exceeds {limit} bytes");
            }
            buf.extend_from_slice(&chunk[..pos]);
            break Some(buf);
        }
        if buf.len() + n + 1 > limit {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("first line of {spec} exceeds {limit} bytes");
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let _ = child.kill();
    let _ = child.wait();
    match line {
        None => Ok(None),
        Some(bytes) => Ok(Some(
            String::from_utf8(bytes).with_context(|| format!("{spec} is not UTF-8"))?,
        )),
    }
}

fn git_blob_at(repo_root: &Path, git_ref: &str, path: &str, limit: usize) -> Result<Vec<u8>> {
    git_blob_with_policy(repo_root, git_ref, path, limit, ReadPolicy::AllowTransport)
}

#[cfg(feature = "secret-vault")]
pub(crate) fn metadata_local(repo_root: &Path, commit: &str) -> Result<meta::Meta> {
    immutable_local_oid(commit)?;
    let bytes = git_blob_with_policy(
        repo_root,
        commit,
        meta::FILE,
        meta::MAX_BYTES,
        ReadPolicy::LocalOnly,
    )?;
    meta::parse_strict(
        std::str::from_utf8(&bytes).context("session metadata is not UTF-8")?,
        commit,
    )
}

fn read_output(
    repo_root: &Path,
    policy: ReadPolicy,
    args: &[&str],
    _limit: usize,
) -> Result<std::process::Output> {
    let mut command = read_command(repo_root, policy);
    command.args(args);
    #[cfg(feature = "cli")]
    if let ReadPolicy::LocalInspection(deadline) | ReadPolicy::LocalRepository(deadline) = policy {
        return deadline.output(command, None, _limit);
    }
    Ok(command.output()?)
}

fn git_blob_with_policy(
    repo_root: &Path,
    git_ref: &str,
    path: &str,
    limit: usize,
    policy: ReadPolicy,
) -> Result<Vec<u8>> {
    #[cfg(feature = "cli")]
    if matches!(policy, ReadPolicy::AllowTransport | ReadPolicy::LocalOnly)
        && let Some(snapshot) = native::Snapshot::open(repo_root, git_ref)
        && let Ok(bytes) = snapshot.blob(path, limit)
    {
        return Ok(bytes);
    }
    let spec = format!("{git_ref}:{path}");
    let size = read_output(repo_root, policy, &["cat-file", "-s", &spec], 64)
        .with_context(|| format!("cannot inspect {spec}"))?;
    if !size.status.success() {
        anyhow::bail!(
            "cannot inspect {spec}: {}",
            String::from_utf8_lossy(&size.stderr).trim()
        );
    }
    let size: usize = String::from_utf8(size.stdout)
        .context("git cat-file -s returned non-UTF-8 output")?
        .trim()
        .parse()
        .with_context(|| format!("git returned an invalid size for {spec}"))?;
    if size > limit {
        return Err(ReadLimitExceeded(format!(
            "{spec} is {size} bytes, above the {limit}-byte limit"
        ))
        .into());
    }

    let output = read_output(repo_root, policy, &["cat-file", "blob", &spec], size)
        .with_context(|| format!("cannot read {spec}"))?;
    if !output.status.success() {
        anyhow::bail!(
            "cannot read {spec}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    if output.stdout.len() != size {
        anyhow::bail!(
            "git returned {} bytes for {spec}, expected {size}",
            output.stdout.len()
        );
    }
    Ok(output.stdout)
}

fn materialize_ids_at(repo_root: &Path, git_ref: &str, ids: &[String]) -> Result<String> {
    #[cfg(feature = "cli")]
    if let Some(snapshot) = native::Snapshot::open(repo_root, git_ref)
        && let Ok(text) = snapshot.materialize(ids)
    {
        return Ok(text);
    }
    materialize_ids_with_limits(
        ids,
        MAX_EVENT_BYTES,
        MAX_MATERIALIZED_BYTES,
        |unique| inspect_git_event_sizes(repo_root, git_ref, unique),
        |unique, sizes, first_offsets, output| {
            read_git_events_into_output(repo_root, git_ref, unique, sizes, first_offsets, output)
        },
    )
}

const MAX_BATCH_HEADER_BYTES: usize = 1024;

#[cfg(feature = "cli")]
const MAX_STATUS_BATCH_BYTES: usize = 8 * 1024 * 1024;

fn with_event_batch<T>(
    repo_root: &Path,
    git_ref: &str,
    ids: &[&str],
    mode: &str,
    policy: ReadPolicy,
    _sizes: Option<&[usize]>,
    consume: impl FnOnce(&mut dyn BufRead) -> Result<T>,
) -> Result<T> {
    #[cfg(feature = "cli")]
    if let ReadPolicy::LocalInspection(deadline) | ReadPolicy::LocalRepository(deadline) = policy {
        // Response buffering is limited by validated body sizes and bounded header framing.
        // Concurrent pipe I/O must finish before synchronous parsing can observe any bytes.
        let mut limit = ids
            .len()
            .checked_mul(MAX_BATCH_HEADER_BYTES + 1)
            .context("saved batch header budget overflow")?;
        if let Some(sizes) = _sizes {
            anyhow::ensure!(
                sizes.len() == ids.len(),
                "saved batch sizes differ from requests"
            );
            for size in sizes {
                limit = limit
                    .checked_add(*size)
                    .context("saved batch body budget overflow")?;
            }
        }
        // Framing cannot expand a small saved sequence into an unbounded response buffer.
        let limit = if matches!(policy, ReadPolicy::LocalInspection(_)) {
            limit.min(MAX_STATUS_BATCH_BYTES)
        } else {
            limit
        };
        use std::fmt::Write as _;
        let mut input = String::new();
        for id in ids {
            let path = meta::event_path(id)?;
            let length = git_ref
                .len()
                .checked_add(path.len())
                .and_then(|length| length.checked_add(2))
                .and_then(|length| length.checked_add(input.len()))
                .context("saved batch input budget overflow")?;
            anyhow::ensure!(
                !matches!(policy, ReadPolicy::LocalInspection(_))
                    || length <= MAX_STATUS_BATCH_BYTES,
                "saved batch input budget exceeded"
            );
            writeln!(input, "{git_ref}:{path}")?;
        }
        let mut command = read_command(repo_root, policy);
        command.args(["cat-file", mode]);
        let output = deadline.output(command, Some(input.as_bytes()), limit)?;
        anyhow::ensure!(
            output.status.success() && output.stderr.is_empty(),
            "saved event batch is unavailable"
        );
        let mut reader = std::io::Cursor::new(output.stdout);
        let value = consume(&mut reader)?;
        anyhow::ensure!(
            reader.position() == reader.get_ref().len() as u64,
            "saved event batch has trailing bytes"
        );
        return Ok(value);
    }
    let mut child = read_command(repo_root, policy)
        .args(["cat-file", mode])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot start git cat-file {mode}"))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::new(stdout);

    std::thread::scope(|scope| -> Result<T> {
        // Borrow the already-indexed ids instead of cloning up to a million request strings into a
        // second heap buffer. The writer must run concurrently because Git may fill stdout before
        // the request pipe accepts the complete sequence.
        let writer = scope.spawn(move || -> Result<()> {
            crate::domain::repo::suppress_pipe_signal(&stdin)?;
            for id in ids {
                let spec = format!("{git_ref}:{}", meta::event_path(id)?);
                stdin
                    .write_all(spec.as_bytes())
                    .context("cannot send event request to git cat-file")?;
                stdin
                    .write_all(b"\n")
                    .context("cannot terminate event request to git cat-file")?;
            }
            stdin.flush().context("cannot flush git cat-file requests")
        });

        let parsed = consume(&mut reader);
        if parsed.is_err() {
            let _ = child.kill();
        }
        let writer_result = writer
            .join()
            .map_err(|_| anyhow::anyhow!("git cat-file input writer panicked"))?;
        let output = child
            .wait_with_output()
            .with_context(|| format!("cannot wait for git cat-file {mode}"))?;
        let value = parsed?;
        writer_result?;
        if !output.status.success() {
            anyhow::bail!(
                "git cat-file {mode} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(value)
    })
}

fn inspect_git_event_sizes(repo_root: &Path, git_ref: &str, ids: &[&str]) -> Result<Vec<usize>> {
    inspect_git_event_sizes_with_policy(repo_root, git_ref, ids, ReadPolicy::AllowTransport)
}

fn inspect_git_event_sizes_with_policy(
    repo_root: &Path,
    git_ref: &str,
    ids: &[&str],
    policy: ReadPolicy,
) -> Result<Vec<usize>> {
    with_event_batch(
        repo_root,
        git_ref,
        ids,
        "--batch-check",
        policy,
        None,
        |reader| {
            let mut sizes = Vec::new();
            sizes
                .try_reserve_exact(ids.len())
                .context("cannot allocate git event sizes")?;
            for id in ids {
                let header = read_batch_header(reader)?;
                sizes.push(event_size_from_header(git_ref, id, &header)?);
            }
            Ok(sizes)
        },
    )
}

fn read_git_events_into_output(
    repo_root: &Path,
    git_ref: &str,
    ids: &[&str],
    sizes: &[usize],
    first_offsets: &[usize],
    output: &mut [u8],
) -> Result<()> {
    read_git_events_into_output_with_policy(
        repo_root,
        git_ref,
        ids,
        sizes,
        first_offsets,
        output,
        ReadPolicy::AllowTransport,
    )
}

fn read_git_events_into_output_with_policy(
    repo_root: &Path,
    git_ref: &str,
    ids: &[&str],
    sizes: &[usize],
    first_offsets: &[usize],
    output: &mut [u8],
    policy: ReadPolicy,
) -> Result<()> {
    with_event_batch(
        repo_root,
        git_ref,
        ids,
        "--batch",
        policy,
        Some(sizes),
        |reader| {
            for (index, id) in ids.iter().enumerate() {
                let header = read_batch_header(reader)?;
                let actual = event_size_from_header(git_ref, id, &header)?;
                let expected = sizes[index];
                anyhow::ensure!(
                    actual == expected,
                    "event {id} changed size between git batch passes: expected {expected}, found {actual}"
                );
                let start = first_offsets[index];
                let end = start
                    .checked_add(expected)
                    .context("event output range overflow")?;
                let destination = output
                    .get_mut(start..end)
                    .with_context(|| format!("event {id} output range is out of bounds"))?;
                reader
                    .read_exact(destination)
                    .with_context(|| format!("cannot read event {id} from git cat-file"))?;
                let mut separator = [0u8; 1];
                reader.read_exact(&mut separator)?;
                anyhow::ensure!(
                    separator == *b"\n",
                    "git cat-file --batch omitted the separator after event {id}"
                );
            }
            Ok(())
        },
    )
}

fn event_size_from_header(git_ref: &str, id: &str, header: &str) -> Result<usize> {
    let spec = format!("{git_ref}:{}", meta::event_path(id)?);
    if header.ends_with(" missing") {
        anyhow::bail!("event {id} is missing at {spec}");
    }
    let mut fields = header.split_whitespace();
    let oid = fields.next().context("batch header omitted object id")?;
    let object_type = fields.next().context("batch header omitted object type")?;
    let size: usize = fields
        .next()
        .context("batch header omitted object size")?
        .parse()
        .context("batch header contained an invalid object size")?;
    anyhow::ensure!(
        fields.next().is_none()
            && matches!(oid.len(), 40 | 64)
            && oid.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "unexpected git cat-file batch header `{header}`"
    );
    anyhow::ensure!(
        object_type == "blob",
        "event {id} at {spec} is a {object_type}, not a blob"
    );
    Ok(size)
}

fn read_batch_header<R: BufRead + ?Sized>(reader: &mut R) -> Result<String> {
    let mut header = Vec::with_capacity(96);
    loop {
        let available = reader.fill_buf()?;
        anyhow::ensure!(
            !available.is_empty(),
            "git cat-file ended before an object header"
        );
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(available.len(), |index| index + 1);
        anyhow::ensure!(
            header.len().saturating_add(take) <= MAX_BATCH_HEADER_BYTES,
            "git cat-file object header exceeds {MAX_BATCH_HEADER_BYTES} bytes"
        );
        header.extend_from_slice(&available[..take]);
        reader.consume(take);
        if newline.is_some() {
            header.pop();
            return String::from_utf8(header).context("git cat-file returned a non-UTF-8 header");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SID_A: &str = "agit-0123456789abcdef0123456789abcdef01234567";
    const SID_B: &str = "agit-fedcba9876543210fedcba9876543210fedcba98";

    fn envelope(session_id: &str, content: serde_json::Value) -> Envelope {
        Envelope {
            source: "codex".into(),
            session_id: session_id.into(),
            object_hash: transcript::object_hash(&content),
            content,
        }
    }

    fn line(session_id: &str, n: i64) -> String {
        envelope_line(&envelope(session_id, json!({"n": n})))
    }

    /// The first-line budget covers the trailing LF and both branches check before appending:
    /// this pins that a line whose newline falls just outside the budget is rejected while a line
    /// inside the boundary is allowed.
    #[test]
    fn blob_first_line_budget_counts_the_lf() {
        let d = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(d.path())
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(d.path().join("f"), "0123456\nrest\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "x"]);
        assert_eq!(
            git_blob_first_line(d.path(), "HEAD", "f", 8)
                .unwrap()
                .as_deref(),
            Some("0123456"),
            "a 7-byte body plus LF exactly fills the 8-byte budget"
        );
        let err = git_blob_first_line(d.path(), "HEAD", "f", 7)
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeds"), "{err}");
    }

    #[test]
    fn event_id_covers_the_full_canonical_envelope_and_final_lf() {
        let a = line(SID_A, 1);
        let b = line(SID_B, 1);
        assert_eq!(
            event_id(&a).unwrap(),
            hex::encode(Sha256::digest(a.as_bytes()))[..40]
        );
        assert_eq!(
            parse_envelope_line(&a).unwrap().object_hash,
            parse_envelope_line(&b).unwrap().object_hash,
            "content hash intentionally stays content-only"
        );
        assert_ne!(event_id(&a).unwrap(), event_id(&b).unwrap());
        assert!(event_id(a.trim_end_matches('\n')).is_err());
        assert_eq!(
            without_validation_cache(|| event_id(&a)).unwrap(),
            event_id(&a).unwrap()
        );
    }

    #[test]
    fn envelope_parser_rejects_noncanonical_or_tampered_bytes() {
        let valid = line(SID_A, 1);
        clear_validation_cache();
        let expected = without_validation_cache(|| parse_envelope_line(&valid)).unwrap();
        assert!(parse_envelope_line(&valid).is_ok());
        assert_eq!(
            parse_envelope_line(&valid).unwrap().content,
            expected.content
        );
        assert!(parse_envelope_line(&format!(" {valid}")).is_err());
        assert!(parse_envelope_line(&valid.replace("\n", "\r\n")).is_err());

        let mut value: serde_json::Value = serde_json::from_str(valid.trim_end()).unwrap();
        value["_object_hash"] = json!("0".repeat(40));
        let tampered = format!("{}\n", serde_json::to_string(&value).unwrap());
        assert!(parse_envelope_line(&tampered).is_err());
        assert!(event_id(&tampered).is_err());
        assert!(parse_envelopes("\n").is_err());
    }

    #[test]
    fn envelope_parser_rejects_unknown_fields_in_current_and_legacy_bytes() {
        let canonical = line(SID_A, 1);
        let mut value: serde_json::Value = serde_json::from_str(canonical.trim_end()).unwrap();
        value["unexpected"] = json!(true);
        let with_extra = format!("{}\n", serde_json::to_string(&value).unwrap());

        assert!(parse_envelope_line(&with_extra).is_err());
        assert!(canonical_v0(&with_extra).is_err());
    }

    #[test]
    fn v0_reader_canonicalizes_the_legacy_value_field_order() {
        let content = json!({"type":"system","subtype":"agit:__merge_start__"});
        let old = format!(
            "{}\n",
            json!({
                "_source": "codex",
                "_session_id": SID_A,
                "_object_hash": transcript::object_hash(&content),
                "content": content,
            })
        );
        assert!(old.starts_with("{\"_object_hash\""), "{old}");
        assert!(parse_envelope_line(&old).is_err());

        let canonical = canonical_v0(&old).unwrap();
        assert!(canonical.starts_with("{\"_source\""), "{canonical}");
        assert!(parse_envelope_line(&canonical).is_ok());
    }

    #[test]
    fn sequence_parser_is_strict_and_preserves_duplicates() {
        let id = "a".repeat(40);
        let text = format!("{id}\n{id}\n");
        assert_eq!(parse_sequence(&text).unwrap(), vec![id.clone(), id]);
        assert!(parse_sequence(&"A".repeat(40)).is_err());
        assert!(parse_sequence(&format!("{}\n\n", "a".repeat(40))).is_err());
        assert!(parse_sequence(&format!("{}\r\n", "a".repeat(40))).is_err());
    }

    #[test]
    fn materializer_reads_each_unique_body_once_into_the_final_output() {
        let first = line(SID_A, 1);
        let second = line(SID_A, 2);
        let third = line(SID_A, 3);
        let first_id = event_id(&first).unwrap();
        let second_id = event_id(&second).unwrap();
        let third_id = event_id(&third).unwrap();
        let ids = vec![
            first_id.clone(),
            second_id.clone(),
            first_id.clone(),
            third_id.clone(),
        ];
        let bodies = HashMap::from([
            (first_id.clone(), first.clone()),
            (second_id.clone(), second.clone()),
            (third_id.clone(), third.clone()),
        ]);
        let expanded = first.len() * 2 + second.len() + third.len();
        let inspections = std::cell::RefCell::new(HashMap::<String, usize>::new());
        let reads = std::cell::RefCell::new(HashMap::<String, usize>::new());

        let materialized = materialize_ids_with_limits(
            &ids,
            bodies.values().map(String::len).max().unwrap(),
            expanded,
            |unique| {
                Ok(unique
                    .iter()
                    .map(|id| {
                        *inspections
                            .borrow_mut()
                            .entry((*id).to_owned())
                            .or_default() += 1;
                        bodies[*id].len()
                    })
                    .collect())
            },
            |unique, sizes, first_offsets, output| {
                assert_eq!(
                    output.len(),
                    expanded,
                    "only the final body buffer is exposed"
                );
                for (index, id) in unique.iter().enumerate() {
                    *reads.borrow_mut().entry((*id).to_owned()).or_default() += 1;
                    let body = bodies[*id].as_bytes();
                    assert_eq!(body.len(), sizes[index]);
                    let start = first_offsets[index];
                    output[start..start + body.len()].copy_from_slice(body);
                }
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(materialized, format!("{first}{second}{first}{third}"));
        assert!(inspections.into_inner().values().all(|count| *count == 1));
        assert!(reads.into_inner().values().all(|count| *count == 1));
    }

    #[test]
    fn materializer_rejects_expansion_before_reading_any_body() {
        let first = line(SID_A, 1);
        let second = line(SID_A, 2);
        let first_id = event_id(&first).unwrap();
        let second_id = event_id(&second).unwrap();
        let ids = vec![first_id.clone(), second_id.clone(), first_id.clone()];
        let sizes = HashMap::from([(first_id, first.len()), (second_id, second.len())]);
        let expanded = first.len() * 2 + second.len();
        let body_pass_started = std::cell::Cell::new(false);

        let error = materialize_ids_with_limits(
            &ids,
            first.len().max(second.len()),
            expanded - 1,
            |unique| Ok(unique.iter().map(|id| sizes[*id]).collect()),
            |_, _, _, _| {
                body_pass_started.set(true);
                Ok(())
            },
        )
        .unwrap_err();

        assert!(
            error.to_string().contains("materialized transcript"),
            "{error:#}"
        );
        assert!(
            !body_pass_started.get(),
            "expanded size must be rejected before any event body read"
        );
    }

    #[test]
    fn pair_materializer_reads_the_union_once_and_preserves_mixed_order() {
        let first = line(SID_A, 1);
        let second = line(SID_A, 2);
        let third = line(SID_A, 3);
        let first_id = event_id(&first).unwrap();
        let second_id = event_id(&second).unwrap();
        let third_id = event_id(&third).unwrap();
        let log_ids = vec![
            first_id.clone(),
            second_id.clone(),
            first_id.clone(),
            third_id.clone(),
        ];
        let view_ids = vec![second_id.clone(), first_id.clone(), second_id.clone()];
        let bodies = HashMap::from([
            (first_id.clone(), first.clone()),
            (second_id.clone(), second.clone()),
            (third_id.clone(), third.clone()),
        ]);
        let expected_log = format!("{first}{second}{first}{third}");
        let expected_view = format!("{second}{first}{second}");
        let sequence_limit = expected_log.len().max(expected_view.len());
        let unique_limit = first.len() + second.len() + third.len();
        assert!(expected_log.len() + expected_view.len() > sequence_limit);
        let inspections = std::cell::RefCell::new(HashMap::<String, usize>::new());
        let reads = std::cell::RefCell::new(HashMap::<String, usize>::new());

        let (log, view) = materialize_pair_ids_with_limits(
            &log_ids,
            &view_ids,
            bodies.values().map(String::len).max().unwrap(),
            sequence_limit,
            unique_limit,
            |unique| {
                Ok(unique
                    .iter()
                    .map(|id| {
                        *inspections
                            .borrow_mut()
                            .entry((*id).to_owned())
                            .or_default() += 1;
                        bodies[*id].len()
                    })
                    .collect())
            },
            |unique, sizes, first_offsets, output| {
                for (index, id) in unique.iter().enumerate() {
                    *reads.borrow_mut().entry((*id).to_owned()).or_default() += 1;
                    let body = bodies[*id].as_bytes();
                    assert_eq!(body.len(), sizes[index]);
                    let start = first_offsets[index];
                    output[start..start + body.len()].copy_from_slice(body);
                }
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(log, expected_log);
        assert_eq!(view, expected_view);
        assert_eq!(inspections.borrow().len(), 3);
        assert!(inspections.into_inner().values().all(|count| *count == 1));
        assert_eq!(reads.borrow().len(), 3);
        assert!(reads.into_inner().values().all(|count| *count == 1));
    }

    #[test]
    fn pair_materializer_checks_sequence_union_and_reachability_before_body_reads() {
        let first = line(SID_A, 1);
        let second = line(SID_A, 2);
        let first_id = event_id(&first).unwrap();
        let second_id = event_id(&second).unwrap();
        let bodies = HashMap::from([
            (first_id.clone(), first.clone()),
            (second_id.clone(), second),
        ]);
        let body_passes = std::cell::Cell::new(0usize);

        let oversized_log = vec![first_id.clone(), first_id.clone()];
        let sequence_error = materialize_pair_ids_with_limits(
            &oversized_log,
            std::slice::from_ref(&first_id),
            first.len(),
            first.len(),
            first.len(),
            |unique| Ok(unique.iter().map(|id| bodies[*id].len()).collect()),
            |_, _, _, _| {
                body_passes.set(body_passes.get() + 1);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(
            sequence_error
                .to_string()
                .contains("materialized transcript"),
            "{sequence_error:#}"
        );
        assert_eq!(body_passes.get(), 0);

        let union_ids = vec![first_id.clone(), second_id.clone()];
        let unique_bytes = bodies[&first_id].len() + bodies[&second_id].len();
        let union_error = materialize_pair_ids_with_limits(
            &union_ids,
            std::slice::from_ref(&first_id),
            first.len().max(bodies[&second_id].len()),
            unique_bytes,
            unique_bytes - 1,
            |unique| Ok(unique.iter().map(|id| bodies[*id].len()).collect()),
            |_, _, _, _| {
                body_passes.set(body_passes.get() + 1);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(
            union_error.to_string().contains("unique event bytes"),
            "{union_error:#}"
        );
        assert_eq!(body_passes.get(), 0);

        let reachability_error = materialize_pair_ids_with_limits(
            std::slice::from_ref(&first_id),
            std::slice::from_ref(&second_id),
            first.len(),
            first.len() * 2,
            first.len() * 2,
            |_| {
                panic!("unreachable VIEW must fail before object inspection");
            },
            |_, _, _, _| {
                panic!("unreachable VIEW must fail before body reads");
            },
        )
        .unwrap_err();
        assert!(
            reachability_error.to_string().contains("not reachable"),
            "{reachability_error:#}"
        );
    }

    #[test]
    fn raw_event_line_limit_is_checked_before_json_parsing() {
        validate_envelope_input_bounds_with_limits("LOG", "abc\n", 4, 32, 2).unwrap();
        let oversized =
            validate_envelope_input_bounds_with_limits("LOG", "abcd\n", 4, 32, 2).unwrap_err();
        assert!(oversized.to_string().contains("4-byte"), "{oversized:#}");
        assert!(
            validate_envelope_input_bounds_with_limits("LOG", "a\nabcde", 4, 32, 2)
                .unwrap_err()
                .to_string()
                .contains("4-byte")
        );
        assert!(
            validate_envelope_input_bounds_with_limits("LOG", "a\nb\n", 8, 32, 1)
                .unwrap_err()
                .to_string()
                .contains("1 events")
        );
        assert!(
            validate_envelope_input_bounds_with_limits("LOG", "unterminated", 32, 4, 2)
                .unwrap_err()
                .to_string()
                .contains("snapshot limit")
        );
    }

    #[test]
    fn attributes_replace_the_managed_block_and_preserve_user_rules() {
        let first = attributes_text(Some("*.bin binary\n"));
        let defaults = first.find(DEFAULTS_BEGIN).unwrap();
        let user = first.find("*.bin binary").unwrap();
        let objects = first.find(OBJECTS_BEGIN).unwrap();
        assert!(defaults < user && user < objects, "{first}");
        assert_eq!(first.matches(DEFAULTS_BEGIN).count(), 1);
        assert_eq!(first.matches(OBJECTS_BEGIN).count(), 1);
        assert_eq!(attributes_text(Some(&first)), first, "must be idempotent");

        let changed = first.replace("LOG        -text -merge", "LOG merge=union");
        let repaired = attributes_text(Some(&changed));
        assert!(repaired.contains("*.bin binary"));
        assert!(repaired.contains("LOG        -text -merge"));
        assert!(!repaired.contains("LOG merge=union"));
    }

    #[test]
    fn malformed_attributes_marker_never_discards_the_user_tail() {
        let existing = format!("*.bin binary\n{OBJECTS_BEGIN}\nkeep-this-tail -text\n");
        let preview = attributes_text(Some(&existing));
        assert!(preview.contains("keep-this-tail -text"), "{preview}");
        let error = attributes_text_strict(Some(&existing)).unwrap_err();
        assert!(error.to_string().contains("no end marker"), "{error:#}");

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(meta::ATTRS_FILE), &existing).unwrap();
        let event = line(SID_A, 1);
        let error = write_snapshot(dir.path(), &event, &event).unwrap_err();
        assert!(error.to_string().contains("no end marker"), "{error:#}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(meta::ATTRS_FILE)).unwrap(),
            existing
        );
        assert!(!dir.path().join(meta::LOG_FILE).exists());
        assert!(!dir.path().join(meta::EVENTS_DIR).exists());
    }

    #[cfg(unix)]
    #[test]
    fn attributes_symlink_is_rejected_without_touching_its_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("attributes");
        std::fs::write(&target, "outside bytes\n").unwrap();
        symlink(&target, dir.path().join(meta::ATTRS_FILE)).unwrap();

        let error = ensure_attributes(dir.path()).unwrap_err();
        assert!(error.to_string().contains("regular file"), "{error:#}");
        assert_eq!(std::fs::read_to_string(target).unwrap(), "outside bytes\n");
    }

    #[test]
    fn attributes_preserve_user_binary_rules_but_force_storage_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::domain::repo::Repo::init(dir.path()).unwrap();
        std::fs::write(
            dir.path().join(meta::ATTRS_FILE),
            attributes_text(Some("*.bin binary\nevents/** text merge=union diff\n")).as_bytes(),
        )
        .unwrap();
        let event = "events/a/b/c/d/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let attrs = repo
            .git(&[
                "check-attr",
                "text",
                "binary",
                "merge",
                "diff",
                "--",
                "asset.bin",
                event,
            ])
            .unwrap();
        assert!(attrs.contains("asset.bin: binary: set"), "{attrs}");
        assert!(attrs.contains("asset.bin: text: unset"), "{attrs}");
        assert!(attrs.contains(&format!("{event}: text: unset")), "{attrs}");
        assert!(attrs.contains(&format!("{event}: merge: unset")), "{attrs}");
        assert!(attrs.contains(&format!("{event}: diff: unset")), "{attrs}");
    }

    #[test]
    fn autocrlf_clone_keeps_content_addressed_bytes_exact() {
        let source_dir = tempfile::tempdir().unwrap();
        let source = crate::domain::repo::Repo::init(source_dir.path()).unwrap();
        source.git(&["config", "commit.gpgsign", "false"]).unwrap();
        let event = line(SID_A, 1);
        write_snapshot(source.root(), &event, &event).unwrap();
        let snapshot = meta::Meta::new(SID_A.into(), "codex".into(), "/repo".into());
        meta::write(source.root(), &snapshot).unwrap();
        source.add_all().unwrap();
        source.commit("v1").unwrap();

        let checkout_parent = tempfile::tempdir().unwrap();
        let checkout = checkout_parent.path().join("clone");
        let output = std::process::Command::new("git")
            .args(["-c", "core.autocrlf=true", "clone", "--no-local"])
            .arg(source.root())
            .arg(&checkout)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );

        let id = event_id(&event).unwrap();
        assert_eq!(
            std::fs::read(checkout.join(meta::event_path(&id).unwrap())).unwrap(),
            event.as_bytes()
        );
        assert_eq!(
            materialize_worktree(&checkout, meta::LOG_FILE).unwrap(),
            event
        );
    }

    #[test]
    fn manual_merge_conflicts_without_writing_markers_into_log() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::domain::repo::Repo::init(dir.path()).unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        let base = line(SID_A, 1);
        write_snapshot(repo.root(), &base, &base).unwrap();
        meta::write(
            repo.root(),
            &meta::Meta::new(SID_A.into(), "codex".into(), "/repo".into()),
        )
        .unwrap();
        repo.add_all().unwrap();
        repo.commit("base").unwrap();

        repo.git(&["checkout", "-q", "-b", "side"]).unwrap();
        let side = format!("{base}{}", line(SID_A, 2));
        write_snapshot(repo.root(), &side, &side).unwrap();
        repo.add_all().unwrap();
        repo.commit("side").unwrap();

        repo.git(&["checkout", "-q", "main"]).unwrap();
        let ours = format!("{base}{}", line(SID_A, 3));
        write_snapshot(repo.root(), &ours, &ours).unwrap();
        repo.add_all().unwrap();
        repo.commit("ours").unwrap();
        let ours_log = std::fs::read(repo.root().join(meta::LOG_FILE)).unwrap();

        assert!(repo.git(&["merge", "--no-commit", "side"]).is_err());
        let conflicted = std::fs::read(repo.root().join(meta::LOG_FILE)).unwrap();
        assert_eq!(conflicted, ours_log);
        assert!(
            !conflicted
                .windows(b"<<<<<<<".len())
                .any(|w| w == b"<<<<<<<")
        );
        repo.git(&["merge", "--abort"]).unwrap();
    }

    #[test]
    fn snapshot_files_is_pure_and_contains_sequences_and_event_union() {
        let first = line(SID_A, 1);
        let second = line(SID_A, 2);
        let files = snapshot_files(
            &format!("{first}{second}{first}"),
            &format!("{second}{first}"),
        )
        .unwrap();
        assert_eq!(files.len(), 4, "two sequences plus two unique events");
        assert!(!files.contains_key(meta::ATTRS_FILE));
        assert_eq!(
            std::str::from_utf8(&files[meta::LOG_FILE])
                .unwrap()
                .lines()
                .count(),
            3
        );
        assert_eq!(
            std::str::from_utf8(&files[meta::VIEW_FILE])
                .unwrap()
                .lines()
                .count(),
            2
        );
    }

    #[test]
    fn snapshot_log_rejects_invalid_or_over_budget_input_without_advancing() {
        let valid = line(SID_A, 1);
        let mut log: SnapshotLog = SnapshotLog {
            bytes: MAX_MATERIALIZED_BYTES - valid.len(),
            ..SnapshotLog::default()
        };
        assert!(log.push("invalid\n").is_err());
        assert!(log.ids.is_empty());
        assert!(log.files.is_empty());
        log.push(&valid).unwrap();
        assert_eq!(log.bytes, MAX_MATERIALIZED_BYTES);
        assert!(log.push(&valid).is_err());
        let (ids, files) = log.into_parts();
        assert_eq!(ids, vec![event_id(&valid).unwrap()]);
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn snapshot_streaming_preserves_strict_validation_for_shared_and_distinct_views() {
        let valid = line(SID_A, 1);
        let mut tampered: serde_json::Value = serde_json::from_str(&valid).unwrap();
        tampered["content"] = serde_json::json!({"changed": true});
        let invalid = [
            valid.trim_end().to_owned(),
            format!(" {valid}"),
            valid.replace('\n', "\r\n"),
            format!("{tampered}\n"),
            "\n".to_owned(),
        ];
        for bytes in invalid {
            assert!(snapshot_files(&bytes, &bytes).is_err());
            assert!(snapshot_files(&valid, &bytes).is_err());
            assert!(snapshot_files(&bytes, "").is_err());
        }
        let repeated = format!("{valid}{valid}");
        let files = snapshot_files(&repeated, &repeated).unwrap();
        assert_eq!(files[meta::LOG_FILE], files[meta::VIEW_FILE]);
        assert_eq!(files.len(), 3);
        assert_eq!(snapshot_files("", "").unwrap().len(), 2);
    }

    #[test]
    fn legacy_view_only_events_become_reachable_once_without_changing_view() {
        let first = line(SID_A, 1);
        let view_only = line(SID_A, 2);
        let view = format!("{first}{view_only}{view_only}");
        let upgraded = make_view_reachable(&first, &view).unwrap();

        assert_eq!(upgraded, format!("{first}{view_only}"));
        let files = snapshot_files(&upgraded, &view).unwrap();
        assert_eq!(
            parse_sequence(std::str::from_utf8(&files[meta::VIEW_FILE]).unwrap())
                .unwrap()
                .len(),
            3,
            "VIEW multiplicity is preserved"
        );
    }

    #[test]
    fn snapshot_roundtrips_and_keeps_user_attributes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(meta::ATTRS_FILE), "*.bin binary\n").unwrap();
        let first = line(SID_A, 1);
        let second = line(SID_A, 2);
        let log = format!("{first}{second}{first}");
        let view = format!("{second}{first}");

        write_snapshot(dir.path(), &log, &view).unwrap();
        write_snapshot(dir.path(), &log, &view).unwrap();
        let mut snapshot_meta = meta::Meta::new(SID_A.into(), "codex".into(), "/r".into());
        snapshot_meta.layout = LayoutVersion::V1;
        meta::write(dir.path(), &snapshot_meta).unwrap();

        assert_eq!(
            materialize_worktree(dir.path(), meta::LOG_FILE).unwrap(),
            log
        );
        assert_eq!(
            materialize_worktree(dir.path(), meta::VIEW_FILE).unwrap(),
            view
        );
        let attrs = std::fs::read_to_string(dir.path().join(meta::ATTRS_FILE)).unwrap();
        assert!(attrs.contains("*.bin binary\n"));
        assert_eq!(attrs.matches(DEFAULTS_BEGIN).count(), 1);
        assert_eq!(attrs.matches(OBJECTS_BEGIN).count(), 1);

        let first_id = event_id(&first).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(meta::event_path(&first_id).unwrap())).unwrap(),
            first
        );
    }

    #[test]
    fn existing_event_size_is_rejected_without_unbounded_read_or_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let event = line(SID_A, 1);
        let id = event_id(&event).unwrap();
        let path = dir.path().join(meta::event_path(&id).unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = std::fs::File::create(&path).unwrap();
        file.set_len((MAX_EVENT_BYTES + 1) as u64).unwrap();

        let error = write_snapshot(dir.path(), &event, &event).unwrap_err();
        assert!(error.to_string().contains("exceeds"), "{error:#}");
        assert_eq!(
            std::fs::metadata(path).unwrap().len(),
            (MAX_EVENT_BYTES + 1) as u64
        );
        assert!(!dir.path().join(meta::LOG_FILE).exists());
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_rejects_symlinked_event_root_without_writing_outside_repo() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), dir.path().join(meta::EVENTS_DIR)).unwrap();
        let event = line(SID_A, 1);

        let error = write_snapshot(dir.path(), &event, &event).unwrap_err();
        assert!(error.to_string().contains("symlink"), "{error:#}");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        assert!(!dir.path().join(meta::LOG_FILE).exists());
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_rejects_symlinked_legacy_parent_before_any_write_or_delete() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_log = outside.path().join("log.jsonl");
        std::fs::write(&outside_log, "outside legacy bytes\n").unwrap();
        symlink(outside.path(), dir.path().join("session")).unwrap();
        let event = line(SID_A, 1);

        let error = write_snapshot(dir.path(), &event, &event).unwrap_err();
        assert!(error.to_string().contains("symlink"), "{error:#}");
        assert_eq!(
            std::fs::read_to_string(outside_log).unwrap(),
            "outside legacy bytes\n"
        );
        assert!(!dir.path().join(meta::LOG_FILE).exists());
        assert!(!dir.path().join(meta::EVENTS_DIR).exists());
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_rejects_symlinked_shard_or_final_event() {
        use std::os::unix::fs::symlink;

        let event = line(SID_A, 1);
        let id = event_id(&event).unwrap();
        let relative = meta::event_path(&id).unwrap();

        let shard_case = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(shard_case.path().join(meta::EVENTS_DIR)).unwrap();
        symlink(
            outside_dir.path(),
            shard_case.path().join(meta::EVENTS_DIR).join(&id[..1]),
        )
        .unwrap();
        assert!(write_snapshot(shard_case.path(), &event, &event).is_err());
        assert_eq!(std::fs::read_dir(outside_dir.path()).unwrap().count(), 0);

        let final_case = tempfile::tempdir().unwrap();
        let final_path = final_case.path().join(relative);
        std::fs::create_dir_all(final_path.parent().unwrap()).unwrap();
        let outside_file = final_case.path().join("outside-event-target");
        std::fs::write(&outside_file, b"outside bytes\n").unwrap();
        symlink(&outside_file, &final_path).unwrap();
        let error = write_snapshot(final_case.path(), &event, &event).unwrap_err();
        assert!(error.to_string().contains("regular file"), "{error:#}");
        assert_eq!(std::fs::read(&outside_file).unwrap(), b"outside bytes\n");
        assert!(!final_case.path().join(meta::LOG_FILE).exists());
    }

    #[test]
    fn snapshot_rejects_view_events_outside_log() {
        let dir = tempfile::tempdir().unwrap();
        let error = write_snapshot(dir.path(), &line(SID_A, 1), &line(SID_A, 2)).unwrap_err();
        assert!(error.to_string().contains("not reachable"));
        assert!(!dir.path().join(meta::LOG_FILE).exists());
    }

    #[test]
    fn v1_readers_reject_view_objects_that_are_not_reachable_from_log() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::domain::repo::Repo::init(dir.path()).unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        let log_line = line(SID_A, 1);
        let foreign = line(SID_A, 2);
        write_snapshot(dir.path(), &log_line, &log_line).unwrap();
        let foreign_id = event_id(&foreign).unwrap();
        let foreign_path = dir.path().join(meta::event_path(&foreign_id).unwrap());
        std::fs::create_dir_all(foreign_path.parent().unwrap()).unwrap();
        std::fs::write(&foreign_path, foreign).unwrap();
        std::fs::write(
            dir.path().join(meta::VIEW_FILE),
            sequence_text(std::slice::from_ref(&foreign_id)).unwrap(),
        )
        .unwrap();
        meta::write(
            dir.path(),
            &meta::Meta::new(SID_A.into(), "codex".into(), "/r".into()),
        )
        .unwrap();

        assert!(
            materialize_worktree(dir.path(), meta::VIEW_FILE)
                .unwrap_err()
                .to_string()
                .contains("not reachable")
        );
        repo.add_all().unwrap();
        repo.commit("unreachable view").unwrap();
        assert!(
            materialize_at(dir.path(), "HEAD", meta::VIEW_FILE)
                .unwrap_err()
                .to_string()
                .contains("not reachable")
        );
    }

    #[test]
    fn worktree_materializer_dual_reads_v0() {
        let dir = tempfile::tempdir().unwrap();
        let mut snapshot_meta = meta::Meta::new(SID_A.into(), "codex".into(), "/r".into());
        snapshot_meta.layout = LayoutVersion::V0;
        meta::write(dir.path(), &snapshot_meta).unwrap();
        let log = line(SID_A, 1);
        std::fs::write(dir.path().join(meta::LEGACY_LOG_FILE), &log).unwrap();
        assert_eq!(
            materialize_worktree(dir.path(), meta::LOG_FILE).unwrap(),
            log
        );
    }

    /// Explicit layout preserves storage validation without reopening the metadata file.
    #[test]
    fn worktree_materializer_with_layout_matches_metadata_dispatch() {
        for layout in [LayoutVersion::V0, LayoutVersion::V1] {
            let dir = tempfile::tempdir().unwrap();
            let log = format!("{}{}", line(SID_A, 1), line(SID_A, 2));
            let view = line(SID_A, 2);
            let mut snapshot_meta = meta::Meta::new(SID_A.into(), "codex".into(), "/r".into());
            snapshot_meta.layout = layout;
            meta::write(dir.path(), &snapshot_meta).unwrap();
            match layout {
                LayoutVersion::V0 => {
                    std::fs::write(dir.path().join(meta::LEGACY_LOG_FILE), &log).unwrap();
                    std::fs::write(dir.path().join(meta::LEGACY_VIEW_FILE), &view).unwrap();
                }
                LayoutVersion::V1 => write_snapshot(dir.path(), &log, &view).unwrap(),
            }
            for (sequence, expected) in [(meta::LOG_FILE, &log), (meta::VIEW_FILE, &view)] {
                assert_eq!(
                    materialize_worktree(dir.path(), sequence).unwrap(),
                    *expected
                );
                assert_eq!(
                    materialize_worktree_with_layout(dir.path(), sequence, layout).unwrap(),
                    *expected
                );
            }
            std::fs::remove_file(dir.path().join(meta::FILE)).unwrap();
            assert!(materialize_worktree(dir.path(), meta::LOG_FILE).is_err());
            assert_eq!(
                materialize_worktree_with_layout(dir.path(), meta::LOG_FILE, layout).unwrap(),
                log
            );
            assert!(materialize_worktree_with_layout(dir.path(), "other", layout).is_err());
        }
    }

    /// Descriptor validation must not change the inclusive byte limit for regular files.
    #[test]
    fn capped_storage_reader_preserves_limits_and_rejects_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record");
        let bytes = b"fixture";
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(read_bytes_capped(&path, bytes.len()).unwrap(), bytes);
        assert!(read_bytes_capped(&path, bytes.len() - 1).is_err());
        assert!(read_bytes_capped(dir.path(), bytes.len()).is_err());
        assert!(read_bytes_capped(&dir.path().join("absent"), bytes.len()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// A regular-file precheck cannot authorize a replacement symlink or blocking carrier.
    #[cfg(unix)]
    #[test]
    fn capped_storage_reader_rejects_replacements_after_precheck() {
        use std::os::unix::ffi::OsStrExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record");
        let foreign = dir.path().join("foreign");
        let private = b"PRIVATE-SENTINEL";
        std::fs::write(&foreign, private).unwrap();
        std::fs::write(&path, b"original").unwrap();
        assert!(ensure_regular_file_or_missing(&path).unwrap());
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&foreign, &path).unwrap();
        let error = read_bytes_capped(&path, private.len()).unwrap_err();
        assert!(!format!("{error:#}").contains("PRIVATE-SENTINEL"));
        assert_eq!(std::fs::read(&foreign).unwrap(), private);
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"original").unwrap();
        assert!(ensure_regular_file_or_missing(&path).unwrap());
        std::fs::remove_file(&path).unwrap();
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        let (sent, received) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let result = read_bytes_capped(&path, private.len()).map_err(|error| error.to_string());
            let _ = sent.send(result);
        });
        let error = received
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("capped storage inspection blocked on a FIFO")
            .unwrap_err();
        assert!(error.contains("regular file"), "{error}");
        reader.join().unwrap();
    }

    /// Event-size observations cannot authorize a different carrier during materialization.
    #[cfg(unix)]
    #[test]
    fn worktree_event_reader_refuses_replacement_after_size_inspection() {
        let dir = tempfile::tempdir().unwrap();
        let event = line(SID_A, 1);
        write_snapshot(dir.path(), &event, &event).unwrap();
        let id = event_id(&event).unwrap();
        let ids = [id.as_str()];
        let sizes = inspect_worktree_event_sizes(dir.path(), &ids).unwrap();
        let path = event_destination(dir.path(), &id, false).unwrap();
        let foreign = dir.path().join("foreign-event");
        std::fs::write(&foreign, &event).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&foreign, &path).unwrap();
        let mut output = vec![0; sizes[0]];
        assert!(
            read_worktree_events_into_output(dir.path(), &ids, &sizes, &[0], &mut output).is_err()
        );
        assert_eq!(output, vec![0; sizes[0]]);
        assert_eq!(std::fs::read(&foreign).unwrap(), event.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn worktree_materializer_refuses_symlinked_event_objects() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let event = line(SID_A, 1);
        write_snapshot(dir.path(), &event, &event).unwrap();
        meta::write(
            dir.path(),
            &meta::Meta::new(SID_A.into(), "codex".into(), "/r".into()),
        )
        .unwrap();
        let id = event_id(&event).unwrap();
        let path = dir.path().join(meta::event_path(&id).unwrap());
        let outside = dir.path().join("outside-event");
        std::fs::write(&outside, &event).unwrap();
        std::fs::remove_file(&path).unwrap();
        symlink(&outside, &path).unwrap();

        let error = materialize_worktree(dir.path(), meta::LOG_FILE).unwrap_err();
        assert!(error.to_string().contains("regular file"), "{error:#}");
    }

    #[test]
    fn materialize_at_batch_reads_v1_and_dual_reads_v0_history() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::domain::repo::Repo::init(dir.path()).unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();

        let old_line = line(SID_A, 0);
        let mut old_meta = meta::Meta::new(SID_A.into(), "codex".into(), "/r".into());
        old_meta.layout = LayoutVersion::V0;
        meta::write(dir.path(), &old_meta).unwrap();
        std::fs::write(dir.path().join(meta::LEGACY_LOG_FILE), &old_line).unwrap();
        repo.add_all().unwrap();
        repo.commit("v0").unwrap();
        let v0 = repo.git(&["rev-parse", "HEAD"]).unwrap();

        assert_eq!(
            materialize_at(dir.path(), &v0, meta::LOG_FILE).unwrap(),
            old_line
        );

        let new_line = line(SID_A, 1);
        let log = format!("{old_line}{new_line}{old_line}");
        write_snapshot(dir.path(), &log, &new_line).unwrap();
        let new_meta = meta::Meta::new(SID_A.into(), "codex".into(), "/r".into());
        meta::write(dir.path(), &new_meta).unwrap();
        repo.add_all().unwrap();
        repo.commit("v1").unwrap();

        assert_eq!(
            materialize_at(dir.path(), "HEAD", meta::LOG_FILE).unwrap(),
            log
        );
        assert_eq!(
            materialize_at(dir.path(), "HEAD", meta::VIEW_FILE).unwrap(),
            new_line
        );

        #[cfg(feature = "cli")]
        {
            let commit = repo.git(&["rev-parse", "HEAD"]).unwrap();
            repo.git(&["repack", "-ad"]).unwrap();
            let linked_root = tempfile::tempdir().unwrap();
            let linked = linked_root.path().join("checkout");
            repo.git(&[
                "worktree",
                "add",
                "--detach",
                linked.to_str().unwrap(),
                &commit,
            ])
            .unwrap();
            let snapshot = native::Snapshot::open(&linked, &commit).unwrap();
            let sequence = snapshot
                .blob(meta::LOG_FILE, MAX_MATERIALIZED_BYTES)
                .unwrap();
            let ids = parse_sequence(std::str::from_utf8(&sequence).unwrap()).unwrap();
            assert_eq!(snapshot.materialize(&ids).unwrap(), log);
            assert_eq!(snapshot.materialize_bounded(&ids, log.len()).unwrap(), log);
            assert!(
                snapshot
                    .materialize_bounded(&ids, log.len() - 1)
                    .unwrap_err()
                    .downcast_ref::<ReadLimitExceeded>()
                    .is_some()
            );
            assert_eq!(
                identity_log_at(&linked, &commit, LayoutVersion::V1, log.len()).unwrap(),
                log
            );
            assert!(identity_log_at(&linked, &commit, LayoutVersion::V1, log.len() - 1).is_err());
            let mut visited = String::new();
            let bytes = visit_native_identity_log_at(
                &linked,
                &commit,
                LayoutVersion::V1,
                log.len(),
                |envelope| {
                    visited.push_str(&envelope_line(envelope));
                    Ok(())
                },
                &mut |_, _| {},
            )
            .unwrap()
            .unwrap();
            assert_eq!(bytes, log.len());
            assert_eq!(visited, log);
            let mut visits = 0;
            assert!(
                visit_native_identity_log_at(
                    &linked,
                    &commit,
                    LayoutVersion::V1,
                    log.len() - 1,
                    |_| {
                        visits += 1;
                        Ok(())
                    },
                    &mut |_, _| {},
                )
                .unwrap()
                .is_err()
            );
            assert_eq!(visits, 0);
            assert_eq!(
                materialize_at(&linked, &commit, meta::LOG_FILE).unwrap(),
                log
            );
            let error = snapshot
                .blob(meta::LOG_FILE, sequence.len() - 1)
                .unwrap_err();
            assert!(error.downcast_ref::<ReadLimitExceeded>().is_some());
            assert!(snapshot.blob("missing", MAX_EVENT_BYTES).is_err());
            drop(snapshot);
            repo.git(&["worktree", "remove", linked.to_str().unwrap()])
                .unwrap();

            let event = meta::event_path(&event_id(&new_line).unwrap()).unwrap();
            std::fs::write(dir.path().join(event), &old_line).unwrap();
            repo.add_all().unwrap();
            repo.commit("corrupt event").unwrap();
            let corrupt = repo.git(&["rev-parse", "HEAD"]).unwrap();
            assert!(
                native::Snapshot::open(dir.path(), &corrupt)
                    .unwrap()
                    .materialize(&ids)
                    .is_err()
            );
            assert!(materialize_at(dir.path(), &corrupt, meta::LOG_FILE).is_err());
            assert!(identity_log_at(dir.path(), &corrupt, LayoutVersion::V1, log.len()).is_err());
            assert!(
                visit_native_identity_log_at(
                    dir.path(),
                    &corrupt,
                    LayoutVersion::V1,
                    log.len(),
                    |_| Ok(()),
                    &mut |_, _| {},
                )
                .unwrap()
                .is_err()
            );
        }
    }

    #[cfg(feature = "cli")]
    #[test]
    fn local_log_reads_immutable_history_without_view_and_bounds_expansion() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::domain::repo::Repo::init(dir.path()).unwrap();
        let event = line(SID_A, 1);
        let log = event.repeat(4);
        write_snapshot(dir.path(), &log, &event).unwrap();
        std::fs::write(dir.path().join(meta::VIEW_FILE), "unreadable view").unwrap();
        meta::write(
            dir.path(),
            &meta::Meta::new(SID_A.into(), "codex".into(), "/r".into()),
        )
        .unwrap();
        repo.add_all().unwrap();
        repo.commit("saved history").unwrap();
        let commit = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let mut work = LocalReadBudget::new(20_000);
        assert_eq!(
            materialize_log_local(
                dir.path(),
                &commit,
                LayoutVersion::V1,
                log.len(),
                MAX_SEQUENCE_EVENTS,
                &mut work
            )
            .unwrap(),
            log
        );
        assert_eq!(
            work.read_bytes(),
            std::fs::read(dir.path().join(meta::LOG_FILE))
                .unwrap()
                .len()
                + event.len()
        );
        assert!(
            materialize_log_local(
                dir.path(),
                "HEAD",
                LayoutVersion::V1,
                log.len(),
                MAX_SEQUENCE_EVENTS,
                &mut LocalReadBudget::new(20_000)
            )
            .is_err()
        );
        assert!(
            materialize_log_local(
                dir.path(),
                &commit,
                LayoutVersion::V1,
                log.len(),
                3,
                &mut LocalReadBudget::new(20_000)
            )
            .is_err()
        );
        assert_eq!(
            materialize_log_local(
                dir.path(),
                &commit,
                LayoutVersion::V1,
                log.len(),
                4,
                &mut LocalReadBudget::new(20_000)
            )
            .unwrap(),
            log
        );
        assert!(
            materialize_log_local(
                dir.path(),
                &commit,
                LayoutVersion::V1,
                log.len() - 1,
                MAX_SEQUENCE_EVENTS,
                &mut LocalReadBudget::new(20_000)
            )
            .is_err()
        );
        std::fs::write(dir.path().join(meta::LOG_FILE), "not the saved history").unwrap();
        assert_eq!(
            materialize_log_local(
                dir.path(),
                &commit,
                LayoutVersion::V1,
                log.len(),
                MAX_SEQUENCE_EVENTS,
                &mut LocalReadBudget::new(20_000)
            )
            .unwrap(),
            log
        );
        let event_path = meta::event_path(&event_id(&event).unwrap()).unwrap();
        std::fs::remove_file(dir.path().join(event_path)).unwrap();
        std::fs::write(
            dir.path().join(meta::LOG_FILE),
            sequence_text(&[event_id(&event).unwrap()]).unwrap(),
        )
        .unwrap();
        repo.add_all().unwrap();
        repo.commit("missing saved event").unwrap();
        let broken = repo.git(&["rev-parse", "HEAD"]).unwrap();
        assert!(
            materialize_log_local(
                dir.path(),
                &broken,
                LayoutVersion::V1,
                log.len(),
                MAX_SEQUENCE_EVENTS,
                &mut LocalReadBudget::new(20_000)
            )
            .is_err()
        );
    }

    #[cfg(feature = "cli")]
    #[test]
    fn local_legacy_log_keeps_occurrences_and_refuses_malformed_envelopes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::domain::repo::Repo::init(dir.path()).unwrap();
        let event = line(SID_A, 2);
        std::fs::create_dir_all(dir.path().join("session")).unwrap();
        std::fs::write(dir.path().join(meta::LEGACY_LOG_FILE), event.repeat(2)).unwrap();
        repo.add_all().unwrap();
        repo.commit("legacy history").unwrap();
        let commit = repo.git(&["rev-parse", "HEAD"]).unwrap();
        assert_eq!(
            materialize_log_local(
                dir.path(),
                &commit,
                LayoutVersion::V0,
                event.len() * 2,
                MAX_SEQUENCE_EVENTS,
                &mut LocalReadBudget::new(20_000)
            )
            .unwrap(),
            event.repeat(2)
        );
        assert!(
            materialize_log_local(
                dir.path(),
                &commit,
                LayoutVersion::V0,
                event.len(),
                MAX_SEQUENCE_EVENTS,
                &mut LocalReadBudget::new(20_000)
            )
            .is_err()
        );
        assert!(
            materialize_log_local(
                dir.path(),
                &commit,
                LayoutVersion::V0,
                event.len() * 2,
                1,
                &mut LocalReadBudget::new(20_000)
            )
            .is_err()
        );
        std::fs::write(dir.path().join(meta::LEGACY_LOG_FILE), "{}\n").unwrap();
        repo.add_all().unwrap();
        repo.commit("invalid legacy history").unwrap();
        let broken = repo.git(&["rev-parse", "HEAD"]).unwrap();
        assert!(
            materialize_log_local(
                dir.path(),
                &broken,
                LayoutVersion::V0,
                1024,
                MAX_SEQUENCE_EVENTS,
                &mut LocalReadBudget::new(20_000)
            )
            .is_err()
        );
    }

    #[cfg(feature = "cli")]
    #[test]
    fn local_failed_materialization_retains_work_across_saved_versions() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::domain::repo::Repo::init(dir.path()).unwrap();
        std::fs::create_dir_all(dir.path().join("session")).unwrap();
        let valid = line(SID_A, 1);
        std::fs::write(
            dir.path().join(meta::LEGACY_LOG_FILE),
            format!("{valid}{{]\n"),
        )
        .unwrap();
        repo.add_all().unwrap();
        repo.commit("owned malformed saved tail").unwrap();
        let head = repo.git(&["rev-parse", "HEAD"]).unwrap();
        let mut work = LocalReadBudget::new(2_000);
        assert!(
            materialize_log_local(dir.path(), &head, LayoutVersion::V0, 4096, 100, &mut work)
                .is_err()
        );
        let after_failure = work.remaining();
        assert!(after_failure < 2_000 && after_failure > 0);
        assert!(
            materialize_log_local(dir.path(), &head, LayoutVersion::V0, 4096, 100, &mut work)
                .is_err()
        );
        assert!(
            work.remaining() < after_failure,
            "failed versions cannot refund input work"
        );
    }

    #[test]
    fn materialize_pair_at_preserves_v1_order_and_repeats() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::domain::repo::Repo::init(dir.path()).unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();

        let first = line(SID_A, 1);
        let second = line(SID_A, 2);
        let third = line(SID_A, 3);
        let log = format!("{first}{second}{first}{third}");
        let view = format!("{second}{first}{second}");
        write_snapshot(dir.path(), &log, &view).unwrap();
        meta::write(
            dir.path(),
            &meta::Meta::new(SID_A.into(), "codex".into(), "/r".into()),
        )
        .unwrap();
        repo.add_all().unwrap();
        repo.commit("v1 pair").unwrap();

        let sequence_limit = log.len().max(view.len());
        let unique_limit = first.len() + second.len() + third.len();
        assert!(log.len() + view.len() > sequence_limit);
        assert_eq!(
            materialize_pair_at_with_limits(dir.path(), "HEAD", sequence_limit, unique_limit,)
                .unwrap(),
            (log, view)
        );
    }

    /// A blob checked under an event ID does not vouch for other bytes a later snapshot stores
    /// under that ID; a validator that skips IDs it has already checked accepts the swap.
    #[cfg(feature = "cli")]
    #[test]
    fn snapshot_validator_rechecks_different_bytes_under_a_checked_event_id() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::domain::repo::Repo::init(dir.path()).unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        let first = line(SID_A, 1);
        write_snapshot(dir.path(), &first, &first).unwrap();
        meta::write(
            dir.path(),
            &meta::Meta::new(SID_A.into(), "codex".into(), "/r".into()),
        )
        .unwrap();
        repo.add_all().unwrap();
        repo.commit("valid").unwrap();
        let valid = repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        let id = event_id(&first).unwrap();
        let second = line(SID_A, 2);
        let reordered = format!("{second}{first}{second}");
        let reordered_view = format!("{first}{second}{first}");
        write_snapshot(dir.path(), &reordered, &reordered_view).unwrap();
        repo.add_all().unwrap();
        repo.commit("reordered").unwrap();
        let reordered_commit = repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        std::fs::write(dir.path().join(meta::event_path(&id).unwrap()), second).unwrap();
        repo.add_all().unwrap();
        repo.commit("swapped").unwrap();
        let swapped = repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned();

        let mut validator = SnapshotValidator::default();
        assert_eq!(
            validator.validate_local(dir.path(), &valid).unwrap(),
            (1, 1)
        );
        let error = validator.validate_local(dir.path(), &swapped).unwrap_err();
        assert!(error.to_string().contains("event id mismatch"), "{error:#}");

        // Delivery copies a hit into the current sequence, which can move or repeat the event.
        let mut delivery = DeliveryMaterializer::default();
        let limit = MAX_MATERIALIZED_BYTES;
        assert_eq!(
            delivery
                .materialize_pair(dir.path(), &valid, limit)
                .unwrap(),
            (first.clone(), first),
        );
        assert_eq!(
            delivery
                .materialize_pair(dir.path(), &reordered_commit, limit)
                .unwrap(),
            (reordered, reordered_view),
        );
        let error = delivery
            .materialize_pair(dir.path(), &swapped, limit)
            .unwrap_err();
        assert!(error.to_string().contains("event id mismatch"), "{error:#}");
    }

    /// A validator that keeps the trees it read judges each later snapshot as a fresh validator
    /// does: the same LOG and VIEW lengths for a conversation that grows turn by turn, for a LOG
    /// rewritten in the middle, and for an event file no LOG names; the same refusal for a VIEW
    /// naming an event outside its LOG, for an event file removed while the LOG still names it,
    /// and for a symbolic link where an event's blob belongs. An unrelated raw Git filename does
    /// not change the verdict. A validator that kept what it found
    /// at a path rather than in a tree object would pass the removal, as the path still names the
    /// event in the snapshot it read before; one that took any entry but a tree for the event
    /// would pass the link.
    #[cfg(feature = "cli")]
    #[test]
    fn a_validator_keeping_read_trees_judges_each_snapshot_as_a_fresh_one_does() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::domain::repo::Repo::init(dir.path()).unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        meta::write(
            dir.path(),
            &meta::Meta::new(SID_A.into(), "codex".into(), "/r".into()),
        )
        .unwrap();
        let commit = |message: &str| {
            repo.add_all().unwrap();
            repo.commit(message).unwrap();
            repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_owned()
        };
        let lines: Vec<String> = (1..=8).map(|turn| line(SID_A, turn)).collect();
        let mut snapshots = Vec::new();
        // A conversation growing turn by turn.
        for turn in 1..=5 {
            let log: String = lines[..turn].concat();
            write_snapshot(dir.path(), &log, &log).unwrap();
            snapshots.push(commit(&format!("turn {turn}")));
        }
        // A LOG rewritten in the middle: the second turn left out, a later one added.
        let rewritten = format!("{}{}{}", lines[0], lines[2], lines[5]);
        write_snapshot(dir.path(), &rewritten, &rewritten).unwrap();
        snapshots.push(commit("rewritten"));
        // An event file that no LOG names.
        let stray = event_id(&lines[7]).unwrap();
        let stray_path = dir.path().join(meta::event_path(&stray).unwrap());
        std::fs::create_dir_all(stray_path.parent().unwrap()).unwrap();
        std::fs::write(&stray_path, &lines[7]).unwrap();
        snapshots.push(commit("stray event"));
        // Raw Git path fixture: an unrelated name need not be UTF-8 for event lookup to work.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;

            let path = dir
                .path()
                .join(std::ffi::OsString::from_vec(b"notes-\xff".to_vec()));
            std::fs::write(&path, b"unrelated file\n").unwrap();
            let snapshot = commit("raw filename");
            SnapshotValidator::default()
                .validate_local(dir.path(), &snapshot)
                .expect("an unrelated raw Git filename does not change event validation");
            snapshots.push(snapshot);
            std::fs::remove_file(&path).unwrap();
        }
        // A VIEW naming an event its LOG doesn't.
        let log = format!("{}{}", lines[0], lines[2]);
        write_snapshot(dir.path(), &log, &log).unwrap();
        let first = std::fs::read_to_string(dir.path().join(meta::LOG_FILE))
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_owned();
        std::fs::write(
            dir.path().join(meta::VIEW_FILE),
            format!("{first}\n{}\n", event_id(&lines[6]).unwrap()),
        )
        .unwrap();
        snapshots.push(commit("view outside log"));
        // Back to a valid snapshot, then one whose LOG names an event whose file is gone.
        write_snapshot(dir.path(), &rewritten, &rewritten).unwrap();
        snapshots.push(commit("valid again"));
        let removed = event_id(&lines[2]).unwrap();
        let removed_path = dir.path().join(meta::event_path(&removed).unwrap());
        std::fs::remove_file(&removed_path).unwrap();
        snapshots.push(commit("event removed"));
        // An event path holding a symbolic link instead of a blob. Git stores a link as its target,
        // and the target here is the event's own bytes, so the link's object hashes to the event
        // id: only the entry's mode tells it from the event.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&lines[2], &removed_path).unwrap();
            snapshots.push(commit("event linked"));
        }

        let mut keeping = SnapshotValidator::default();
        let mut refused = 0;
        for snapshot in &snapshots {
            let fresh = SnapshotValidator::default().validate_local(dir.path(), snapshot);
            let kept = keeping.validate_local(dir.path(), snapshot);
            match (&fresh, &kept) {
                (Ok(fresh), Ok(kept)) => assert_eq!(fresh, kept, "{snapshot}"),
                (Err(_), Err(_)) => refused += 1,
                _ => panic!("{snapshot}: fresh {fresh:?}, kept {kept:?}"),
            }
        }
        assert_eq!(refused, if cfg!(unix) { 3 } else { 2 });
    }

    #[test]
    fn materialize_v0_pair_canonicalizes_streams_under_independent_limits() {
        fn legacy_line(canonical: &str) -> String {
            let envelope = parse_envelope_line(canonical).unwrap();
            format!(
                "{{\"content\":{},\"_object_hash\":{},\"_session_id\":{},\"_source\":{}}}\n",
                serde_json::to_string(&envelope.content).unwrap(),
                serde_json::to_string(&envelope.object_hash).unwrap(),
                serde_json::to_string(&envelope.session_id).unwrap(),
                serde_json::to_string(&envelope.source).unwrap(),
            )
        }

        let dir = tempfile::tempdir().unwrap();
        let repo = crate::domain::repo::Repo::init(dir.path()).unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();

        let first = line(SID_A, 1);
        let second = line(SID_A, 2);
        let log = format!("{first}{second}{first}");
        let view = format!("{second}{first}{second}");
        let raw_log = format!(
            "{}{}{}",
            legacy_line(&first),
            legacy_line(&second),
            legacy_line(&first)
        );
        let raw_view = format!(
            "{}{}{}",
            legacy_line(&second),
            legacy_line(&first),
            legacy_line(&second)
        );
        let mut snapshot_meta = meta::Meta::new(SID_A.into(), "codex".into(), "/r".into());
        snapshot_meta.layout = LayoutVersion::V0;
        meta::write(dir.path(), &snapshot_meta).unwrap();
        std::fs::write(dir.path().join(meta::LEGACY_LOG_FILE), raw_log).unwrap();
        std::fs::write(dir.path().join(meta::LEGACY_VIEW_FILE), raw_view).unwrap();
        repo.add_all().unwrap();
        repo.commit("v0 pair").unwrap();

        let sequence_limit = log.len().max(view.len());
        assert!(log.len() + view.len() > sequence_limit);
        assert_eq!(
            materialize_pair_at_with_limits(dir.path(), "HEAD", sequence_limit, sequence_limit,)
                .unwrap(),
            (log.clone(), view.clone())
        );
        let error =
            materialize_pair_at_with_limits(dir.path(), "HEAD", sequence_limit - 1, sequence_limit)
                .unwrap_err();
        assert!(
            format!("{error:#}").contains("materialized transcript"),
            "{error:#}"
        );
    }

    #[test]
    fn materialize_at_ignores_local_replace_objects() {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::domain::repo::Repo::init(dir.path()).unwrap();
        repo.git(&["config", "commit.gpgsign", "false"]).unwrap();
        let original = line(SID_A, 1);
        write_snapshot(dir.path(), &original, &original).unwrap();
        meta::write(
            dir.path(),
            &meta::Meta::new(SID_A.into(), "codex".into(), "/r".into()),
        )
        .unwrap();
        repo.add_all().unwrap();
        repo.commit("v1").unwrap();

        let id = event_id(&original).unwrap();
        let real = repo
            .git(&[
                "rev-parse",
                &format!("HEAD:{}", meta::event_path(&id).unwrap()),
            ])
            .unwrap();
        std::fs::write(dir.path().join("replacement-event"), line(SID_B, 9)).unwrap();
        let replacement = repo
            .git(&["hash-object", "-w", "replacement-event"])
            .unwrap();
        repo.git(&["replace", real.trim(), replacement.trim()])
            .unwrap();

        assert_eq!(
            materialize_at(dir.path(), "HEAD", meta::LOG_FILE).unwrap(),
            original,
            "local replace refs are not part of the graph that push publishes"
        );
    }
}
