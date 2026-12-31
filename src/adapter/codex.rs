//! Codex adapter.
//!
//! # On-disk format
//!
//! ```text
//! $CODEX_HOME/sessions/YYYY/MM/DD/rollout-<ISO>-<uuid>.jsonl
//! ```
//!
//! `$CODEX_HOME` defaults to `~/.codex` when it is unset.
//!
//! One directory per date, **with no project information in the path**. Direct consequence:
//! finding "the sessions that belong to a repo" means opening each file and reading
//! `session_meta.cwd`. This is the most important structural difference from Claude Code, and it
//! is why `primary_meta` reads only the first record.
//!
//! Every line is `{type, payload}`. The types that matter: `session_meta` (cwd/id),
//! `response_item` (message / function_call / custom_tool_call / reasoning), `event_msg` +
//! `patch_apply_end` (file edits).
//!
//! A tool call and its output are two records paired by `call_id`: `function_call` ↔
//! `function_call_output`, `custom_tool_call` ↔ `custom_tool_call_output`, `local_shell_call` ↔
//! `local_shell_call_output`. A call that never gets its output means the turn is still running
//! ([`Adapter::open_tool_calls`]).
//!
//! # Resume
//!
//! ```bash
//! codex resume <session-id>
//! ```
//!
//! Scans `sessions/` recursively and matches by id, so a rollout is found whichever date directory
//! it was written to. `codex exec resume <id>` requires a prompt and fails without one, so use the
//! interactive form.

use super::{
    Adapter, Capability, Event, EventKind, Installed, Next, OpenCall, Session, SessionRef,
};
use crate::Result;
use anyhow::Context;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub struct Codex;

/// The selected workspace overrides the native session's persisted directory.
pub(crate) fn resume_command(sid: &str, cwd: &Path) -> String {
    let cwd = cwd.to_string_lossy().replace('\'', "'\\''");
    format!("codex resume {} --cd '{cwd}'", super::shell_id(sid))
}

/// Codex's flag for a conversation that runs outside its shared background server.
const NO_DAEMON: &str = "--no-daemon";
/// How long `codex --help` may take before that Codex is taken not to have the flag.
const HELP_ANSWER_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
/// How much of `codex --help` is read for the flag.
const HELP_BYTES: u64 = 1 << 20;

/// What an agit launch of Codex adds to its command: [`NO_DAEMON`] when the installed Codex has
/// it. A Codex with a shared background server runs each conversation there, hooks and tools
/// included, with the environment of whatever started the server. Launched into it, a
/// conversation carries none of the launch's variables to its session-start hook, so it neither
/// claims its branch nor receives the team memory; and a server that agit's own launch starts
/// keeps that launch's variables for every later conversation. With the flag, the conversation
/// runs in the process agit started, with that launch's variables only.
fn outside_shared_server() -> &'static str {
    static FLAG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    FLAG.get_or_init(|| {
        if offers_no_daemon() {
            format!(" {NO_DAEMON}")
        } else {
            String::new()
        }
    })
}

/// Whether the `codex` on PATH lists [`NO_DAEMON`] in its help. A Codex that can't be run or
/// doesn't answer in time is taken not to have it, and is launched as an older Codex is.
fn offers_no_daemon() -> bool {
    let Some(codex) = super::which("codex") else {
        return false;
    };
    let mut command = std::process::Command::new(codex);
    command.arg("--help");
    // The flag as a word of its own, not the start of a longer option.
    super::probe::output(command, HELP_ANSWER_LIMIT, HELP_BYTES).is_some_and(|help| {
        String::from_utf8_lossy(&help)
            .split(|c: char| c.is_whitespace() || c == ',')
            .any(|word| word == NO_DAEMON)
    })
}

/// Whether this text holds a `task_started` record, which a rollout writer puts ahead of every
/// native execution. Such a writer closes each execution with `task_complete` or
/// `turn_aborted`, so its work after the last of those is unfinished even where none is in the
/// text yet — a resumed rollout's rendered prefix carries no completion records.
#[cfg(feature = "cli")]
pub(crate) fn records_execution_starts(text: &str) -> bool {
    text.lines().any(|line| {
        line.contains("\"task_started\"")
            && serde_json::from_str::<serde_json::Value>(line).is_ok_and(|record| {
                record["type"] == "event_msg" && record["payload"]["type"] == "task_started"
            })
    })
}

/// Whether a Codex hook comes from a side conversation, which agit leaves to Codex.
///
/// Codex keeps a temporary side conversation in memory only and reports no transcript for it, so
/// there is nothing agit could save; claiming it would announce an upload that never happens. A
/// persistent side conversation is recorded as attached to the conversation it was opened from;
/// saving it on its own would publish that conversation's history again as a separate one. A fork
/// opened as a conversation of its own carries no attachment and stays an ordinary session.
#[cfg(feature = "cli")]
pub(crate) fn side_conversation(transcript: Option<&Path>) -> bool {
    let Some(path) = transcript else {
        return true;
    };
    super::codex_rollout::first_line(path, super::codex_rollout::HEADER_LIMIT)
        .ok()
        .and_then(|head| serde_json::from_slice::<serde_json::Value>(&head).ok())
        .is_some_and(|record| super::session_visibility::attached_codex_header(&record))
}

/// The output body paired to a tool call replayed from another runtime.
///
/// The real output on the source side cannot be attributed to this call (the IR does not model
/// the pairing), but Codex refuses a `function_call` with no output; this sentence tells the
/// resumed agent what is missing here instead of passing an empty string off as "the command
/// produced no output".
pub const CROSS_RUNTIME_OUTPUT_PLACEHOLDER: &str =
    "[agit] this tool call was replayed from another runtime; its output was not carried over.";

fn codex_home_from(configured: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    configured
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(PathBuf::from).map(|path| path.join(".codex")))
}

pub(crate) fn codex_home() -> Result<PathBuf> {
    let home = crate::infra::config::user_home();
    codex_home_from(
        std::env::var_os("CODEX_HOME").as_deref(),
        home.as_deref().map(Path::as_os_str),
    )
    .context("neither $CODEX_HOME nor the user home is set")
}

pub(super) fn sessions_root() -> Result<PathBuf> {
    Ok(codex_home()?.join("sessions"))
}

/// Parse (id, cwd) out of the file header.
///
/// **This function is performance-critical.** `session_meta` is always the first record, while
/// a transcript can run to hundreds of MB. Reading only that record keeps "list the sessions that
/// belong to this repo" proportional to the number of files, and a compressed carrier is decoded
/// only that far.
fn primary_meta(path: &Path, choices_only: bool) -> Option<(String, String)> {
    let head = super::codex_rollout::first_line(path, super::codex_rollout::HEADER_LIMIT).ok()?;
    let v = serde_json::from_slice::<serde_json::Value>(&head).ok()?;
    if v.get("type").and_then(|x| x.as_str()) != Some("session_meta") {
        return None;
    }
    let p = v.get("payload")?;
    // Decided here, where a compressed carrier's header is read, not from the plain name the
    // listing hands on, which a cold rollout does not have.
    if choices_only
        && (p.pointer("/source/subagent/other").and_then(|v| v.as_str()) == Some("guardian")
            || super::session_visibility::attached_codex_header(&v))
    {
        return None;
    }
    let cwd = p.get("cwd").and_then(|x| x.as_str()).unwrap_or("");
    if cwd.is_empty() {
        return None;
    }
    let id = p
        .get("id")
        .and_then(|x| x.as_str())
        .map(String::from)
        .or_else(|| id_from_filename(path))?;
    Some((id, cwd.to_string()))
}

#[cfg(feature = "cli")]
pub(crate) fn rollout_cwd(path: &Path, session_id: &str) -> Option<String> {
    primary_meta(path, false)
        .filter(|(id, _)| id == session_id)
        .map(|(_, cwd)| cwd)
}

/// Take the rollout id out of `rollout-2026-07-25T18-20-01-<uuid>.jsonl`.
///
/// The uuid is the last five `-`-separated segments (8-4-4-4-12); the timestamp is in front of it.
/// A paginated segment is named `…-<thread>_<uuid>.jsonl`, and the `history_base` of the segment
/// after it names it by that trailing uuid; reading the thread half instead breaks every lineage
/// longer than one segment. A compressed `….jsonl.zst` carrier has the id of its plain name.
pub(super) fn id_from_filename(path: &Path) -> Option<String> {
    let plain = super::codex_rollout::plain_path(path);
    let stem = plain.file_stem()?.to_str()?;
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() < 5 {
        return None;
    }
    let mut id = parts[parts.len() - 5..].join("-");
    if let Some((_, segment)) = id.split_once('_') {
        id = segment.to_owned();
    }
    Some(id)
}

/// Last resort without the index: the filename `rollout-<ISO>-<uuid>.jsonl` embeds the id.
///
/// The carrier as it is on disk, which is compressed while the rollout is cold.
fn rollout_carrier(session_id: &str) -> Option<PathBuf> {
    all_rollouts(&sessions_root().ok()?)
        .into_iter()
        .find(|p| id_from_filename(p).as_deref() == Some(session_id))
}

/// Every rollout carrier, cold ones included: a listing that skipped compressed rollouts
/// would lose most dormant conversations.
fn all_rollouts(root: &Path) -> Vec<PathBuf> {
    if !root.exists() {
        return vec![];
    }
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .map(|e| e.into_path())
        .filter(|p| super::codex_rollout::is_carrier(p))
        .collect()
}

const MAX_FORK_DEPTH: usize = 64;

#[derive(Debug)]
struct RolloutParts {
    header: Vec<u8>,
    body: Vec<u8>,
    header_ordinal: Option<u64>,
}

#[derive(Debug)]
struct HistoryPoint {
    source_id: String,
    ordinal_exclusive: u64,
    byte_offset: u64,
}

#[derive(Debug)]
enum SplitFailure {
    /// The leaf no longer has a trustworthy Codex header. Raw link reads still need its bytes so
    /// doctor can classify a rewrite instead of turning it into an unreadable transcript.
    Unrecognized,
    /// A valid paginated header claims lineage but does not carry complete coordinates.
    Incomplete,
}

#[cfg(feature = "cli")]
pub(crate) mod lineage_stream;

fn rollout_header(
    bytes: &[u8],
    expected_thread_id: Option<&str>,
) -> std::result::Result<(usize, Option<u64>, Option<HistoryPoint>), SplitFailure> {
    let header_end = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .map(|index| index + 1)
        .ok_or(SplitFailure::Unrecognized)?;
    let header_value: serde_json::Value =
        serde_json::from_slice(&bytes[..header_end - 1]).map_err(|_| SplitFailure::Unrecognized)?;
    if header_value.get("type").and_then(|value| value.as_str()) != Some("session_meta") {
        return Err(SplitFailure::Unrecognized);
    }
    let payload = header_value
        .get("payload")
        .and_then(|value| value.as_object())
        .ok_or(SplitFailure::Unrecognized)?;
    let header_ordinal = header_value.get("ordinal").and_then(|value| value.as_u64());
    if expected_thread_id.is_some_and(|expected| {
        payload.get("id").and_then(|value| value.as_str()) != Some(expected)
    }) {
        return Err(SplitFailure::Unrecognized);
    }
    // AgentGit restores a captured paginated transcript as a self-contained legacy rollout while
    // preserving unknown metadata. Its old pointer is documentary at that point, not a request to
    // splice the parent into the already-complete copy again.
    let history_base = (payload.get("history_mode").and_then(|value| value.as_str())
        == Some("paginated"))
    .then(|| payload.get("history_base"))
    .flatten();
    let history = if let Some(history_base) = history_base {
        let history_base = history_base.as_object().ok_or(SplitFailure::Incomplete)?;
        let source_id = history_base
            .get("thread_id")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .ok_or(SplitFailure::Incomplete)?;
        let ordinal_exclusive = history_base
            .get("end_ordinal_exclusive")
            .and_then(|value| value.as_u64())
            .ok_or(SplitFailure::Incomplete)?;
        let byte_offset = history_base
            .get("end_byte_offset")
            .and_then(|value| value.as_u64())
            .ok_or(SplitFailure::Incomplete)?;
        Some(HistoryPoint {
            source_id: source_id.to_owned(),
            ordinal_exclusive,
            byte_offset,
        })
    } else {
        None
    };
    Ok((header_end, header_ordinal, history))
}

fn split_rollout(
    mut bytes: Vec<u8>,
    expected_thread_id: Option<&str>,
) -> std::result::Result<(RolloutParts, Option<HistoryPoint>), SplitFailure> {
    let (header_end, header_ordinal, history) = rollout_header(&bytes, expected_thread_id)?;
    let header = bytes[..header_end].to_vec();
    bytes.drain(..header_end);
    Ok((
        RolloutParts {
            header,
            body: bytes,
            header_ordinal,
        },
        history,
    ))
}

fn validated_prefix_end(
    parts: &RolloutParts,
    history: &HistoryPoint,
    parent_records_left: &mut Option<usize>,
) -> super::native_snapshot::Result<usize> {
    use super::native_snapshot::Unavailable;

    let byte_offset = usize::try_from(history.byte_offset).map_err(|_| Unavailable::Incomplete)?;
    let prefix_end = byte_offset
        .checked_sub(parts.header.len())
        .filter(|end| *end <= parts.body.len())
        .ok_or(Unavailable::Incomplete)?;
    let prefix = &parts.body[..prefix_end];
    if !prefix.is_empty() && prefix.last() != Some(&b'\n') {
        return Err(Unavailable::Incomplete);
    }
    let mut previous = parts.header_ordinal.ok_or(Unavailable::Incomplete)?;
    for line in prefix.split_inclusive(|byte| *byte == b'\n') {
        if line == b"\n" {
            continue;
        }
        if let Some(remaining) = parent_records_left {
            *remaining = remaining
                .checked_sub(1)
                .ok_or(Unavailable::BudgetExceeded)?;
        }
        previous = next_parent_ordinal(previous, line)?;
    }
    if previous.checked_add(1) != Some(history.ordinal_exclusive) {
        return Err(Unavailable::Incomplete);
    }
    Ok(prefix_end)
}

fn next_parent_ordinal(previous: u64, line: &[u8]) -> super::native_snapshot::Result<u64> {
    use super::native_snapshot::Unavailable;
    let record: serde_json::Value =
        serde_json::from_slice(line).map_err(|_| Unavailable::Incomplete)?;
    record
        .get("ordinal")
        .and_then(|value| value.as_u64())
        .filter(|ordinal| *ordinal > previous)
        .ok_or(Unavailable::Incomplete)
}

fn append_bounded(
    target: &mut Vec<u8>,
    bytes: &[u8],
    limits: super::native_snapshot::Limits,
) -> super::native_snapshot::Result<()> {
    use super::native_snapshot::Unavailable;

    let length = target
        .len()
        .checked_add(bytes.len())
        .ok_or(Unavailable::BudgetExceeded)?;
    super::native_snapshot::admit_bytes(
        super::native_snapshot::Stage::Reconstruct,
        length,
        limits,
    )?;
    target.extend_from_slice(bytes);
    Ok(())
}

struct LineageNode {
    parts: RolloutParts,
    history: Option<HistoryPoint>,
}

fn lineage_bytes(
    source: &super::native_snapshot::Source,
    limits: super::native_snapshot::Limits,
    allow_unrecognized_leaf: bool,
    parent_records_left: Option<usize>,
) -> super::native_snapshot::Result<Vec<u8>> {
    lineage_bytes_with_lookup(
        source,
        limits,
        allow_unrecognized_leaf,
        parent_records_left,
        super::native_snapshot::lookup_codex_rollout,
    )
}

pub(crate) fn lineage_bytes_with_lookup(
    source: &super::native_snapshot::Source,
    limits: super::native_snapshot::Limits,
    allow_unrecognized_leaf: bool,
    parent_records_left: Option<usize>,
    lookup: impl Fn(
        &str,
        super::native_snapshot::Limits,
    ) -> super::native_snapshot::Result<super::native_snapshot::Source>,
) -> super::native_snapshot::Result<Vec<u8>> {
    lineage_bytes_with_lookup_until(
        source,
        limits,
        allow_unrecognized_leaf,
        parent_records_left,
        lookup,
        None,
    )
}

fn lineage_bytes_with_lookup_until(
    source: &super::native_snapshot::Source,
    limits: super::native_snapshot::Limits,
    allow_unrecognized_leaf: bool,
    mut parent_records_left: Option<usize>,
    lookup: impl Fn(
        &str,
        super::native_snapshot::Limits,
    ) -> super::native_snapshot::Result<super::native_snapshot::Source>,
    deadline: Option<std::time::Instant>,
) -> super::native_snapshot::Result<Vec<u8>> {
    use super::native_snapshot::Unavailable;

    let mut visited = HashSet::new();
    let mut nodes = Vec::<LineageNode>::new();
    let mut current = source.clone();
    let mut retained = 0usize;
    loop {
        let rollout_id = id_from_filename(&current.path).ok_or(Unavailable::Incomplete)?;
        if nodes.len() >= MAX_FORK_DEPTH {
            return Err(Unavailable::hit(
                super::native_snapshot::Stage::Reconstruct,
                super::native_snapshot::Limit::Depth,
                nodes.len() + 1,
                MAX_FORK_DEPTH,
            ));
        }
        if !visited.insert(rollout_id) {
            return Err(Unavailable::Incomplete);
        }
        let bytes = match nodes.last().and_then(|node| node.history.as_ref()) {
            Some(history) => super::native_snapshot::read_parent_prefix(
                &current.path,
                history.byte_offset,
                limits,
                deadline,
            )?,
            None => super::native_snapshot::read_file_bytes_until(&current.path, limits, deadline)?,
        };
        retained = retained
            .checked_add(bytes.len())
            .ok_or(Unavailable::BudgetExceeded)?;
        if retained > limits.working_bytes {
            return Err(Unavailable::hit(
                super::native_snapshot::Stage::Reconstruct,
                super::native_snapshot::Limit::WorkingBytes,
                retained,
                limits.working_bytes,
            ));
        }
        let expected_thread_id = nodes.is_empty().then_some(source.session_id.as_str());
        if nodes.is_empty() {
            match rollout_header(&bytes, expected_thread_id) {
                Ok((_, _, None)) => return Ok(bytes),
                Err(SplitFailure::Unrecognized) if allow_unrecognized_leaf => return Ok(bytes),
                Err(_) => return Err(Unavailable::Incomplete),
                Ok(_) => {}
            }
        }
        let (parts, history) =
            split_rollout(bytes, expected_thread_id).map_err(|_| Unavailable::Incomplete)?;
        let next = history.as_ref().map(|point| point.source_id.clone());
        nodes.push(LineageNode { parts, history });
        let Some(next) = next else {
            break;
        };
        current = lookup(
            &next,
            super::native_snapshot::Limits {
                lookup_entries: limits.lookup_entries.saturating_sub(visited.len()),
                ..limits
            },
        )?;
    }

    let output_limits = super::native_snapshot::Limits {
        working_bytes: limits
            .working_bytes
            .checked_sub(retained)
            .ok_or(Unavailable::BudgetExceeded)?,
        ..limits
    };
    let mut bytes = Vec::new();
    append_bounded(&mut bytes, &nodes[0].parts.header, output_limits)?;
    for index in (1..nodes.len()).rev() {
        super::native_snapshot::check_deadline(deadline)?;
        let history = nodes[index - 1]
            .history
            .as_ref()
            .ok_or(Unavailable::Incomplete)?;
        let prefix_end =
            validated_prefix_end(&nodes[index].parts, history, &mut parent_records_left)?;
        append_bounded(
            &mut bytes,
            &nodes[index].parts.body[..prefix_end],
            output_limits,
        )?;
    }
    append_bounded(&mut bytes, &nodes[0].parts.body, output_limits)?;
    Ok(bytes)
}

/// One carrier byte range inside a capture stream.
#[cfg(feature = "rc")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CaptureSpan {
    pub path: PathBuf,
    /// The carrier offsets this span copies.
    pub file: std::ops::Range<u64>,
    pub stream_start: u64,
}

/// Where a carrier prefix ends in a capture stream, or `None` when the stream does not hold it.
#[cfg(feature = "rc")]
pub(crate) fn capture_offset(spans: &[CaptureSpan], path: &Path, end: u64) -> Option<u64> {
    spans
        .iter()
        .find(|span| span.path == path && span.file.start < end && end <= span.file.end)
        .map(|span| span.stream_start + (end - span.file.start))
}

#[cfg(feature = "rc")]
struct CaptureNode {
    path: PathBuf,
    parts: RolloutParts,
    history: Option<HistoryPoint>,
    body_len: usize,
    complete_len: usize,
    same_thread: bool,
}

/// The capture of a Codex conversation: every complete record its own segments wrote, in order,
/// after the fixed prefix of any thread it was forked from.
///
/// A segment's `history_base` decides what the model sees next, and it can start before the end
/// of the previous segment of the same thread when Codex rewinds that thread. Records after such
/// a cut stay in the capture: they were written, may already be settled, and settled history is
/// append-only. A fork parent keeps its cut, because what the parent wrote later belongs to the
/// parent. The stream is led by the first segment's header, so a later segment never changes the
/// bytes that a settled prefix covers.
///
/// With `full` false only headers and lengths are read: the spans are exact and the bytes empty.
#[cfg(feature = "rc")]
pub(crate) fn capture_lineage_with_lookup(
    source: &super::native_snapshot::Source,
    limits: super::native_snapshot::Limits,
    full: bool,
    lookup: impl Fn(
        &str,
        super::native_snapshot::Limits,
    ) -> super::native_snapshot::Result<super::native_snapshot::Source>,
) -> super::native_snapshot::Result<(Vec<u8>, Vec<CaptureSpan>)> {
    capture_lineage_with_lookup_until(source, limits, full, lookup, None)
}

#[cfg(feature = "rc")]
pub(crate) fn capture_lineage_with_lookup_until(
    source: &super::native_snapshot::Source,
    limits: super::native_snapshot::Limits,
    full: bool,
    lookup: impl Fn(
        &str,
        super::native_snapshot::Limits,
    ) -> super::native_snapshot::Result<super::native_snapshot::Source>,
    deadline: Option<std::time::Instant>,
) -> super::native_snapshot::Result<(Vec<u8>, Vec<CaptureSpan>)> {
    use super::native_snapshot::Unavailable;

    let mut visited = HashSet::new();
    let mut nodes: Vec<CaptureNode> = Vec::new();
    let mut current = source.clone();
    let mut retained = 0usize;
    loop {
        let rollout_id = id_from_filename(&current.path).ok_or(Unavailable::Incomplete)?;
        if nodes.len() >= MAX_FORK_DEPTH || !visited.insert(rollout_id) {
            return Err(Unavailable::Incomplete);
        }
        let (bytes, file_len) = if full {
            let bytes =
                super::native_snapshot::read_file_bytes_until(&current.path, limits, deadline)?;
            let len = bytes.len();
            (bytes, len)
        } else {
            capture_header(&current.path)?
        };
        retained = retained
            .checked_add(bytes.len())
            .ok_or(Unavailable::BudgetExceeded)?;
        if retained > limits.working_bytes {
            return Err(Unavailable::hit(
                super::native_snapshot::Stage::Reconstruct,
                super::native_snapshot::Limit::WorkingBytes,
                retained,
                limits.working_bytes,
            ));
        }
        let expected_thread_id = nodes.is_empty().then_some(source.session_id.as_str());
        let (parts, history) =
            split_rollout(bytes, expected_thread_id).map_err(|_| Unavailable::Incomplete)?;
        let body_len = file_len
            .checked_sub(parts.header.len())
            .ok_or(Unavailable::Incomplete)?;
        let complete_len = if full {
            parts
                .body
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |index| index + 1)
        } else {
            complete_body_len(&current.path, parts.header.len(), file_len)?
        };
        let same_thread = nodes.last().is_none_or(|node| node.same_thread)
            && header_thread(&parts.header).as_deref() == Some(source.session_id.as_str());
        let next = history.as_ref().map(|point| point.source_id.clone());
        nodes.push(CaptureNode {
            path: current.path.clone(),
            parts,
            history,
            body_len,
            complete_len,
            same_thread,
        });
        let Some(next) = next else {
            break;
        };
        current = lookup(
            &next,
            super::native_snapshot::Limits {
                lookup_entries: limits.lookup_entries.saturating_sub(visited.len()),
                ..limits
            },
        )?;
    }

    let first = nodes
        .iter()
        .rposition(|node| node.same_thread)
        .ok_or(Unavailable::Incomplete)?;
    // (node, header or body, kept body length)
    let mut pieces = vec![(first, true, nodes[first].parts.header.len())];
    for index in (0..nodes.len()).rev() {
        super::native_snapshot::check_deadline(deadline)?;
        let node = &nodes[index];
        let kept = if index == 0 {
            node.body_len
        } else {
            let history = nodes[index - 1]
                .history
                .as_ref()
                .ok_or(Unavailable::Incomplete)?;
            let cut = usize::try_from(history.byte_offset)
                .ok()
                .and_then(|offset| offset.checked_sub(node.parts.header.len()))
                .filter(|cut| *cut <= node.complete_len)
                .ok_or(Unavailable::Incomplete)?;
            if full {
                let mut unlimited = None;
                if validated_prefix_end(&node.parts, history, &mut unlimited)? != cut {
                    return Err(Unavailable::Incomplete);
                }
            }
            if node.same_thread {
                node.complete_len
            } else {
                cut
            }
        };
        pieces.push((index, false, kept));
    }

    let output_limits = super::native_snapshot::Limits {
        working_bytes: limits
            .working_bytes
            .checked_sub(retained)
            .ok_or(Unavailable::BudgetExceeded)?,
        ..limits
    };
    let mut bytes = Vec::new();
    let mut spans = Vec::with_capacity(pieces.len());
    let mut stream = 0u64;
    for (index, header, kept) in pieces {
        let node = &nodes[index];
        let header_len = node.parts.header.len() as u64;
        let file = if header {
            0..header_len
        } else {
            header_len..header_len + kept as u64
        };
        if full {
            let slice = if header {
                &node.parts.header[..]
            } else {
                &node.parts.body[..kept]
            };
            append_bounded(&mut bytes, slice, output_limits)?;
        } else if stream + kept as u64 > limits.bytes as u64 {
            return Err(Unavailable::BudgetExceeded);
        }
        spans.push(CaptureSpan {
            path: node.path.clone(),
            file,
            stream_start: stream,
        });
        stream += kept as u64;
    }
    Ok((bytes, spans))
}

#[cfg(feature = "rc")]
fn header_thread(header: &[u8]) -> Option<String> {
    let value: serde_json::Value =
        serde_json::from_slice(header.strip_suffix(b"\n").unwrap_or(header)).ok()?;
    value
        .pointer("/payload/id")
        .and_then(|id| id.as_str())
        .map(str::to_owned)
}

/// A carrier's header line and current length, without reading its records.
#[cfg(feature = "rc")]
fn capture_header(path: &Path) -> super::native_snapshot::Result<(Vec<u8>, usize)> {
    use super::native_snapshot::Unavailable;
    use std::io::BufRead;
    const MAX_HEADER_BYTES: u64 = 1024 * 1024;
    let file = std::fs::File::open(path).map_err(|_| Unavailable::Read)?;
    let len = file.metadata().map_err(|_| Unavailable::Read)?.len();
    let mut header = Vec::new();
    std::io::BufReader::new(std::io::Read::take(file, MAX_HEADER_BYTES))
        .read_until(b'\n', &mut header)
        .map_err(|_| Unavailable::Read)?;
    if header.last() != Some(&b'\n') {
        return Err(Unavailable::Incomplete);
    }
    Ok((
        header,
        usize::try_from(len).map_err(|_| Unavailable::BudgetExceeded)?,
    ))
}

/// The body length through the carrier's last complete record.
#[cfg(feature = "rc")]
fn complete_body_len(
    path: &Path,
    header_len: usize,
    file_len: usize,
) -> super::native_snapshot::Result<usize> {
    use super::native_snapshot::Unavailable;
    use std::io::{Read, Seek, SeekFrom};
    const CHUNK: usize = 64 * 1024;
    let mut file = std::fs::File::open(path).map_err(|_| Unavailable::Read)?;
    let mut end = file_len;
    let mut buffer = vec![0; CHUNK];
    while end > header_len {
        let start = end.saturating_sub(CHUNK).max(header_len);
        let chunk = &mut buffer[..end - start];
        file.seek(SeekFrom::Start(start as u64))
            .map_err(|_| Unavailable::Read)?;
        file.read_exact(chunk).map_err(|_| Unavailable::Read)?;
        if let Some(index) = chunk.iter().rposition(|byte| *byte == b'\n') {
            return Ok(start + index + 1 - header_len);
        }
        end = start;
    }
    Ok(0)
}

/// Pending observation uses the captured history while retaining an incomplete leaf tail for
/// the caller to distinguish active writes from settled-prefix damage.
/// Parent-prefix validation shares an admission allowance across ancestors; the caller separately
/// admits the reconstructed records before comparing their content.
#[cfg(feature = "cli")]
pub(crate) fn read_pending_bytes(
    source: &super::native_snapshot::Source,
    limits: super::native_snapshot::Limits,
) -> super::native_snapshot::Result<Vec<u8>> {
    if source.runtime != "codex" || source.database {
        return Err(super::native_snapshot::Unavailable::Unsupported);
    }
    lineage_bytes(source, limits, false, Some(limits.records))
}

/// A Stop selects the same native stream as capture without restoring cold carriers.
#[cfg(feature = "cli")]
pub(crate) fn visit_stop_records(
    session: &str,
    emit: impl FnMut(&[u8]) -> Result<()>,
) -> Result<PathBuf> {
    let limits = super::native_snapshot::Limits::default();
    let home = codex_home()?;
    let path = match super::codex_index::native_path_readonly(session, limits)? {
        Some(path) => path,
        None => super::native_snapshot::codex_carrier_in(&home, session, limits)?,
    };
    let source = plain_stop_source(session, path)?;
    lineage_stream::visit_with_lookup(
        &source,
        false,
        |id, limits| {
            let path = super::native_snapshot::codex_carrier_in(&home, id, limits)?;
            plain_stop_source(id, path)
        },
        emit,
    )?;
    Ok(source.path)
}

#[cfg(feature = "cli")]
pub(crate) fn plain_stop_source(
    session: &str,
    path: PathBuf,
) -> super::native_snapshot::Result<super::native_snapshot::Source> {
    use super::native_snapshot::Unavailable;
    if super::codex_rollout::is_compressed(&path) {
        return Err(Unavailable::Read);
    }
    // Check before canonicalizing so a redirect is not hidden from the regular-file reader.
    let source = super::native_snapshot::source_at("codex", session, path)?;
    let path = source.path.canonicalize().map_err(|_| Unavailable::Read)?;
    super::native_snapshot::source_at("codex", session, path)
}

fn lineage_snapshot(
    source: &super::native_snapshot::Source,
    limits: super::native_snapshot::Limits,
) -> super::native_snapshot::Result<super::native_snapshot::Snapshot> {
    let bytes = lineage_bytes(source, limits, false, None)?;
    super::native_snapshot::finish(source.clone(), bytes, limits)
}

/// Inspection reads a unique rollout directly; opening a native index may create WAL sidecars.
#[cfg(feature = "cli")]
///
/// A cold rollout resolves to its compressed carrier; readers decode it rather than restore it.
pub(crate) fn resolve_readonly(session_id: &str) -> Result<PathBuf> {
    super::unique_native_file(&sessions_root()?, usize::MAX, |path| {
        super::codex_rollout::is_carrier(path)
            && id_from_filename(path).as_deref() == Some(session_id)
    })
}

/// One row of the index database → `SessionRef`.
///
/// mtime comes from the database's `updated_at_ms` rather than a stat of the file — sorting must
/// not stat tens of thousands of files (that is exactly the cost this path removes).
/// Human-facing rows: internal runtimes are dropped and every row carries its native name.
///
/// The name Codex shows in its own session list outranks a legacy index rename, which outranks
/// the generated title; the newest store a user can edit is the one they expect to see back.
fn named_choices(threads: Vec<super::codex_index::Thread>) -> Vec<SessionRef> {
    let names: std::collections::HashMap<String, String> = threads
        .iter()
        .filter_map(|thread| Some((thread.id.clone(), thread.name.clone()?)))
        .collect();
    let mut sessions: Vec<_> = threads
        .into_iter()
        .filter(is_user_thread)
        .map(thread_to_ref)
        .collect();
    if let Ok(home) = codex_home() {
        super::codex_titles::apply_names(&home.join("session_index.jsonl"), &mut sessions);
    }
    for session in &mut sessions {
        if let Some(name) = names.get(&session.id) {
            session.title = Some(name.clone());
        }
    }
    sessions
}

/// The thread id inside a Codex deep link (`codex://threads/<id>`), as pasted from the app.
#[cfg(feature = "cli")]
pub(crate) fn thread_link_id(reference: &str) -> Option<&str> {
    let rest = reference.trim().strip_prefix("codex://threads/")?;
    let id = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .trim();
    (!id.is_empty()).then_some(id)
}

fn thread_to_ref(t: super::codex_index::Thread) -> SessionRef {
    let mtime = t
        .updated_at_ms
        .and_then(|ms| u64::try_from(ms.max(0)).ok())
        .map(|ms| std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms))
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    SessionRef {
        title: t.name.or(t.title),
        id: t.id,
        path: t.rollout_path,
        runtime: "codex",
        cwd: t.cwd,
        mtime,
        // Already in the index, so it is free — without it the caller reparses the whole
        // transcript.
        gist: t.gist,
    }
}

fn is_user_thread(thread: &super::codex_index::Thread) -> bool {
    use super::session_visibility::{internal_codex_file, internal_codex_source};
    let source = thread.source.as_deref().map(|source| {
        serde_json::from_str(source)
            .unwrap_or_else(|_| serde_json::Value::String(source.to_owned()))
    });
    if internal_codex_source(thread.thread_source.as_deref(), source.as_ref()) {
        return false;
    }
    // An index without complete origin metadata cannot override the native session header.
    (thread.thread_source.is_some() && thread.source.is_some())
        || !internal_codex_file(&thread.rollout_path)
}

/// List every session by scanning files — the fallback when the index database is unusable.
///
/// **Cost warning**: linear in the total number of sessions, each costing an 8 KB header read. On
/// this machine, 18745 files on NFS takes minutes. It stays because the index database may not
/// exist (Codex not installed, database not built yet) or its schema may have changed.
fn scan_all_sessions(choices_only: bool) -> Result<Vec<SessionRef>> {
    let root = sessions_root()?;
    let mut out = vec![];
    for p in all_rollouts(&root) {
        let Some((id, cwd)) = primary_meta(&p, choices_only) else {
            continue;
        };
        let mtime = std::fs::metadata(&p)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        out.push(SessionRef {
            title: None,
            id,
            // The plain name, as the index names a cold rollout; resolving restores it.
            path: super::codex_rollout::plain_path(&p),
            runtime: "codex",
            cwd: Some(cwd),
            mtime,
            gist: None,
        });
    }
    Ok(out)
}

impl Adapter for Codex {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn cli(&self) -> &'static str {
        "codex"
    }

    fn native_files_root(&self) -> Result<PathBuf> {
        sessions_root()
    }

    fn start_command(&self, _cwd: &Path) -> Option<String> {
        Some(format!("codex{}", outside_shared_server()))
    }

    fn requires_turn_end(&self) -> bool {
        true
    }

    fn resume_command(
        &self,
        id: &str,
        cwd: &Path,
        prompt: Option<&str>,
        _system: Option<&str>,
    ) -> Option<String> {
        let mut command = resume_command(id, cwd);
        command.push_str(outside_shared_server());
        #[cfg(feature = "cli")]
        if let Some(provider) = super::codex_provider::resume_override(id, cwd) {
            let value = serde_json::to_string(&provider).ok()?;
            command.push_str(&format!(
                " -c {}",
                super::shell_arg(&format!("model_provider={value}"))
            ));
        }
        if let Some(prompt) = prompt {
            command.push_str(&format!(" {}", super::shell_arg(prompt)));
        }
        Some(command)
    }

    fn capability(&self) -> Capability {
        Capability::Resumable
    }

    fn format(&self) -> &'static str {
        // ChatGPT Desktop (com.openai.codex) reads and writes the same CODEX_HOME — one format
        // family, not two (desktop-apps.md §3.1).
        "codex"
    }

    /// List the sessions whose cwd equals `repo`.
    ///
    /// The cost is linear in the **total** number of sessions (every header is read to decide its
    /// cwd). `primary_meta` holds the per-file cost to the first record, but the file count is
    /// unavoidable.
    /// So callers stay restrained: use it only in commands the user triggers, such as `doctor` and
    /// `push`.
    fn sessions_for(&self, repo: &Path) -> Result<Vec<SessionRef>> {
        let want = repo.to_string_lossy().to_string();

        // Ask the index database first (0.8 ms). A missing database, a changed schema, or Codex
        // not being installed all return None — then it falls back to scanning files, which
        // changes nothing but the speed.
        if let Some(threads) = super::codex_index::threads_for_cwd(&want) {
            return Ok(threads.into_iter().map(thread_to_ref).collect());
        }

        Ok(self
            .all_sessions()?
            .into_iter()
            .filter(|s| s.cwd.as_deref() == Some(want.as_str()))
            .collect())
    }

    fn all_sessions(&self) -> Result<Vec<SessionRef>> {
        if let Some(threads) = super::codex_index::all_threads() {
            return Ok(threads.into_iter().map(thread_to_ref).collect());
        }
        scan_all_sessions(false)
    }

    fn session_choices_for(&self, repo: &Path) -> Result<Vec<SessionRef>> {
        let want = repo.to_string_lossy();
        if let Some(threads) = super::codex_index::session_choices_for_cwd(&want) {
            return Ok(named_choices(threads));
        }
        Ok(scan_all_sessions(true)?
            .into_iter()
            .filter(|session| session.cwd.as_deref() == Some(want.as_ref()))
            .filter(|session| !super::session_visibility::internal_codex_file(&session.path))
            .collect())
    }

    fn all_session_choices(&self) -> Result<Vec<SessionRef>> {
        if let Some(threads) = super::codex_index::all_session_choices() {
            return Ok(named_choices(threads));
        }
        Ok(scan_all_sessions(true)?
            .into_iter()
            .filter(|session| !super::session_visibility::internal_codex_file(&session.path))
            .collect())
    }

    /// Codex records by what they can hold. Metadata is only the pure counters: token counts and
    /// token usage. Content is every other record this build reads, which settlement judges
    /// through the projection: the session header, a compaction, a response item of any payload
    /// type (the parser counts a payload it cannot read as dropped), a turn's context and the
    /// world state (both can carry instruction text and paths), and the events below. An event
    /// of any other payload type, or a record type that is new, may carry a turn this build
    /// cannot read, so it is Unknown and never judged settled.
    fn record_class(&self, record: &serde_json::Value) -> super::RecordClass {
        use super::RecordClass::{Content, Metadata, Unknown};
        match record["type"].as_str() {
            Some("token_usage_record") => Metadata,
            Some(
                "session_meta" | "compacted" | "response_item" | "turn_context" | "world_state",
            ) => Content,
            Some("event_msg") => match record["payload"]["type"].as_str() {
                Some("token_count") => Metadata,
                Some(
                    "thread_settings_applied"
                    | "task_started"
                    | "task_complete"
                    | "turn_aborted"
                    | "item_completed"
                    | "user_message"
                    | "agent_message"
                    | "patch_apply_end"
                    | "context_compacted",
                ) => Content,
                _ => Unknown,
            },
            _ => Unknown,
        }
    }

    /// Reverse lookup: the index database first (0.40 ms), then a glob by id (39 ms).
    ///
    /// `cwd` is useless here — Codex splits directories by date and the path carries no project
    /// information.
    fn resolve(&self, session_id: &str, _cwd: Option<&Path>) -> Option<PathBuf> {
        if let Some(t) = super::codex_index::thread_by_id(session_id)
            && let Ok(path) = super::codex_rollout::restore(&t.rollout_path)
            && path.is_file()
        {
            return Some(path);
        }
        super::codex_rollout::restore(&rollout_carrier(session_id)?).ok()
    }

    fn resolve_present(&self, session_id: &str, _cwd: Option<&Path>) -> Option<PathBuf> {
        if let Some(t) = super::codex_index::thread_by_id(session_id)
            && t.rollout_path.is_file()
        {
            return Some(t.rollout_path);
        }
        rollout_carrier(session_id).filter(|path| !super::codex_rollout::is_compressed(path))
    }

    fn snapshot_native_readonly(
        &self,
        source: &super::native_snapshot::Source,
        limits: super::native_snapshot::Limits,
    ) -> super::native_snapshot::Result<super::native_snapshot::Snapshot> {
        if source.runtime != self.id() {
            return Err(super::native_snapshot::Unavailable::Unsupported);
        }
        lineage_snapshot(source, limits)
    }

    fn read_native_bytes_at(&self, session_id: &str, path: &Path) -> Result<Vec<u8>> {
        let source = super::native_snapshot::Source {
            runtime: self.id(),
            session_id: session_id.to_owned(),
            path: path.to_owned(),
            database: false,
        };
        Ok(lineage_bytes(
            &source,
            super::native_snapshot::Limits::capture(),
            true,
            None,
        )?)
    }

    fn parse(&self, text: &str) -> Result<Session> {
        let records = text.lines().enumerate().filter_map(|(line, text)| {
            serde_json::from_str::<serde_json::Value>(text.trim())
                .ok()
                .map(|record| (line, record))
        });
        Ok(parse_records(records))
    }

    fn open_tool_calls(&self, text: &str) -> Vec<OpenCall> {
        let mut open: Vec<OpenCall> = Vec::new();
        for (lineno, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if v.get("type").and_then(|x| x.as_str()) != Some("response_item") {
                continue;
            }
            let Some(p) = v.get("payload") else { continue };
            let record = p.get("type").and_then(|x| x.as_str()).unwrap_or("");
            let call_id = p.get("call_id").and_then(|x| x.as_str());
            match (record, call_id) {
                // Nothing can pair a call with no call_id; treat it as closed, not as open.
                ("function_call" | "local_shell_call" | "custom_tool_call", Some(id)) => {
                    open.push(OpenCall {
                        line: lineno,
                        call_id: id.to_string(),
                        record: record.to_string(),
                        name: p
                            .get("name")
                            .and_then(|x| x.as_str())
                            .unwrap_or("shell")
                            .to_string(),
                    });
                }
                (
                    "function_call_output" | "local_shell_call_output" | "custom_tool_call_output",
                    Some(id),
                ) => open.retain(|c| c.call_id != id),
                _ => {}
            }
        }
        open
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
        let mut out = String::new();
        let cwd_s = cwd.to_string_lossy().to_string();
        // A fixed timestamp: rendering must be a pure function (see the comment of the same
        // name in claude_code).
        let now = "2026-01-01T00:00:00.000Z";
        let mut minted = 0usize;

        // The first line must be session_meta; Codex bootstraps from it.
        //
        // `payload.timestamp` is a required field for Codex to parse session_meta: without it the
        // line is not a session_meta at all, `codex resume` refuses to open the file with
        // "rollout does not start with session metadata", and it backfills a thread with an empty
        // cwd / cli_version into its index. The top-level `timestamp` is the envelope field every
        // record carries; write both.
        //
        // `source` decides which entry point this session belongs to in Codex's index; leaving it
        // out makes it vscode.
        //
        // `model_provider` is a placeholder for the Codex default: Codex refuses a rollout whose
        // header provider differs from the configured one, so `install` replaces it with the
        // provider configured on the receiving machine (`codex_provider::localize`).
        out.push_str(&serde_json::to_string(&serde_json::json!({
            "type": "session_meta",
            "timestamp": now,
            "payload": {
                "id": new_id,
                "timestamp": now,
                "cwd": cwd_s,
                "originator": "agit",
                "cli_version": env!("CARGO_PKG_VERSION"),
                "source": "cli",
                "model_provider": "openai",
            }
        }))?);
        out.push('\n');

        for (ei, e) in session.events.iter().enumerate() {
            let ts = e.timestamp.clone().unwrap_or_else(|| now.to_string());
            let rec = match e.kind {
                EventKind::UserPrompt
                | EventKind::UserInterjection
                | EventKind::AssistantReply
                | EventKind::CompactSummary
                | EventKind::CompactFiltered => {
                    // compact boundaries **are emitted**.
                    //
                    // Why (same as the arm of the same name in claude_code.rs): the filtering
                    // decision sits in each branch's resume view (session/VIEW, built at commit
                    // time), so render's only job is faithful reconstruction — and a compact
                    // summary is exactly the legitimate starting context of a compacted session
                    // once resumed; withholding it fakes a session with no beginning.
                    //
                    // Both a summary and a filtered boundary go out as user/input_text: the
                    // resumed session needs them as context. A CompactFiltered body is not
                    // conversation content (it marks what the source runtime filtered), so it
                    // must carry an explicit label, letting the agent see it as a boundary note
                    // rather than something the user said.
                    let text: String = if e.kind == EventKind::CompactFiltered {
                        format!(
                            "(this context was compact-filtered by the source runtime: {})",
                            e.text
                                .as_deref()
                                .filter(|t| !t.trim().is_empty())
                                .unwrap_or("window / kept-count unknown")
                        )
                    } else {
                        let Some(t) = e.text.as_deref().filter(|t| !t.trim().is_empty()) else {
                            continue;
                        };
                        t.to_string()
                    };
                    let is_user = e.kind != EventKind::AssistantReply;
                    out.push_str(&serde_json::to_string(&serde_json::json!({
                        "type": "response_item",
                        "timestamp": ts,
                        "payload": {
                            "type": "message",
                            "role": if is_user { "user" } else { "assistant" },
                            "content": [{
                                // input_text/output_text carry the direction, a Codex convention.
                                "type": if is_user { "input_text" } else { "output_text" },
                                "text": text
                            }]
                        }
                    }))?);
                    out.push('\n');
                    // The same sentence goes out again as an `event_msg`: when Codex resumes a
                    // session, the history visible in the interface is rebuilt from event_msg
                    // alone, while `response_item` only feeds the model. Write the latter only
                    // and the model remembers everything while the person opens a blank screen.
                    // Codex writes both every turn as well.
                    if is_user {
                        serde_json::json!({
                            "type": "event_msg",
                            "timestamp": ts,
                            "payload": {
                                "type": "user_message",
                                "message": text,
                                "images": [],
                                "local_images": [],
                                "audio": [],
                                "local_audio": [],
                                "text_elements": []
                            }
                        })
                    } else {
                        serde_json::json!({
                            "type": "event_msg",
                            "timestamp": ts,
                            "payload": {
                                "type": "agent_message",
                                "message": text,
                                "phase": "final_answer",
                                "memory_citation": null
                            }
                        })
                    }
                }
                EventKind::ToolUse | EventKind::FileEdit => {
                    let d = details.get(ei);
                    // A receipt-shaped edit (flagged by the source extractor, see
                    // ToolDetails::receipts): minting a call pair invents a second edit plus a
                    // placeholder output, so keep only the change signal.
                    if e.kind == EventKind::FileEdit && details.is_receipt(ei) {
                        let changes: serde_json::Map<String, serde_json::Value> = e
                            .paths
                            .iter()
                            .map(|p| (p.clone(), serde_json::json!({})))
                            .collect();
                        out.push_str(&serde_json::to_string(&serde_json::json!({
                            "type": "event_msg",
                            "timestamp": ts,
                            "payload": { "type": "patch_apply_end", "changes": changes, "success": true }
                        }))?);
                        out.push('\n');
                        continue;
                    }
                    // A call replayed across runtimes must bring its paired output: Codex
                    // refuses a `function_call` that never gets a `function_call_output`. The
                    // call_id is minted and only has to be unique within this artifact.
                    // Arguments and output come back from enrich, which reads the source
                    // transcript by `Event.line`; when they cannot be recovered the arguments are
                    // empty and the output is the placeholder — whose wording says what is
                    // missing, so it is not taken for a real output.
                    minted += 1;
                    let call_id = format!("agit-call-{minted}");
                    let arguments = d
                        .and_then(|d| d.input.as_ref())
                        .map(|v| match v {
                            serde_json::Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .unwrap_or_else(|| match e.paths.first() {
                            Some(p) => serde_json::json!({ "file_path": p }).to_string(),
                            None => "{}".into(),
                        });
                    let output = d
                        .and_then(|d| d.output.clone())
                        .unwrap_or_else(|| CROSS_RUNTIME_OUTPUT_PLACEHOLDER.into());
                    out.push_str(&serde_json::to_string(&serde_json::json!({
                        "type": "response_item",
                        "timestamp": ts,
                        "payload": {
                            "type": "function_call",
                            "call_id": call_id,
                            "name": e.tool.clone().unwrap_or_else(|| "tool".into()),
                            "arguments": arguments
                        }
                    }))?);
                    out.push('\n');
                    out.push_str(&serde_json::to_string(&serde_json::json!({
                        "type": "response_item",
                        "timestamp": ts,
                        "payload": {
                            "type": "function_call_output",
                            "call_id": call_id,
                            "output": output
                        }
                    }))?);
                    out.push('\n');
                    if e.kind != EventKind::FileEdit {
                        continue;
                    }
                    // An edit event also gets a file-change signal (Codex's native patch flow
                    // carries both the call pair and patch_apply_end), with success reported as
                    // it was. The values are empty objects — the IR keeps no diff content, which
                    // is part of what is lossy across vendors.
                    let changes: serde_json::Map<String, serde_json::Value> = e
                        .paths
                        .iter()
                        .map(|p| (p.clone(), serde_json::json!({})))
                        .collect();
                    serde_json::json!({
                        "type": "event_msg",
                        "timestamp": ts,
                        "payload": {
                            "type": "patch_apply_end",
                            "changes": changes,
                            "success": !d.is_some_and(|d| d.error)
                        }
                    })
                }
                // The target runtime writes task_complete itself; it must not be replayed out of
                // the IR. A tool output is not replayed either: it has to pair with a
                // `function_call`, and the IR does not model that pairing — emitted alone it is an
                // ownerless output. See `EventKind::ToolResult`.
                EventKind::ToolResult | EventKind::TurnEnd | EventKind::Other => continue,
            };
            out.push_str(&serde_json::to_string(&rec)?);
            out.push('\n');
        }
        Ok(out)
    }

    fn mint_id(&self) -> String {
        uuid::Uuid::now_v7().to_string()
    }

    fn install(&self, content: &str, new_id: &str, cwd: &Path) -> Result<Installed> {
        let cwd = std::path::absolute(cwd)?;
        #[cfg(feature = "cli")]
        let localized = super::codex_provider::localize(content, &cwd);
        #[cfg(feature = "cli")]
        let content = localized.as_deref().unwrap_or(content);
        // Write into today's date directory. The date itself does not matter — Codex scans
        // recursively and matches by id.
        let now = chrono::Utc::now();
        let dir = sessions_root()?
            .join(now.format("%Y").to_string())
            .join(now.format("%m").to_string())
            .join(now.format("%d").to_string());
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let path = dir.join(format!(
            "rollout-{}-{new_id}.jsonl",
            now.format("%Y-%m-%dT%H-%M-%S")
        ));
        std::fs::write(&path, content)
            .with_context(|| format!("cannot write {}", path.display()))?;
        Ok(Installed {
            next: Next::Resume(resume_command(new_id, &cwd)),
            path,
            session_id: new_id.to_string(),
        })
    }
}

/// Project parsed native records without reparsing their JSON or changing source coordinates.
pub(crate) fn parse_records<T: std::borrow::Borrow<serde_json::Value>>(
    records: impl IntoIterator<Item = (usize, T)>,
) -> Session {
    parse_records_after(records, None, false)
}

/// A replay starts at a native execution boundary; only header identity and the
/// presence of earlier messages survive outside its bounded source context.
pub(crate) fn parse_records_after<T: std::borrow::Borrow<serde_json::Value>>(
    records: impl IntoIterator<Item = (usize, T)>,
    header: Option<&serde_json::Value>,
    seen_message: bool,
) -> Session {
    parse_records_impl(records, header, seen_message, true)
}

/// Settlement uses event positions, timestamps and user prompts. The bodies of other
/// events stay in native storage for protection and publication.
#[cfg(feature = "cli")]
pub(crate) fn parse_settlement_records<T: std::borrow::Borrow<serde_json::Value>>(
    records: impl IntoIterator<Item = (usize, T)>,
    header: Option<&serde_json::Value>,
    seen_message: bool,
) -> Session {
    parse_records_impl(records, header, seen_message, false)
}

fn parse_records_impl<T: std::borrow::Borrow<serde_json::Value>>(
    records: impl IntoIterator<Item = (usize, T)>,
    header: Option<&serde_json::Value>,
    seen_message: bool,
    retain_bodies: bool,
) -> Session {
    let mut id = header
        .and_then(|v| v.pointer("/payload/id")?.as_str())
        .unwrap_or_default()
        .to_owned();
    let mut cwd = header
        .and_then(|v| v.pointer("/payload/cwd")?.as_str())
        .filter(|cwd| !cwd.is_empty())
        .map(str::to_owned);
    let mut events = vec![];
    // Whether any message has been seen before this point: it decides whether a compacted
    // record's replacement_history is "a duplicate" or "the only carrier" (see the
    // compacted arm).
    let mut saw_message = seen_message;
    let mut agent_path = header.and_then(conversation_agent_path).map(str::to_owned);
    let mut saw_header = header.is_some();
    let mut turn = NativeTurn::default();

    // The line number goes into every event ([`Event::line`]); the web transcript uses it to
    // go back to the source for tool arguments and reasoning. Blank and malformed lines take
    // a number too, so the coordinate addresses that exact line in the file.
    let mut projected = 0;
    let discard_bodies = |events: &mut [Event], from: usize| {
        if !retain_bodies {
            for event in &mut events[from..] {
                if event.kind != EventKind::UserPrompt {
                    event.text = None;
                    event.paths.clear();
                }
            }
        }
    };
    for (lineno, record) in records {
        discard_bodies(&mut events, projected);
        projected = events.len();
        let v = record.borrow();
        let ty = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        let payload = v.get("payload");
        let ts = v
            .get("timestamp")
            .and_then(|x| x.as_str())
            .map(String::from);

        match ty {
            // Compaction metadata is top-level; replacement history carries retained messages.
            // Treating the bodyless UI notice as the payload would lose the retained context.
            "compacted" => {
                let p = payload;
                let rh = p
                    .and_then(|p| p.get("replacement_history"))
                    .and_then(|x| x.as_array());
                let kept = rh.map(|a| a.len()).unwrap_or(0);
                let window = p
                    .and_then(|p| p.get("window_number"))
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                events.push(
                    Event::text(
                        EventKind::CompactFiltered,
                        format!("context window #{window}, {kept} messages kept"),
                        ts.clone(),
                    )
                    .at_line(lineno),
                );
                // In a complete transcript the body of replacement_history already appeared
                // verbatim before this record, so only the boundary description is kept and
                // nothing is duplicated into the IR. But in a text that opens at a boundary
                // (a branch VIEW's resume view) it is the only carrier of the retained
                // context — without expanding it, the resumed session has not even an
                // opening prompt.
                if !saw_message && let Some(rh) = rh {
                    for m in rh {
                        if let Some((kind, text)) =
                            classify_response_message_for(m, agent_path.as_deref())
                        {
                            events.push(Event::text(kind, text, ts.clone()).at_line(lineno));
                        }
                    }
                    saw_message = kept > 0;
                }
            }
            "session_meta" => {
                if !saw_header {
                    agent_path = conversation_agent_path(v).map(str::to_owned);
                    saw_header = true;
                }
                if let Some(p) = payload {
                    if id.is_empty()
                        && let Some(s) = p.get("id").and_then(|x| x.as_str())
                    {
                        id = s.to_string();
                    }
                    if cwd.is_none()
                        && let Some(c) = p
                            .get("cwd")
                            .and_then(|x| x.as_str())
                            .filter(|c| !c.is_empty())
                    {
                        cwd = Some(c.to_string());
                    }
                }
            }
            "response_item" => {
                let Some(p) = payload else { continue };
                match p.get("type").and_then(|x| x.as_str()).unwrap_or("") {
                    "message" | "agent_message" => {
                        saw_message = true;
                        if p["role"] == "user" {
                            turn.has_user_item = true;
                        }
                        if let Some((kind, text)) =
                            classify_response_message_for(p, agent_path.as_deref())
                        {
                            events.push(Event::text(kind, text, ts).at_line(lineno));
                        } else if p["type"] == "agent_message" {
                            events.push(other_event(ts).at_line(lineno));
                        }
                    }
                    "function_call" | "local_shell_call" | "custom_tool_call" => {
                        let name = p
                            .get("name")
                            .and_then(|x| x.as_str())
                            .unwrap_or("shell")
                            .to_string();
                        events.push(Event {
                            kind: EventKind::ToolUse,
                            text: Some(name.clone()),
                            timestamp: ts,
                            paths: vec![],
                            tool: Some(name),
                            line: Some(lineno),
                        });
                    }
                    "function_call_output"
                    | "local_shell_call_output"
                    | "custom_tool_call_output" => {
                        // Codex writes tool results as a separate response item.  They
                        // are evidence, not user prompts; dropping them makes
                        // `in:output` disagree with the Claude adapter.
                        if let Some(text) = extract_output_text(p.get("output")) {
                            events
                                .push(Event::text(EventKind::ToolResult, text, ts).at_line(lineno));
                        } else {
                            // Keep an untextual/unknown output visible in loss accounting
                            // instead of silently treating it as if it never existed.
                            events.push(other_event(ts).at_line(lineno));
                        }
                    }
                    // reasoning is encrypted and vendor-proprietary; the IR cannot express
                    // it. Recorded as Other so the loss can be reported.
                    "reasoning" => events.push(Event {
                        kind: EventKind::Other,
                        text: None,
                        timestamp: ts,
                        paths: vec![],
                        tool: None,
                        line: Some(lineno),
                    }),
                    // An unknown payload type (a custom tool call, or any form added
                    // later) counts toward the dropped total too, never silently.
                    _ => events.push(other_event(ts).at_line(lineno)),
                }
            }
            "event_msg" => {
                let Some(p) = payload else { continue };
                match p.get("type").and_then(|x| x.as_str()) {
                    Some("task_started") => {
                        turn.close(&mut events, &mut saw_message, true);
                        turn.note_start(p);
                        continue;
                    }
                    Some("user_message") => {
                        turn.note_request(p, lineno, ts, events.len());
                        continue;
                    }
                    _ => {}
                }
                // Completion and cancellation both close the native turn without adding content.
                if matches!(
                    p.get("type").and_then(|x| x.as_str()),
                    Some("task_complete" | "turn_aborted")
                ) {
                    turn.note_start(p);
                    events.push(Event {
                        kind: EventKind::TurnEnd,
                        text: None,
                        timestamp: ts.clone(),
                        paths: vec![],
                        tool: None,
                        line: Some(lineno),
                    });
                    turn.close(&mut events, &mut saw_message, true);
                    continue;
                }
                if p.get("type").and_then(|x| x.as_str()) == Some("patch_apply_end") {
                    let paths: Vec<String> = p
                        .get("changes")
                        .and_then(|c| c.as_object())
                        .map(|o| o.keys().cloned().collect())
                        .unwrap_or_default();
                    if !paths.is_empty() {
                        events.push(Event {
                            kind: EventKind::FileEdit,
                            text: Some(format!("edited {} files", paths.len())),
                            timestamp: ts,
                            paths,
                            tool: Some("apply_patch".into()),
                            line: Some(lineno),
                        });
                    }
                }
            }
            // An unknown top-level record type (world_state, turn_context, anything added
            // later) counts toward the dropped total too, never silently.
            _ => events.push(other_event(ts).at_line(lineno)),
        }
    }
    turn.close(&mut events, &mut saw_message, false);
    discard_bodies(&mut events, projected);

    Session {
        id,
        runtime: "codex".into(),
        cwd,
        events,
    }
}

/// What one native turn says about itself, gathered until the turn closes.
///
/// A request normally arrives as a `response_item` user message. Some Codex writers, the
/// external-session import among them, keep a turn's requests only as `event_msg`
/// `user_message` records; a turn with no user `response_item` takes its requests from those,
/// at their own lines, and a turn that has one ignores them, so a native turn carrying both
/// never yields a request twice. That is decided only for a turn that has closed
/// (`task_complete`, `turn_aborted`, or the next `task_started`): until then a user
/// `response_item` may still arrive, and records read without their turn (remote control
/// projects one record at a time and owns `user_message` itself) must keep ignoring them.
///
/// A turn Codex imported from another agent (`turn_id` `external-import-turn-N`) stamps every
/// line with the instant of the import; its `started_at` keeps when the turn really began, so
/// the turn's events are dated by that instead.
#[derive(Default)]
struct NativeTurn {
    /// Index into the events where this turn's events begin.
    first_event: usize,
    has_user_item: bool,
    /// Requests from `user_message` records, each with the event index it belongs before.
    requests: Vec<(usize, Event)>,
    imported_start: Option<String>,
}

const IMPORTED_TURN_PREFIX: &str = "external-import-turn-";

impl NativeTurn {
    fn note_start(&mut self, payload: &serde_json::Value) {
        let imported = payload["turn_id"]
            .as_str()
            .is_some_and(|id| id.starts_with(IMPORTED_TURN_PREFIX));
        if imported
            && let Some(seconds) = payload["started_at"].as_i64()
            && let Some(start) = chrono::DateTime::from_timestamp(seconds, 0)
        {
            self.imported_start = Some(start.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        }
    }

    fn note_request(
        &mut self,
        payload: &serde_json::Value,
        lineno: usize,
        ts: Option<String>,
        at: usize,
    ) {
        let Some(text) = payload["message"].as_str().filter(|t| !t.trim().is_empty()) else {
            return;
        };
        let (kind, text) = classify_message("user", text.to_owned());
        if kind == EventKind::UserPrompt {
            self.requests
                .push((at, Event::text(kind, text, ts).at_line(lineno)));
        }
    }

    /// Settles the turn into `events` and starts the next one after them. `closed` says the
    /// record that ended it was the turn's own end, not the end of the records read.
    fn close(&mut self, events: &mut Vec<Event>, saw_message: &mut bool, closed: bool) {
        let turn = std::mem::take(self);
        if closed && !turn.has_user_item && !turn.requests.is_empty() {
            *saw_message = true;
            for (at, request) in turn.requests.into_iter().rev() {
                events.insert(at, request);
            }
        }
        if let Some(start) = turn.imported_start {
            for event in &mut events[turn.first_event..] {
                event.timestamp = Some(start.clone());
            }
        }
        self.first_event = events.len();
    }
}

pub(crate) fn delegated_header(record: &serde_json::Value) -> bool {
    record["type"] == "session_meta"
        && (record["payload"]["thread_source"] == "subagent"
            || record["payload"]["source"] == "subagent"
            || record["payload"]["source"]["subagent"].is_object())
}

/// The first native header identifies which recipient owns this conversation.
pub(crate) fn conversation_agent_path(record: &serde_json::Value) -> Option<&str> {
    if record["type"] != "session_meta" {
        return None;
    }
    if !delegated_header(record) {
        return Some("/root");
    }
    record["payload"]["source"]["subagent"]["thread_spawn"]["agent_path"]
        .as_str()
        .or_else(|| record["payload"]["agent_path"].as_str())
}

/// A delegated task is its recipient's request; a copy in the parent is only context.
/// Opaque bodies stay in the native transcript, and readable prompts omit routing headers.
pub(crate) fn classify_response_message_for(
    message: &serde_json::Value,
    agent_path: Option<&str>,
) -> Option<(EventKind, String)> {
    match message["type"].as_str()? {
        "message" => Some(classify_message(
            message["role"].as_str().unwrap_or(""),
            extract_content_text(message.get("content"))?,
        )),
        "agent_message" => {
            let text = extract_content_text(message.get("content"))?;
            let body = text
                .match_indices("\nPayload:")
                .find_map(|(at, delimiter)| {
                    let rest = &text[at + delimiter.len()..];
                    rest.strip_prefix("\r\n")
                        .or_else(|| rest.strip_prefix('\n'))
                        .map(str::trim)
                });
            match text.lines().next() {
                Some("Message Type: NEW_TASK") => {
                    let task = text
                        .lines()
                        .find_map(|line| line.strip_prefix("Task name: "))?;
                    let recipient = message["recipient"].as_str()?;
                    let owns_task =
                        task == recipient && recipient != "/root" && agent_path == Some(recipient);
                    let prompt = body
                        .filter(|body| !body.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            format!(
                                "Delegated task: {}",
                                task.rsplit('/').next().unwrap_or(task)
                            )
                        });
                    Some((
                        if owns_task {
                            EventKind::UserPrompt
                        } else {
                            EventKind::UserInterjection
                        },
                        prompt,
                    ))
                }
                Some("Message Type: MESSAGE" | "Message Type: FINAL_ANSWER") => Some((
                    EventKind::UserInterjection,
                    body.filter(|body| !body.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| "Agent message".into()),
                )),
                _ => Some((EventKind::Other, text)),
            }
        }
        _ => None,
    }
}

/// Only known conversational roles may appear as human or assistant speech.
/// Wrapped model input retains the human-authored span when its boundaries are explicit.
pub(crate) fn classify_message(role: &str, text: String) -> (EventKind, String) {
    if role == "assistant" {
        return (EventKind::AssistantReply, text);
    }
    if role != "user" {
        // developer / system / any new role later: the runtime speaking, not conversation
        // content.
        return (EventKind::Other, text);
    }
    let inner = wrapped_human_request(&text);
    match inner {
        // The wrapper holds text a human typed → that text is the prompt; the list around it is
        // runtime-generated.
        Some(inner) if !inner.is_empty() => (EventKind::UserPrompt, inner),
        // The wrapper holds only attachments (the user dropped an image and typed nothing) →
        // there is no prompt.
        Some(_) => (EventKind::Other, text),
        None if is_synthetic_user_text(&text) => (EventKind::Other, text),
        None => (EventKind::UserPrompt, text),
    }
}

/// Extract the human prompt, returning an empty string for context or attachments alone.
///
/// # Why peel and not classify the whole message as an injection
///
/// `# Files mentioned by the user:` is already in the injected-prefix table, so out of 76 such
/// messages on this machine **73 had the text a human typed erased outright** — not a prompt, not
/// a turn boundary, not usable as a gist. That is exactly the failure direction injection
/// detection must avoid ("better to miss a new form of injection than to classify real user input
/// as synthetic", as the comment there says), and this entry walked straight into it.
///
/// Peeling uses **the runtime's own separator**, not one more guessed heuristic: Codex says in so
/// many words "here is the user's request". And it peels only when the whole message starts with
/// a known wrapper, so a genuine human message that happens to contain that sentence is never
/// truncated.
///
/// With no marker line it returns `None` and the caller falls back to the prefix table —
/// `# Files mentioned by the user:` is still in that table, and then the message really is
/// nothing but the list.
pub fn wrapped_human_request(text: &str) -> Option<String> {
    /// The wrappers. All appear in real transcripts; each opens with a list or a selection and
    /// ends with the human's request.
    const WRAPPERS: &[&str] = &[
        // Files and images the user dropped in (76 observed)
        "# Files mentioned by the user:",
        // Text the user selected in the IDE (1 observed)
        "# Selected text:",
        // Annotations the user made on the previous reply (1 observed)
        "# Response annotations:",
        // Editor state injected by the IDE plugin: current file, open tabs, selected lines (218
        // observed, spread across 31 sessions). **Not peeling this does not inflate a count, it
        // mislabels the outcome**: the header runs 291 to 2909 characters while the human's actual
        // question is a few dozen, so when one person asks two questions in a row about the same
        // file, the bigram Jaccard of the two messages lands between 0.90 and 1.00 — "the same
        // question was asked N times over" reads that number as `Failed`, while none of those 31
        // sessions was actually stuck. Auditing 20 `failed` labels, three trace back to this one
        // (oc-19 / oc-28 / oc-33 in `eval/outcomes_to_label.jsonl`).
        "# Context from my IDE setup:",
        // The Codex app's state of its in-app browser (open tabs, current URL), written ahead of
        // the request in every message while that browser is open. Left in, it is the whole gist:
        // the block runs far longer than a title.
        "<in-app-browser-context",
    ];
    /// The marker lines Codex writes itself: the IDE extension's, then the app's.
    const REQUEST_MARKS: [&str; 2] = ["## My request for Codex:", "## My request:"];

    let s = text.trim_start();
    if !WRAPPERS.iter().any(|w| s.starts_with(w)) {
        return None;
    }
    // The request starts at the earliest marker line, which leaves the longest tail: a marker
    // further down is text the person wrote.
    let tail = REQUEST_MARKS
        .iter()
        .filter_map(|mark| after_marker_line(s, mark))
        .max_by_key(|tail| tail.len())?;
    let header = &s[..s.len() - tail.len()];
    let header = header.rsplit_once('\n')?.0;
    let mut parts = if header.starts_with("# Response annotations:") {
        wrapped_fields(header, "response-annotations", "annotation")
    } else {
        Vec::new()
    };
    if !is_only_attachments(tail) {
        parts.push(tail.trim().to_owned());
    }
    if parts.is_empty()
        && let Some(selected) = header.strip_prefix("# Selected text:")
    {
        let selected = selected.trim();
        if selected.starts_with("<selected-text>") {
            parts = wrapped_fields(selected, "selected-text", "text");
        } else {
            parts.extend(
                selected
                    .lines()
                    .filter(|line| {
                        !line
                            .trim()
                            .strip_prefix("## Selection ")
                            .is_some_and(|n| n.parse::<u32>().is_ok())
                    })
                    .map(str::to_owned),
            );
        }
    }
    Some(parts.join("\n").trim().to_owned())
}

/// The quoted reply in an annotation is context, never a fallback for an empty note.
fn wrapped_fields(header: &str, tag: &str, field: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let open = format!("<{tag}>");
    let end = format!("</{tag}>");
    let mut rest = header;
    while let Some((_, block)) = rest.split_once(&open) {
        // Tags inside JSON strings belong to the quote, not the wrapper.
        let mut stream = serde_json::Deserializer::from_str(block).into_iter::<serde_json::Value>();
        let Some(Ok(value)) = stream.next() else {
            break;
        };
        let Some(next) = block[stream.byte_offset()..]
            .trim_start()
            .strip_prefix(&end)
        else {
            break;
        };
        rest = next;
        let items = value
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(&value));
        for item in items {
            if let Some(text) = item[field]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                parts.push(text.to_owned());
            }
        }
    }
    parts
}

/// The text after `mark` where `mark` opens a line.
fn after_marker_line<'a>(s: &'a str, mark: &str) -> Option<&'a str> {
    s.match_indices(mark)
        .find(|(at, _)| *at == 0 || s.as_bytes()[at - 1] == b'\n')
        .map(|(at, _)| &s[at + mark.len()..])
}

/// Whether what is left after peeling the wrapper is nothing but attachment references.
///
/// When the user drops one image and types nothing, all that follows the marker line is a single
/// `<image name=... path=...></image>`. That is not a prompt — recording it as one makes `gist`
/// display a local temp-file path.
fn is_only_attachments(s: &str) -> bool {
    const OPEN: &str = "<image";
    const CLOSE: &str = "</image>";
    let mut rest = s;
    let mut outside = String::new();
    while let Some(i) = rest.find(OPEN) {
        outside.push_str(&rest[..i]);
        rest = match rest[i..].find(CLOSE) {
            Some(j) => &rest[i + j + CLOSE.len()..],
            // Unclosed: treat everything after it as attachment, better conservative.
            None => "",
        };
    }
    outside.push_str(rest);
    outside.trim().is_empty()
}

/// Whether this `role=user` message is a runtime injection rather than something a human typed.
///
/// # Why it exists
///
/// Codex stuffs a great deal into `role=user` before handing it to the model. In that 786 MB
/// session, out of 219 `role=user` messages **only 16 were typed by a human**:
///
/// | count | content |
/// |---|---|
/// | 199 | `<codex_internal_context source="goal">` goal reminder |
/// | 3 | `<environment_context>` environment block |
/// | 1 | `# Files mentioned by the user:` attachment list |
/// | 16 | real user input |
///
/// Not telling them apart costs what not telling a compact summary apart costs: `gist()` picks up
/// `<environment_context>` instead of the first sentence the user actually typed, and
/// `counts().prompts` runs 13 times too high.
///
/// # The test
///
/// Match on a **known prefix**, not on a generalization like "anything starting with `<`" — a
/// user can perfectly well send a message that starts with `<` (pasted HTML, a pasted XML
/// fragment). Better to miss a new form of injection (that only nudges a count high) than to
/// classify real user input as synthetic (that leaves `agit log` unable to tell what this stretch
/// of work was).
///
/// # Why these entries
///
/// A census of 977 `role=user` messages across 108 transcripts on this machine (counts in
/// parentheses). Everything added was checked to be "the runtime's words from start to finish":
///
/// * `<recommended_plugins>` (17) list of uninstalled plugins
/// * `<turn_aborted>` (6) interruption notice, same text as the one under the `developer` role
/// * `<command-name>` (8) / `<local-command-stdout>` (6) the three-part slash command, same shape
///   as Claude Code
/// * `<task-notification>` (1) background task completion notice, likewise
/// * `[Request interrupted by user]` (15) / `...for tool use]` (2) likewise
/// * `The following is the Codex agent history` (41) the evidence prompt of the automatic review
///   sub-agent, with a whole transcript embedded in the body
/// * `# AGENTS.md instructions for <path>` (1) the body of the project convention file; the other
///   spelling is `# AGENTS.md instructions` running straight into a newline and `<INSTRUCTIONS>`
///   (sessions the Codex CLI starts itself use that one, the desktop app uses the one with a
///   path), and both are the runtime's words end to end
/// * `<skill>` (1) the body of SKILL.md
///
/// **Deliberately left out**, because they carry text a human typed after them and adding them
/// would make that text disappear:
///
/// * `<ide_opened_file>` (1) — the body observed there is
///   `<ide_opened_file>...</ide_opened_file>\n\nHi`, and `Hi` is the human's.
/// * `# Selected text:` / `# Response annotations:` (1 each) /
///   `# Context from my IDE setup:` (218) — these go through [`wrapped_human_request`] to be
///   peeled, not through this table. With the last one in this table, the human's actual question
///   would be erased outright across 31 sessions.
///
/// These others **look** like tags but were pasted in by a human, and are exactly why a
/// generalization does not work: `<Trial 352671793 executor_1> ...` (5, a pasted log),
/// `[Einsia][bridge] WS send ...` (4, a pasted log), `[Image #1] ... take a look at ...` (2, an
/// image followed by human words).
fn is_synthetic_user_text(text: &str) -> bool {
    const INJECTED: &[&str] = &[
        "<codex_internal_context",
        "<environment_context>",
        "<user_instructions>",
        "<permissions instructions>",
        "<recommended_plugins>",
        "<turn_aborted>",
        "<skill>",
        // Two headers for the same injection: one with a path, one running straight into a
        // newline. The first is not a prefix of the second, so both are listed.
        "# AGENTS.md instructions for ",
        "# AGENTS.md instructions\n",
        // Without `## My request for Codex:` the message really is nothing but the list.
        "# Files mentioned by the user:",
        // The three-part slash command, same shape in both runtimes.
        "<command-name>",
        "<local-command-stdout>",
        "<local-command-caveat>",
        "<task-notification>",
        // Listed separately: the second does not start with the first.
        "[Request interrupted by user]",
        "[Request interrupted by user for tool use]",
        "The following is the Codex agent history",
    ];
    let s = text.trim_start();
    INJECTED.iter().any(|p| s.starts_with(p))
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

fn extract_content_text(content: Option<&serde_json::Value>) -> Option<String> {
    let arr = content?.as_array()?;
    let parts: Vec<&str> = arr
        .iter()
        .filter_map(|b| b.get("text").and_then(|x| x.as_str()))
        .filter(|t| !t.trim().is_empty())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

/// Extract searchable text from Codex's `function_call_output.output` field.
///
/// Current rollouts use a string, while forward-compatible callers may hand us a
/// block array or an object carrying `text`/`content`.  Unknown shapes are left
/// out of the IR and counted as `Other` by the parser.
fn extract_output_text(output: Option<&serde_json::Value>) -> Option<String> {
    let output = output?;
    if let Some(s) = output.as_str() {
        return (!s.trim().is_empty()).then(|| s.to_string());
    }
    if let Some(text) = output.get("text").and_then(|x| x.as_str()) {
        return (!text.trim().is_empty()).then(|| text.to_string());
    }
    if let Some(content) = output.get("content") {
        return extract_content_text(Some(content));
    }
    extract_content_text(Some(output))
}

#[cfg(test)]
mod tests {
    // An explicitly selected export must cover admitted capture prefixes without enlarging
    // the budget available to read-only native inspection.
    #[test]
    fn native_export_exceeds_preview_budget_without_weakening_capture_bounds() {
        use super::super::{
            Adapter,
            native_snapshot::{Limits, MAX_NATIVE_BYTES, Source, Unavailable},
        };
        use super::Codex;
        use sha2::{Digest, Sha256};
        use std::io::Write;

        let directory = tempfile::tempdir().unwrap();
        let cwd = directory.path().canonicalize().unwrap();
        let home = cwd.join("native-home");
        std::fs::create_dir_all(home.join("sessions")).unwrap();
        let native = "00000000-0000-4000-8000-000000000001";
        let path = home
            .join("sessions")
            .join(format!("rollout-2026-10-03T00-00-00-{native}.jsonl"));
        let mut file = std::fs::File::create(&path).unwrap();
        let header = format!(
            "{}\n",
            serde_json::json!({"type":"session_meta","payload":{"id":native,"cwd":cwd}})
        );
        let record = format!(
            "{}\n",
            serde_json::json!({"type":"response_item","payload":{
                "type":"message","role":"assistant","content":[{"type":"output_text","text":"x".repeat(128 * 1024)}]
            }})
        );
        let mut digest = Sha256::new();
        for bytes in std::iter::once(header.as_bytes()).chain(std::iter::repeat_n(
            record.as_bytes(),
            MAX_NATIVE_BYTES / record.len() + 1,
        )) {
            file.write_all(bytes).unwrap();
            digest.update(bytes);
        }
        file.flush().unwrap();
        let length = file.metadata().unwrap().len();
        assert!(length > MAX_NATIVE_BYTES as u64);
        let source = Source {
            runtime: "codex",
            session_id: native.into(),
            path: path.clone(),
            database: false,
        };
        assert_eq!(
            Codex
                .snapshot_native_readonly(&source, Limits::default())
                .unwrap_err(),
            Unavailable::hit(
                super::super::native_snapshot::Stage::Read,
                super::super::native_snapshot::Limit::Bytes,
                length as usize,
                MAX_NATIVE_BYTES
            )
        );
        let exported = Codex.read_native_bytes_at(native, &path).unwrap();
        assert_eq!(exported.len() as u64, length);
        let expected_digest = digest.finalize();
        assert_eq!(Sha256::digest(&exported), expected_digest);
        drop(exported);
        #[cfg(feature = "rc")]
        crate::rc::with_agit_home(&cwd.join("agit"), || {
            use crate::domain::link::{Link, NativeBinding};
            let db = rusqlite::Connection::open(home.join("state_1.sqlite")).unwrap();
            db.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, cwd TEXT, first_user_message TEXT, thread_source TEXT, updated_at_ms INTEGER, archived INTEGER)").unwrap();
            db.execute(
                "INSERT INTO threads VALUES (?1,?2,?3,'question','cli',1,0)",
                rusqlite::params![native, path.to_str(), cwd.to_str()],
            )
            .unwrap();
            let source = crate::rc::runtime_sources::Registry::open()
                .unwrap()
                .register(&home, None, None, None)
                .unwrap();
            let link = Link::from_native(
                NativeBinding {
                    source: crate::protocol::NativeSourceRef {
                        source_id: source.source_id,
                        generation: source.generation,
                    },
                    thread_id: native.into(),
                },
                &cwd,
            )
            .unwrap();
            let exported = link.read_bytes().unwrap();
            assert_eq!(exported.len() as u64, length);
            assert_eq!(Sha256::digest(&exported), expected_digest);
            drop(exported);
            file.set_len(512 * 1024 * 1024 + 1).unwrap();
            assert!(link.read_bytes().is_err());
        });
        file.set_len(512 * 1024 * 1024 + 1).unwrap();
        assert!(Codex.read_native_bytes_at(native, &path).is_err());
    }

    #[test]
    fn session_choice_headers_preserve_explicit_internal_session_discovery() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("session.jsonl");
        let cases = [
            (
                serde_json::json!({"subagent": {"other": "guardian"}}),
                false,
            ),
            (
                serde_json::json!({"subagent": {"thread_spawn": {"agent_role": "guardian"}}}),
                true,
            ),
            (serde_json::json!({"subagent": "review"}), true),
            (serde_json::json!({"subagent": {"other": "unknown"}}), true),
            (serde_json::json!("guardian"), true),
            (serde_json::Value::Null, true),
        ];
        for (source, visible) in cases {
            let header = serde_json::json!({
                "type": "session_meta",
                "payload": {"id": "native-id", "cwd": "/project", "source": source}
            });
            let content = format!(
                "{header}\n{}\n",
                "guardian approval transcript".repeat(1 << 16)
            );
            std::fs::write(&file, &content).unwrap();
            assert_eq!(
                super::primary_meta(&file, true).is_some(),
                visible,
                "{source}"
            );
            assert_eq!(
                super::primary_meta(&file, false),
                Some(("native-id".to_owned(), "/project".to_owned()))
            );
            assert_eq!(std::fs::read_to_string(&file).unwrap(), content);
        }
        // A side conversation keeps a user origin and only its attachment hides it; the header
        // is judged where a cold carrier is decoded, since its plain name does not exist.
        let header = serde_json::json!({
            "type": "session_meta",
            "payload": {"id": "side", "cwd": "/project", "thread_source": "user",
                        "forked_from_id": "native-id", "attached_thread": true}
        });
        let carrier = directory.path().join("side.jsonl.zst");
        std::fs::write(
            &carrier,
            ruzstd::encoding::compress_to_vec(
                format!("{header}\n").as_bytes(),
                ruzstd::encoding::CompressionLevel::Fastest,
            ),
        )
        .unwrap();
        assert!(super::primary_meta(&carrier, true).is_none());
        assert_eq!(
            super::primary_meta(&carrier, false),
            Some(("side".to_owned(), "/project".to_owned()))
        );
    }

    use super::*;

    struct CodexHomeGuard(Option<std::ffi::OsString>);

    impl Drop for CodexHomeGuard {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                // SAFETY: tests that mutate process configuration hold config::env_lock.
                unsafe { std::env::set_var("CODEX_HOME", previous) };
            } else {
                // SAFETY: tests that mutate process configuration hold config::env_lock.
                unsafe { std::env::remove_var("CODEX_HOME") };
            }
        }
    }

    fn rollout_path(root: &Path, id: &str) -> PathBuf {
        root.join("sessions/2026/09/11")
            .join(format!("rollout-2026-09-11T00-00-00-{id}.jsonl"))
    }

    fn record(ordinal: u64, role: &str, text: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({
                "ordinal": ordinal,
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": role,
                    "content": [{"type": "input_text", "text": text}],
                },
            })
        )
    }

    fn header(id: &str, ordinal: u64, history: Option<(&str, u64, usize)>) -> String {
        let mut payload = serde_json::json!({"id": id, "cwd": "/repo"});
        if let Some((parent, boundary, byte_offset)) = history {
            payload["forked_from_id"] = serde_json::Value::String(parent.to_owned());
            payload["forked_from_ordinal_exclusive"] = boundary.into();
            payload["history_mode"] = serde_json::Value::String("paginated".to_owned());
            payload["history_base"] = serde_json::json!({
                "thread_id": parent,
                "end_ordinal_exclusive": boundary,
                "end_byte_offset": byte_offset,
            });
        }
        format!(
            "{}\n",
            serde_json::json!({"ordinal": ordinal, "type": "session_meta", "payload": payload})
        )
    }

    #[test]
    fn parent_prefix_admission_precedes_decoding_and_preserves_validation() {
        use super::super::native_snapshot::Unavailable;

        let mut parts = RolloutParts {
            header: header("parent", 0, None).into_bytes(),
            body: format!(
                "\n{}\n{}\n",
                record(1, "user", "first"),
                record(2, "assistant", "second")
            )
            .into_bytes(),
            header_ordinal: Some(0),
        };
        let point = |parts: &RolloutParts, ordinal_exclusive| HistoryPoint {
            source_id: "parent".into(),
            ordinal_exclusive,
            byte_offset: (parts.header.len() + parts.body.len()) as u64,
        };
        let mut remaining = Some(2);
        assert_eq!(
            validated_prefix_end(&parts, &point(&parts, 3), &mut remaining).unwrap(),
            parts.body.len()
        );
        assert_eq!(remaining, Some(0));

        parts.body.extend_from_slice(b"malformed\n");
        for (allowance, expected) in [
            (Some(2), Unavailable::BudgetExceeded),
            (Some(3), Unavailable::Incomplete),
            (None, Unavailable::Incomplete),
        ] {
            let mut remaining = allowance;
            assert_eq!(
                validated_prefix_end(&parts, &point(&parts, 4), &mut remaining).unwrap_err(),
                expected
            );
        }
        parts.body = b"malformed\n".to_vec();
        assert_eq!(
            validated_prefix_end(&parts, &point(&parts, 1), &mut Some(0)).unwrap_err(),
            Unavailable::BudgetExceeded
        );
        parts.body = b" \n".to_vec();
        assert_eq!(
            validated_prefix_end(&parts, &point(&parts, 1), &mut Some(1)).unwrap_err(),
            Unavailable::Incomplete
        );
    }

    /// Ancestor validation shares admission while the reconstructed leaf retains its unfinished tail.
    #[test]
    #[cfg(feature = "cli")]
    fn pending_parent_admission_is_shared_without_changing_ordinary_capture() {
        use super::super::native_snapshot::{Limits, Source, Unavailable};

        let _environment = crate::infra::config::env_lock();
        let previous = std::env::var_os("CODEX_HOME");
        let _restore = CodexHomeGuard(previous);
        let home = tempfile::tempdir().unwrap();
        // SAFETY: this test holds the process-wide configuration lock.
        unsafe { std::env::set_var("CODEX_HOME", home.path()) };

        let grand_id = "10101010-1010-4010-8010-101010101010";
        let parent_id = "20202020-2020-4020-8020-202020202020";
        let leaf_id = "30303030-3030-4030-8030-303030303030";
        let grand_path = rollout_path(home.path(), grand_id);
        let parent_path = rollout_path(home.path(), parent_id);
        let leaf_path = rollout_path(home.path(), leaf_id);
        std::fs::create_dir_all(grand_path.parent().unwrap()).unwrap();
        let grand_body = record(1, "user", "selected grandparent");
        let grand_prefix = format!("{}{grand_body}", header(grand_id, 0, None));
        std::fs::write(&grand_path, format!("{grand_prefix}unselected suffix\n")).unwrap();
        let parent_header = header(parent_id, 2, Some((grand_id, 2, grand_prefix.len())));
        let first = record(3, "assistant", "selected parent");
        let second = record(4, "user", "selected later parent");
        let incomplete_leaf = "{\"type\":";
        let source = Source {
            runtime: "codex",
            session_id: leaf_id.into(),
            path: leaf_path.clone(),
            database: false,
        };
        let limits = |records| Limits {
            records,
            ..Limits::default()
        };

        let malformed_parent = format!("{parent_header}{first}malformed\n");
        std::fs::write(&parent_path, &malformed_parent).unwrap();
        std::fs::write(
            &leaf_path,
            format!(
                "{}{incomplete_leaf}",
                header(leaf_id, 5, Some((parent_id, 5, malformed_parent.len())))
            ),
        )
        .unwrap();
        assert_eq!(
            read_pending_bytes(&source, limits(2)).unwrap_err(),
            Unavailable::BudgetExceeded
        );
        assert_eq!(
            read_pending_bytes(&source, limits(3)).unwrap_err(),
            Unavailable::Incomplete
        );
        assert_eq!(
            lineage_snapshot(&source, limits(2)).unwrap_err(),
            Unavailable::Incomplete
        );

        let parent_prefix = format!("{parent_header}{first}{second}");
        std::fs::write(&parent_path, format!("{parent_prefix}unselected suffix\n")).unwrap();
        let leaf_header = header(leaf_id, 5, Some((parent_id, 5, parent_prefix.len())));
        std::fs::write(&leaf_path, format!("{leaf_header}{incomplete_leaf}")).unwrap();
        let expected = format!("{leaf_header}{grand_body}{first}{second}{incomplete_leaf}");
        assert_eq!(
            read_pending_bytes(&source, limits(3)).unwrap(),
            expected.as_bytes()
        );
        assert_eq!(
            read_pending_bytes(&source, limits(2)).unwrap_err(),
            Unavailable::BudgetExceeded
        );
        assert_eq!(
            Codex.read_native_bytes_at(leaf_id, &leaf_path).unwrap(),
            expected.as_bytes()
        );
        assert_eq!(
            lineage_snapshot(&source, Limits::default()).unwrap_err(),
            Unavailable::Incomplete
        );

        let complete_leaf = record(6, "assistant", "healthy leaf");
        std::fs::write(&leaf_path, format!("{leaf_header}{complete_leaf}")).unwrap();
        let expected = format!("{leaf_header}{grand_body}{first}{second}{complete_leaf}");
        assert_eq!(
            lineage_snapshot(&source, Limits::default()).unwrap().bytes,
            expected.as_bytes()
        );
        assert_eq!(
            lineage_snapshot(&source, limits(3)).unwrap_err(),
            Unavailable::hit(
                super::super::native_snapshot::Stage::Count,
                super::super::native_snapshot::Limit::Records,
                expected.lines().count(),
                3
            )
        );
    }

    /// A paginated thread continues through segments named `<thread>_<segment>`, each pointing at
    /// the previous segment by that segment's own id, and Codex compresses whichever of them go
    /// cold. Matching the thread half of a segment name, or only plain carriers, leaves the leaf
    /// without its history.
    #[test]
    fn lineage_crosses_segments_into_a_compressed_root() {
        use super::super::native_snapshot::{Limits, Source, lookup_codex_rollout_in};

        let home = tempfile::tempdir().unwrap();
        let thread = "40404040-4040-4040-8040-404040404040";
        let middle = "50505050-5050-4050-8050-505050505050";
        let leaf = "60606060-6060-4060-8060-606060606060";
        let root_path = rollout_path(home.path(), thread);
        let middle_path = rollout_path(home.path(), &format!("{thread}_{middle}"));
        let leaf_path = rollout_path(home.path(), &format!("{thread}_{leaf}"));
        std::fs::create_dir_all(root_path.parent().unwrap()).unwrap();
        let root_body = record(1, "user", "root");
        let root_prefix = format!("{}{root_body}", header(thread, 0, None));
        std::fs::write(
            root_path.with_extension("jsonl.zst"),
            ruzstd::encoding::compress_to_vec(
                root_prefix.as_bytes(),
                ruzstd::encoding::CompressionLevel::Fastest,
            ),
        )
        .unwrap();
        let middle_body = record(3, "assistant", "middle");
        let middle_prefix = format!(
            "{}{middle_body}",
            header(thread, 2, Some((thread, 2, root_prefix.len())))
        );
        std::fs::write(&middle_path, &middle_prefix).unwrap();
        let leaf_header = header(thread, 4, Some((middle, 4, middle_prefix.len())));
        let leaf_body = record(5, "user", "leaf");
        std::fs::write(&leaf_path, format!("{leaf_header}{leaf_body}")).unwrap();

        let source = Source {
            runtime: "codex",
            session_id: thread.into(),
            path: leaf_path,
            database: false,
        };
        let bytes =
            lineage_bytes_with_lookup(&source, Limits::default(), false, None, |id, limits| {
                lookup_codex_rollout_in(home.path(), id, limits)
            })
            .unwrap();
        assert_eq!(
            bytes,
            format!("{leaf_header}{root_body}{middle_body}{leaf_body}").as_bytes()
        );
        assert_eq!(std::fs::read_to_string(&root_path).unwrap(), root_prefix);
    }

    /// A capture never loses what a thread already wrote: when a later segment of the same
    /// thread starts its history before the end of the previous one, the records after that cut
    /// stay, and the stream keeps the thread's first header. A fork child still takes only its
    /// parent's prefix. Header-only spans place every carrier where a full read puts it, so a
    /// boundary recorded against an earlier segment maps into the current stream.
    #[test]
    fn capture_keeps_a_rewound_segment_tail_and_maps_every_carrier() {
        use super::super::native_snapshot::{Limits, Source, lookup_codex_rollout_in};

        let home = tempfile::tempdir().unwrap();
        let thread = "70707070-7070-4070-8070-707070707070";
        let segment = "80808080-8080-4080-8080-808080808080";
        let fork = "90909090-9090-4090-8090-909090909090";
        let root_path = rollout_path(home.path(), thread);
        let segment_path = rollout_path(home.path(), &format!("{thread}_{segment}"));
        let fork_path = rollout_path(home.path(), fork);
        std::fs::create_dir_all(root_path.parent().unwrap()).unwrap();
        let root_header = header(thread, 0, None);
        let kept = record(1, "user", "kept");
        let rewound = record(2, "user", "interrupted and replaced");
        let cut = root_header.len() + kept.len();
        std::fs::write(&root_path, format!("{root_header}{kept}{rewound}")).unwrap();
        let segment_header = header(thread, 2, Some((thread, 2, cut)));
        let replacement = record(3, "user", "replacement");
        std::fs::write(&segment_path, format!("{segment_header}{replacement}")).unwrap();
        let fork_header = header(fork, 2, Some((thread, 2, cut)));
        let child = record(3, "user", "child");
        std::fs::write(&fork_path, format!("{fork_header}{child}")).unwrap();

        let capture = |id: &str, path: &PathBuf, full: bool| {
            let source = Source {
                runtime: "codex",
                session_id: id.into(),
                path: path.clone(),
                database: false,
            };
            let captured =
                capture_lineage_with_lookup(&source, Limits::default(), full, |id, limits| {
                    lookup_codex_rollout_in(home.path(), id, limits)
                })
                .unwrap();
            if full {
                let stopped = capture_lineage_with_lookup_until(
                    &source,
                    Limits::default(),
                    true,
                    |id, limits| {
                        plain_stop_source(
                            id,
                            super::super::native_snapshot::codex_carrier_in(
                                home.path(),
                                id,
                                limits,
                            )?,
                        )
                    },
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(30)),
                )
                .unwrap();
                assert_eq!(stopped, captured);
                #[cfg(feature = "cli")]
                {
                    let mut streamed = Vec::new();
                    lineage_stream::visit_with_lookup(
                        &source,
                        true,
                        |id, limits| lookup_codex_rollout_in(home.path(), id, limits),
                        |line| {
                            streamed.extend_from_slice(line);
                            Ok(())
                        },
                    )
                    .unwrap();
                    assert_eq!(streamed, captured.0);
                    let retained = std::fs::metadata(path).unwrap().len() as usize
                        + std::fs::metadata(&root_path).unwrap().len() as usize;
                    let remaining = streamed.len() - 1;
                    let refused = capture_lineage_with_lookup(
                        &source,
                        Limits {
                            working_bytes: retained + remaining,
                            ..Limits::default()
                        },
                        true,
                        |id, limits| lookup_codex_rollout_in(home.path(), id, limits),
                    )
                    .unwrap_err();
                    use crate::adapter::native_snapshot::{Limit, Stage, Unavailable};
                    assert_eq!(
                        refused,
                        Unavailable::hit(
                            Stage::Reconstruct,
                            Limit::WorkingBytes,
                            streamed.len(),
                            remaining
                        )
                    );
                }
            }
            captured
        };
        let (bytes, spans) = capture(thread, &segment_path, true);
        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            format!("{root_header}{kept}{rewound}{replacement}")
        );
        assert_eq!(capture(thread, &segment_path, false).1, spans);
        let root_len = std::fs::metadata(&root_path).unwrap().len();
        assert_eq!(capture_offset(&spans, &root_path, root_len), Some(root_len));
        let segment_len = std::fs::metadata(&segment_path).unwrap().len();
        assert_eq!(
            capture_offset(&spans, &segment_path, segment_len),
            Some(bytes.len() as u64)
        );
        assert_eq!(capture_offset(&spans, &fork_path, 1), None);

        let (bytes, spans) = capture(fork, &fork_path, true);
        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            format!("{fork_header}{kept}{child}")
        );
        let fork_len = std::fs::metadata(&fork_path).unwrap().len();
        assert_eq!(
            capture_offset(&spans, &fork_path, fork_len),
            Some(bytes.len() as u64)
        );
        assert_eq!(capture_offset(&spans, &root_path, root_len), None);
        std::fs::write(&root_path, format!("{root_header}{kept}{rewound}partial")).unwrap();
        assert_eq!(
            capture(thread, &segment_path, true).0,
            format!("{root_header}{kept}{rewound}{replacement}").as_bytes()
        );
    }

    #[test]
    fn fork_snapshot_places_the_fixed_parent_prefix_before_child_history() {
        let _environment = crate::infra::config::env_lock();
        let previous = std::env::var_os("CODEX_HOME");
        let _restore = CodexHomeGuard(previous);
        let home = tempfile::tempdir().unwrap();
        // SAFETY: this test holds the process-wide configuration lock.
        unsafe { std::env::set_var("CODEX_HOME", home.path()) };

        let parent_id = "11111111-1111-4111-8111-111111111111";
        let child_id = "22222222-2222-4222-8222-222222222222";
        let parent_path = rollout_path(home.path(), parent_id);
        let child_path = rollout_path(home.path(), child_id);
        std::fs::create_dir_all(parent_path.parent().unwrap()).unwrap();
        let parent_prefix = format!(
            "{}{}{}",
            header(parent_id, 0, None),
            record(1, "user", "parent question"),
            record(2, "assistant", "parent answer"),
        );
        let parent = format!(
            "{}{}",
            parent_prefix,
            record(3, "user", "parent continued elsewhere"),
        );
        let child = format!(
            "{}{}{}",
            header(child_id, 3, Some((parent_id, 3, parent_prefix.len()))),
            record(4, "user", "child question"),
            record(5, "assistant", "child answer"),
        );
        std::fs::write(&parent_path, parent).unwrap();
        std::fs::write(&child_path, &child).unwrap();

        let source = super::super::native_snapshot::Source {
            runtime: "codex",
            session_id: child_id.to_owned(),
            path: child_path.clone(),
            database: false,
        };
        let first = lineage_snapshot(&source, super::super::native_snapshot::Limits::default())
            .unwrap()
            .bytes;
        let text = String::from_utf8(first.clone()).unwrap();
        let history = Codex.parse(&text).unwrap();
        assert_eq!(history.id, child_id);
        assert_eq!(history.counts().prompts, 2);
        assert_eq!(history.counts().replies, 2);
        assert!(text.contains("parent question"));
        assert!(!text.contains("parent continued elsewhere"));
        assert!(text.find("parent answer") < text.find("child question"));

        std::fs::write(
            &child_path,
            format!("{child}{}", record(6, "user", "later child turn")),
        )
        .unwrap();
        let grown = lineage_snapshot(&source, super::super::native_snapshot::Limits::default())
            .unwrap()
            .bytes;
        assert!(grown.starts_with(&first));
    }

    #[test]
    fn history_base_resolves_a_physical_rollout_for_the_logical_parent() {
        let _environment = crate::infra::config::env_lock();
        let previous = std::env::var_os("CODEX_HOME");
        let _restore = CodexHomeGuard(previous);
        let home = tempfile::tempdir().unwrap();
        // SAFETY: this test holds the process-wide configuration lock.
        unsafe { std::env::set_var("CODEX_HOME", home.path()) };

        let logical_parent = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let parent_rollout = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        let child_id = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
        let active_parent_path = rollout_path(home.path(), logical_parent);
        let parent_path = home.path().join("archived_sessions").join(format!(
            "rollout-2026-09-10T00-00-00-{parent_rollout}.jsonl"
        ));
        let child_path = rollout_path(home.path(), child_id);
        std::fs::create_dir_all(active_parent_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(parent_path.parent().unwrap()).unwrap();
        let frozen_parent = format!(
            "{}{}",
            header(logical_parent, 0, None),
            record(1, "user", "history through the archived physical rollout"),
        );
        std::fs::write(&parent_path, &frozen_parent).unwrap();
        std::fs::write(
            &active_parent_path,
            format!(
                "{}{}",
                header(logical_parent, 0, None),
                record(1, "user", "replacement rollout must not be selected"),
            ),
        )
        .unwrap();
        let database = home.path().join("state_1.sqlite");
        let connection = rusqlite::Connection::open(database).unwrap();
        connection
            .execute_batch("CREATE TABLE threads (id TEXT, rollout_path TEXT);")
            .unwrap();
        connection
            .execute(
                "INSERT INTO threads VALUES (?1, ?2)",
                [parent_rollout, active_parent_path.to_str().unwrap()],
            )
            .unwrap();
        let child_meta = serde_json::json!({
            "ordinal": 2,
            "type": "session_meta",
            "payload": {
                "id": child_id,
                "cwd": "/repo",
                "history_mode": "paginated",
                "forked_from_id": logical_parent,
                "forked_from_ordinal_exclusive": 2,
                "history_base": {
                    "thread_id": parent_rollout,
                    "end_ordinal_exclusive": 2,
                    "end_byte_offset": frozen_parent.len(),
                },
            },
        });
        std::fs::write(
            &child_path,
            format!(
                "{child_meta}\n{}",
                record(3, "assistant", "replacement history loaded"),
            ),
        )
        .unwrap();

        let source = super::super::native_snapshot::Source {
            runtime: "codex",
            session_id: child_id.to_owned(),
            path: child_path,
            database: false,
        };
        let bytes = lineage_snapshot(&source, super::super::native_snapshot::Limits::default())
            .unwrap()
            .bytes;
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("history through the archived physical rollout"));
        assert!(!text.contains("replacement rollout must not be selected"));
        assert!(text.find("physical rollout") < text.find("replacement history loaded"));
    }

    #[test]
    fn rollback_leaf_and_original_rollout_use_distinct_physical_cycle_identities() {
        let _environment = crate::infra::config::env_lock();
        let previous = std::env::var_os("CODEX_HOME");
        let _restore = CodexHomeGuard(previous);
        let home = tempfile::tempdir().unwrap();
        // SAFETY: this test holds the process-wide configuration lock.
        unsafe { std::env::set_var("CODEX_HOME", home.path()) };

        let logical_id = "abababab-abab-4aba-8aba-abababababab";
        let replacement_rollout = "cdcdcdcd-cdcd-4cdc-8cdc-cdcdcdcdcdcd";
        let original_path = home
            .path()
            .join("archived_sessions")
            .join(format!("rollout-2026-09-10T00-00-00-{logical_id}.jsonl"));
        let replacement_path = rollout_path(home.path(), replacement_rollout);
        std::fs::create_dir_all(original_path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(replacement_path.parent().unwrap()).unwrap();
        let original = format!(
            "{}{}",
            header(logical_id, 0, None),
            record(1, "user", "before rollback"),
        );
        std::fs::write(&original_path, &original).unwrap();
        std::fs::write(
            &replacement_path,
            format!(
                "{}{}",
                header(logical_id, 2, Some((logical_id, 2, original.len()))),
                record(3, "assistant", "after rollback"),
            ),
        )
        .unwrap();
        let source = super::super::native_snapshot::Source {
            runtime: "codex",
            session_id: logical_id.to_owned(),
            path: replacement_path,
            database: false,
        };
        let text = String::from_utf8(
            lineage_snapshot(&source, super::super::native_snapshot::Limits::default())
                .unwrap()
                .bytes,
        )
        .unwrap();
        assert!(text.find("before rollback") < text.find("after rollback"));
    }

    #[test]
    fn legacy_restored_copy_is_self_contained_even_when_its_old_pointer_remains() {
        let _environment = crate::infra::config::env_lock();
        let previous = std::env::var_os("CODEX_HOME");
        let _restore = CodexHomeGuard(previous);
        let home = tempfile::tempdir().unwrap();
        // SAFETY: this test holds the process-wide configuration lock.
        unsafe { std::env::set_var("CODEX_HOME", home.path()) };

        let id = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
        let missing_parent = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
        let path = rollout_path(home.path(), id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = format!(
            "{}\n{}{}",
            serde_json::json!({
                "type": "session_meta",
                "payload": {
                    "id": id,
                    "cwd": "/repo",
                    "history_mode": "legacy",
                    "history_base": {
                        "thread_id": missing_parent,
                        "end_ordinal_exclusive": 2,
                        "end_byte_offset": 999,
                    },
                },
            }),
            record(1, "user", "the restored copy already contains its parent"),
            record(2, "assistant", "continue locally"),
        );
        std::fs::write(&path, &text).unwrap();
        let source = super::super::native_snapshot::Source {
            runtime: "codex",
            session_id: id.to_owned(),
            path,
            database: false,
        };
        let snapshot =
            lineage_snapshot(&source, super::super::native_snapshot::Limits::default()).unwrap();
        assert_eq!(snapshot.bytes, text.as_bytes());
    }

    #[test]
    fn truncated_parent_before_the_saved_byte_and_ordinal_boundary_is_rejected() {
        let _environment = crate::infra::config::env_lock();
        let previous = std::env::var_os("CODEX_HOME");
        let _restore = CodexHomeGuard(previous);
        let home = tempfile::tempdir().unwrap();
        // SAFETY: this test holds the process-wide configuration lock.
        unsafe { std::env::set_var("CODEX_HOME", home.path()) };

        let parent_id = "ffffffff-ffff-4fff-8fff-ffffffffffff";
        let child_id = "99999999-9999-4999-8999-999999999999";
        let parent_path = rollout_path(home.path(), parent_id);
        let child_path = rollout_path(home.path(), child_id);
        std::fs::create_dir_all(parent_path.parent().unwrap()).unwrap();
        let parent_header = header(parent_id, 0, None);
        let first = record(1, "user", "still present");
        let missing = record(2, "assistant", "was truncated cleanly");
        let declared_offset = parent_header.len() + first.len() + missing.len();
        std::fs::write(&parent_path, format!("{parent_header}{first}")).unwrap();
        std::fs::write(
            &child_path,
            format!(
                "{}{}",
                header(child_id, 3, Some((parent_id, 3, declared_offset))),
                record(3, "user", "child"),
            ),
        )
        .unwrap();
        let source = super::super::native_snapshot::Source {
            runtime: "codex",
            session_id: child_id.to_owned(),
            path: child_path,
            database: false,
        };
        assert_eq!(
            lineage_snapshot(&source, super::super::native_snapshot::Limits::default())
                .unwrap_err(),
            super::super::native_snapshot::Unavailable::Incomplete
        );
    }

    #[test]
    fn a_parent_relation_without_a_fork_boundary_stays_standalone() {
        let id = "33333333-3333-4333-8333-333333333333";
        let mut payload = serde_json::json!({
            "id": id,
            "cwd": "/repo",
            "forked_from_id": "44444444-4444-4444-8444-444444444444",
            "thread_source": "subagent",
        });
        payload["subagent_history_start_ordinal"] = 7.into();
        let text = format!(
            "{}\n{}",
            serde_json::json!({"ordinal": 0, "type": "session_meta", "payload": payload}),
            record(1, "user", "bounded subtask"),
        );
        let (parts, history) = split_rollout(text.as_bytes().to_vec(), Some(id)).unwrap();
        assert!(history.is_none());
        let mut unchanged = parts.header;
        unchanged.extend(parts.body);
        assert_eq!(unchanged, text.as_bytes());
    }

    #[test]
    fn configured_codex_home_controls_sessions_and_index_location() {
        assert_eq!(
            codex_home_from(
                Some(OsStr::new("/runtime/codex")),
                Some(OsStr::new("/home/me")),
            ),
            Some(PathBuf::from("/runtime/codex"))
        );
        assert_eq!(
            codex_home_from(Some(OsStr::new("")), Some(OsStr::new("/home/me"))),
            Some(PathBuf::from("/home/me/.codex"))
        );
        assert_eq!(codex_home_from(None, None), None);
    }

    #[test]
    fn id_extracted_from_filename() {
        let p = Path::new("rollout-2026-07-25T18-20-01-019f9a81-6fc8-7c41-8280-2d8e6dabe93f.jsonl");
        assert_eq!(
            id_from_filename(p).unwrap(),
            "019f9a81-6fc8-7c41-8280-2d8e6dabe93f"
        );
        let segment = Path::new(
            "rollout-2026-09-14T18-37-11-01a08c11-12a4-7201-9147-4c3b5eb2316a_01a09f7e-075b-7761-83c4-adabae22bc12.jsonl.zst",
        );
        assert_eq!(
            id_from_filename(segment).unwrap(),
            "01a09f7e-075b-7761-83c4-adabae22bc12"
        );
    }

    #[test]
    fn parses_meta_messages_edits_and_reasoning() {
        let text = r#"{"type":"session_meta","timestamp":"2026-01-01T00:00:00Z","payload":{"id":"s1","cwd":"/repo"}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"refactor this"}]}}
{"type":"response_item","payload":{"type":"reasoning","summary":[]}}
{"type":"event_msg","payload":{"type":"patch_apply_end","changes":{"/repo/a.rs":{},"/repo/b.rs":{}},"success":true}}"#;
        let s = Codex.parse(text).unwrap();
        assert_eq!(s.id, "s1");
        assert_eq!(s.cwd.as_deref(), Some("/repo"));
        let c = s.counts();
        assert_eq!(c.prompts, 1);
        assert_eq!(c.edits, 1);
        assert_eq!(c.dropped, 1, "encrypted reasoning counts toward dropped");
    }

    /// Pins how a Codex thread imported from another agent reads: one request per turn, from
    /// the `response_item` user line where the writer has one and from the `user_message` record
    /// where it doesn't (the older import writer), and every event of an imported turn dated by
    /// the turn's `started_at` rather than the import instant on each line. A native turn that
    /// carries both records keeps one request and its own times. A parser reading requests only
    /// from `response_item` drops every request of the older shape; one reading both records
    /// counts native requests twice.
    #[test]
    fn imported_turns_keep_their_requests_and_original_times() {
        let at = "2026-11-09T17:06:11.658Z";
        let line = |record: serde_json::Value| {
            let mut record = record;
            record["timestamp"] = at.into();
            record.to_string()
        };
        let started = |turn: u32, seconds: i64| {
            line(
                serde_json::json!({"type":"event_msg","payload":{"type":"task_started",
                "turn_id":format!("external-import-turn-{turn}"),"started_at":seconds}}),
            )
        };
        let complete = |turn: u32, seconds: i64| {
            line(
                serde_json::json!({"type":"event_msg","payload":{"type":"task_complete",
                "turn_id":format!("external-import-turn-{turn}"),"started_at":seconds}}),
            )
        };
        let event = |text: &str| {
            line(
                serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":text}}),
            )
        };
        let item = |role: &str, text: &str| {
            line(
                serde_json::json!({"type":"response_item","payload":{"type":"message","role":role,
                "content":[{"type":if role == "user" {"input_text"} else {"output_text"},"text":text}]}}),
            )
        };
        let header =
            line(serde_json::json!({"type":"session_meta","payload":{"id":"s1","cwd":"/repo"}}));
        let turn = |n: u32, seconds: i64, request: &str, with_item: bool| {
            let mut lines = vec![started(n, seconds), event(request)];
            if with_item {
                lines.push(item("user", request));
            }
            lines.extend([item("assistant", "done"), complete(n, seconds)]);
            lines
        };
        // The current import writer: `task_started`, then both request records.
        let current: Vec<String> = std::iter::once(header.clone())
            .chain(turn(1, 1_793_844_000, "why does deploy fail?", true))
            .chain(turn(2, 1_793_847_600, "fix it", true))
            .collect();
        // The older one: no `task_started` and no `response_item` user line.
        let older: Vec<String> = std::iter::once(header.clone())
            .chain(
                turn(1, 1_793_844_000, "why does deploy fail?", false)
                    .into_iter()
                    .skip(1),
            )
            .chain(turn(2, 1_793_847_600, "fix it", false).into_iter().skip(1))
            .collect();
        for lines in [current, older] {
            let s = Codex.parse(&lines.join("\n")).unwrap();
            let requests: Vec<_> = s
                .events
                .iter()
                .filter(|e| e.kind == EventKind::UserPrompt)
                .map(|e| (e.text.as_deref().unwrap(), e.timestamp.as_deref().unwrap()))
                .collect();
            assert_eq!(
                requests,
                [
                    ("why does deploy fail?", "2026-11-05T02:00:00.000Z"),
                    ("fix it", "2026-11-05T03:00:00.000Z"),
                ]
            );
            assert!(s.events.iter().all(|e| e.timestamp.as_deref() != Some(at)));
        }

        let native = [
            header,
            item("user", "rename it"),
            event("rename it"),
            item("assistant", "renamed"),
            line(
                serde_json::json!({"type":"event_msg","payload":{"type":"task_complete",
                "turn_id":"0199a1b2-c3d4","started_at":1_793_844_000}}),
            ),
        ];
        let s = Codex.parse(&native.join("\n")).unwrap();
        assert_eq!(s.counts().prompts, 1);
        assert!(s.events.iter().all(|e| e.timestamp.as_deref() == Some(at)));
    }

    #[test]
    fn codex_function_call_output_is_searchable_output_evidence() {
        let text = concat!(
            r#"{"type":"session_meta","payload":{"id":"s1","cwd":"/repo"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{}"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"lr: 2.000e-03"}}"#,
        );
        let s = Codex.parse(text).unwrap();
        assert_eq!(s.counts().outputs, 1);
        assert_eq!(s.events[1].kind, EventKind::ToolResult);
        assert_eq!(s.events[1].text.as_deref(), Some("lr: 2.000e-03"));

        // End-to-end guard: the parsed transcript must satisfy the new output scope,
        // not merely expose an event that no query path can reach.
        let q = crate::domain::query::Query::parse("lr in:output");
        assert!(q.allows(crate::domain::query::EventScope::Output));
        assert!(q.matches_text(s.events[1].text.as_deref().unwrap()));
    }

    #[test]
    fn render_starts_with_session_meta() {
        let s = Session {
            id: "src".into(),
            runtime: "claude-code".into(),
            cwd: None,
            events: vec![Event::text(EventKind::UserPrompt, "q", None)],
        };
        let out = Codex.render(&s, "nid", Path::new("/repo")).unwrap();
        let first: serde_json::Value = serde_json::from_str(out.lines().next().unwrap()).unwrap();
        assert_eq!(
            first["type"], "session_meta",
            "the first line must be session_meta"
        );
        assert_eq!(first["payload"]["id"], "nid");
        // Codex only accepts a session_meta whose payload carries a timestamp; the top-level
        // one is the envelope.
        assert!(
            first["payload"]["timestamp"].is_string(),
            "without payload.timestamp Codex refuses to read the line as session_meta"
        );
        assert_eq!(first["timestamp"], first["payload"]["timestamp"]);
        assert_eq!(
            first["payload"]["source"], "cli",
            "an unwritten source makes Codex file the session under the vscode entry point"
        );
        assert_eq!(
            first["payload"]["model_provider"], "openai",
            "openai is hard-coded; a non-openai backend is overridden at launch with -c"
        );
    }

    /// Every message is accompanied by an `event_msg` with the same text: Codex's interface
    /// rebuilds the visible history from event_msg alone, and response_item is only the model's
    /// context. Without the former, the resumed session opens empty.
    #[test]
    fn render_mirrors_every_message_as_a_visible_event() {
        let s = Session {
            id: "src".into(),
            runtime: "claude-code".into(),
            cwd: None,
            events: vec![
                Event::text(EventKind::UserPrompt, "question", None),
                Event::text(EventKind::AssistantReply, "answer", None),
                Event::text(EventKind::UserInterjection, "one more thing", None),
            ],
        };
        let out = Codex.render(&s, "nid", Path::new("/repo")).unwrap();
        let lines: Vec<serde_json::Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let mut seen = 0;
        for w in lines.windows(2) {
            let (item, next) = (&w[0], &w[1]);
            if item["type"] != "response_item" || item["payload"]["type"] != "message" {
                continue;
            }
            seen += 1;
            let text = &item["payload"]["content"][0]["text"];
            let expected = if item["payload"]["role"] == "user" {
                "user_message"
            } else {
                "agent_message"
            };
            assert_eq!(
                next["type"], "event_msg",
                "a message is followed by its own event_msg"
            );
            assert_eq!(next["payload"]["type"], expected);
            assert_eq!(
                &next["payload"]["message"], text,
                "both bodies are word for word equal"
            );
        }
        assert_eq!(seen, 3, "all three messages are checked");
    }

    /// When enrich supplies details, `function_call` carries the real arguments and the paired
    /// output is the real output.
    #[test]
    fn render_with_details_fills_arguments_and_output() {
        let s = Session {
            id: "s".into(),
            runtime: "claude-code".into(),
            cwd: None,
            events: vec![
                Event::text(EventKind::UserPrompt, "run it", None),
                Event {
                    kind: EventKind::ToolUse,
                    text: Some("Bash".into()),
                    timestamp: None,
                    paths: vec![],
                    tool: Some("Bash".into()),
                    line: None,
                },
            ],
        };
        let mut details = crate::adapter::ToolDetails::default();
        details.insert(
            1,
            crate::adapter::ToolDetail {
                input: Some(serde_json::json!({"command": "ls"})),
                output: Some("total 0".into()),
                error: false,
            },
        );
        let out = Codex
            .render_with(&s, "nid", Path::new("/r"), &details)
            .unwrap();
        let lines: Vec<serde_json::Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let call = lines
            .iter()
            .find(|v| v["payload"]["type"] == "function_call")
            .expect("the call is rendered");
        assert_eq!(
            call["payload"]["arguments"], "{\"command\":\"ls\"}",
            "arguments are a JSON-encoded string (the Codex convention)"
        );
        let output = lines
            .iter()
            .find(|v| v["payload"]["type"] == "function_call_output")
            .expect("the output is rendered");
        assert_eq!(output["payload"]["output"], "total 0");
        assert_eq!(output["payload"]["call_id"], call["payload"]["call_id"]);
    }

    /// A cross-runtime round trip: the prompt and reply counts are conserved.
    ///
    /// This is the core correctness guarantee of cross-runtime resume — `agit resume --as` rests
    /// on it.
    #[test]
    fn roundtrip_preserves_prompts_and_replies() {
        let text = r#"{"type":"session_meta","payload":{"id":"s","cwd":"/r"}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"question"}]}}
{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}}"#;
        let ir1 = Codex.parse(text).unwrap();
        let cc = super::super::claude_code::ClaudeCode;
        let rendered = cc.render(&ir1, "new", Path::new("/r")).unwrap();
        let ir2 = cc.parse(&rendered).unwrap();
        assert_eq!(ir1.counts().prompts, ir2.counts().prompts);
        assert_eq!(ir1.counts().replies, ir2.counts().replies);
        // The content lines up too, not only the counts.
        assert_eq!(ir1.gist(50), ir2.gist(50));
    }
    /// A text that opens at a compact boundary (a branch VIEW's resume view): replacement_history
    /// is the only carrier of the retained context and must expand into events — without that,
    /// the resumed session has not even an opening prompt. A record carrying the extra `ordinal`
    /// field is recognized just the same.
    #[test]
    fn an_opening_compacted_record_expands_its_replacement_history() {
        let text = r#"{"type":"compacted","ordinal":3350,"timestamp":"2026-08-31T00:00:00Z","payload":{"window_number":4,"first_window_id":"w1","replacement_history":[{"type":"message","role":"user","content":[{"type":"input_text","text":"open a new MR off main"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"sure, handled in the same MR"}]},{"type":"compaction"}]}}
{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"a later reply"}]}}"#;
        let s = Codex.parse(text).unwrap();
        let c = s.counts();
        assert_eq!(
            c.prompts, 1,
            "the opening prompt expands out of replacement_history"
        );
        assert_eq!(
            c.replies, 2,
            "the retained reply plus the reply after the boundary"
        );
        assert_eq!(c.compactions, 1, "the boundary itself is still there");
        assert_eq!(
            s.gist(30).as_deref(),
            Some("open a new MR off main"),
            "gist recovers the real prompt"
        );
    }

    /// A second compact boundary in the same transcript does not expand: the messages the first
    /// one expanded are already in the IR, and expanding again is a duplicate hit.
    #[test]
    fn only_the_opening_compacted_record_expands() {
        let text = r#"{"type":"compacted","payload":{"window_number":1,"replacement_history":[{"type":"message","role":"user","content":[{"type":"input_text","text":"the opening"}]}]}}
{"type":"compacted","payload":{"window_number":2,"replacement_history":[{"type":"message","role":"user","content":[{"type":"input_text","text":"the opening"}]}]}}"#;
        let s = Codex.parse(text).unwrap();
        assert_eq!(
            s.counts().prompts,
            1,
            "the second boundary does not expand again"
        );
        assert_eq!(s.counts().compactions, 2);
    }

    /// Codex's compact payload lives in the **top-level** `compacted` record, not in an event_msg
    /// subtype.
    ///
    /// This pins that the payload is read from that record: an implementation that recognizes only
    /// the `event_msg/context_compacted` notice following it (payload carries a type and no body)
    /// misses the whole mechanism and escapes every count.
    #[test]
    fn recognizes_top_level_compacted_record() {
        let text = r#"{"type":"session_meta","payload":{"id":"s1","cwd":"/r"}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"the real opening prompt"}]}}
{"type":"compacted","timestamp":"2026-07-17T18:11:00Z","payload":{"message":"","window_number":1,"window_id":"w2","previous_window_id":"w1","first_window_id":"w1","replacement_history":[{"type":"message","role":"user","content":[{"type":"input_text","text":"the real opening prompt"}]},{"type":"compaction"}]}}
{"type":"event_msg","payload":{"type":"context_compacted"}}"#;
        let s = Codex.parse(text).unwrap();
        let c = s.counts();

        assert_eq!(c.compactions, 1, "a compacted record is recognized");
        assert_eq!(c.prompts, 1, "a compact must not count as a user prompt");
        assert_eq!(
            s.gist(30).as_deref(),
            Some("the real opening prompt"),
            "gist takes the real prompt, untouched by the compact"
        );
    }

    /// Codex's compact is a **filter** (lossless), not a summary (lossy).
    ///
    /// The distinction decides whether merge can take it as input: verbatim original text can, a
    /// summary cannot.
    #[test]
    fn codex_compact_is_filtered_not_summarized() {
        let text = r#"{"type":"compacted","payload":{"window_number":3,"replacement_history":[{"type":"message","role":"user","content":[{"type":"input_text","text":"x"}]}]}}"#;
        let s = Codex.parse(text).unwrap();
        let e = &s.events[0];
        assert_eq!(e.kind, EventKind::CompactFiltered);
        assert!(
            !e.kind.is_lossy_summary(),
            "Codex's replacement_history is verbatim original text, usable by merge as is"
        );
        assert!(e.kind.is_compact());
        // The window number lands in the text, which helps diagnosis (it says how often the
        // session ran into the context limit).
        assert!(
            e.text.as_deref().unwrap_or("").contains("#3"),
            "the window number must be visible: {:?}",
            e.text
        );
    }

    /// The body of replacement_history does not enter the IR.
    ///
    /// Those messages already appeared verbatim in the transcript before this record; putting them
    /// in again multiplies duplicate hits in both counts and search (a sentence compacted 11 times
    /// would be counted 12 times).
    #[test]
    fn replacement_history_body_is_not_duplicated_into_ir() {
        let text = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"a one-of-a-kind original line"}]}}
{"type":"compacted","payload":{"window_number":1,"replacement_history":[{"type":"message","role":"user","content":[{"type":"input_text","text":"a one-of-a-kind original line"}]}]}}"#;
        let s = Codex.parse(text).unwrap();
        let hits = s
            .events
            .iter()
            .filter(|e| {
                e.text
                    .as_deref()
                    .unwrap_or("")
                    .contains("a one-of-a-kind original line")
            })
            .count();
        assert_eq!(
            hits, 1,
            "the original line appears once in the IR, never copied by a compact"
        );
        assert_eq!(s.counts().prompts, 1);
    }

    /// An unknown response_item payload type and an unknown top-level record type both enter the
    /// dropped total, never silently.
    #[test]
    fn unknown_record_types_are_counted_not_silently_dropped() {
        let text = concat!(
            r#"{"type":"session_meta","payload":{"id":"s","cwd":"/r"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"prompt"}]}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"web_search_call","status":"completed"}}"#,
            "\n",
            r#"{"type":"world_state","payload":{}}"#,
            "\n",
        );
        let s = Codex.parse(text).unwrap();
        let c = s.counts();
        assert_eq!(c.prompts, 1);
        assert_eq!(
            c.dropped, 2,
            "an unknown payload type and an unknown top-level type are both counted: {:?}",
            s.events
        );
        let others: Vec<usize> = s
            .events
            .iter()
            .filter(|e| e.kind == EventKind::Other)
            .filter_map(|e| e.line)
            .collect();
        assert_eq!(
            others,
            vec![2, 3],
            "the line number comes along, to address the source"
        );
    }

    /// `custom_tool_call` is a tool call, in the same class as `function_call`: it is evidence of
    /// what the agent did, and whether it got its output decides whether the turn has ended.
    #[test]
    fn custom_tool_calls_are_tool_use_and_pair_by_call_id() {
        let text = concat!(
            r#"{"type":"session_meta","payload":{"id":"s","cwd":"/r"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"prompt"}]}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"custom_tool_call","call_id":"c1","name":"exec_command","input":"agit commit"}}"#,
            "\n",
        );
        let s = Codex.parse(text).unwrap();
        assert_eq!(s.events[1].kind, EventKind::ToolUse);
        assert_eq!(s.events[1].tool.as_deref(), Some("exec_command"));

        let open = Codex.open_tool_calls(text);
        assert_eq!(
            open,
            vec![OpenCall {
                line: 2,
                call_id: "c1".into(),
                record: "custom_tool_call".into(),
                name: "exec_command".into(),
            }]
        );

        let closed = format!(
            "{text}{}\n",
            r#"{"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"c1","output":"ok"}}"#
        );
        assert!(Codex.open_tool_calls(&closed).is_empty());
        let s = Codex.parse(&closed).unwrap();
        assert_eq!(s.events[2].kind, EventKind::ToolResult);
    }

    /// Only `call_id` pairs; when an output's id does not match, that call stays open, and a call
    /// with no id is neither open nor closed.
    #[test]
    fn open_calls_match_strictly_by_call_id() {
        let text = concat!(
            r#"{"type":"response_item","payload":{"type":"function_call","call_id":"a","name":"shell","arguments":"{}"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{}"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"b","output":"?"}}"#,
            "\n",
        );
        let open = Codex.open_tool_calls(text);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].call_id, "a");
        assert_eq!(open[0].line, 0);
    }

    /// A call replayed across runtimes is closed: every `function_call` is followed by a
    /// `function_call_output` with the same `call_id`, or Codex refuses to resume.
    #[test]
    fn rendered_tool_calls_are_paired_with_an_output() {
        let s = Session {
            id: "x".into(),
            runtime: "claude-code".into(),
            cwd: None,
            events: vec![
                Event::text(EventKind::UserPrompt, "run it", None),
                Event {
                    kind: EventKind::ToolUse,
                    text: Some("Bash".into()),
                    timestamp: None,
                    paths: vec![],
                    tool: Some("Bash".into()),
                    line: None,
                },
                Event::text(EventKind::ToolResult, "output", None),
                Event::text(EventKind::AssistantReply, "the run finished", None),
            ],
        };
        let out = Codex.render(&s, "id", Path::new("/r")).unwrap();
        assert!(Codex.open_tool_calls(&out).is_empty(), "{out}");
        let lines: Vec<serde_json::Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let at = lines
            .iter()
            .position(|l| l["payload"]["type"] == "function_call")
            .expect("the call is rendered");
        let call = &lines[at]["payload"];
        let output = &lines[at + 1]["payload"];
        assert_eq!(output["type"], "function_call_output");
        assert_eq!(call["call_id"], output["call_id"]);
        assert_eq!(output["output"], CROSS_RUNTIME_OUTPUT_PLACEHOLDER);
        // The source-side output is not attributed to this call, and must not leak out as a user
        // message either.
        assert!(!out.contains("\"output\"\n") && !out.contains("input_text\",\"text\":\"output\""));
    }

    /// compact boundaries are emitted: a summary is the legitimate starting context of a resumed
    /// session, and a filtered boundary carries a label saying it is not conversation content (the
    /// filtering decision belongs to the session/VIEW built at commit time).
    #[test]
    fn compact_boundaries_are_rendered_as_resume_context() {
        let s = Session {
            id: "x".into(),
            runtime: "codex".into(),
            cwd: None,
            events: vec![
                Event::text(
                    EventKind::CompactSummary,
                    "the compacted context summary",
                    None,
                ),
                Event::text(
                    EventKind::CompactFiltered,
                    "context window #1, 9 messages kept",
                    None,
                ),
                Event::text(EventKind::UserPrompt, "prompt", None),
            ],
        };
        let out = Codex.render(&s, "nid", Path::new("/r")).unwrap();
        let messages: Vec<serde_json::Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .filter(|v: &serde_json::Value| v["payload"]["type"] == "message")
            .collect();
        // Summary + labelled filtered boundary + prompt.
        assert_eq!(messages.len(), 3, "three messages: {out}");
        assert!(
            out.contains("the compacted context summary"),
            "the summary must be there"
        );
        assert!(
            out.contains("(this context was compact-filtered by the source runtime: context window #1, 9 messages kept)"),
            "a filtered boundary must carry its label: {out}"
        );
        // Both kinds of compact boundary go out as user/input_text.
        for v in &messages[..2] {
            assert_eq!(v["payload"]["role"], "user");
            assert_eq!(v["payload"]["content"][0]["type"], "input_text");
        }
    }

    /// Codex stuffs a great deal of runtime injection into `role=user`; none of it is a prompt.
    ///
    /// This pins the split: in that 786MB session, out of 219 role=user messages only 16 were
    /// typed by a human. Without the split, gist picks up `<environment_context>` and prompts runs
    /// 13 times too high.
    #[test]
    fn synthetic_user_injections_are_not_prompts() {
        // The order follows a real file: the environment block sits **before** the first real
        // prompt.
        let text = r##"{"type":"session_meta","payload":{"id":"s","cwd":"/r"}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n  <cwd>/r</cwd>\n</environment_context>"}]}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions\n\n<INSTRUCTIONS>\n# Global rules\nbe nice\n</INSTRUCTIONS>"}]}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"look at this project"}]}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<codex_internal_context source=\"goal\">\nContinue working\n</codex_internal_context>"}]}}"##;
        let s = Codex.parse(text).unwrap();
        let c = s.counts();

        assert_eq!(
            c.prompts, 1,
            "only one is typed by a human: got {}",
            c.prompts
        );
        assert_eq!(
            s.gist(20).as_deref(),
            Some("look at this project"),
            "gist skips the environment block and takes the real prompt"
        );
        assert_eq!(c.dropped, 3, "the three injections are recorded as dropped");
    }

    /// `role=developer` is the runtime instructing the model, not the model speaking.
    ///
    /// This pins the allowlist: classifying by `role != "user"` renders
    /// `<permissions instructions>` (the sandbox description) as prose the agent produced. Not one
    /// of the 224 `developer` messages on this machine is a human or the model speaking.
    #[test]
    fn developer_role_is_runtime_speech_not_an_assistant_reply() {
        let text = concat!(
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"<permissions instructions>\nFilesystem sandboxing defines which files can be read"}]}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"<collaboration_mode># Collaboration Mode: Default"}]}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"this line is the model speaking"}]}}"#,
        );
        let s = Codex.parse(text).unwrap();
        let kinds: Vec<EventKind> = s.events.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            vec![
                EventKind::Other,
                EventKind::Other,
                EventKind::AssistantReply
            ],
            "only assistant is the model speaking: {kinds:?}"
        );
        let c = s.counts();
        assert_eq!(
            c.replies, 1,
            "the two injections must not count toward \"N replies\""
        );
        assert_eq!(c.dropped, 2);
        // The body stays, so the page can still mark it as a runtime injection instead of having
        // it vanish out of nowhere.
        assert!(s.events[0].text.as_deref().unwrap().contains("sandboxing"));
    }

    /// An unknown role is always `Other`, never guessed to be a reply.
    ///
    /// An allowlist and not a denylist: when Codex introduces a new role, the worst outcome is
    /// that it lands in dropped, not that it is printed as the agent's words all over again.
    #[test]
    fn an_unknown_role_is_dropped_rather_than_attributed_to_the_model() {
        let text = r#"{"type":"response_item","payload":{"type":"message","role":"orchestrator","content":[{"type":"input_text","text":"some injection that only exists later"}]}}"#;
        let s = Codex.parse(text).unwrap();
        assert_eq!(s.events[0].kind, EventKind::Other);
        assert_eq!(s.counts().replies, 0);
    }

    /// The text a human typed inside an attachment wrapper is peeled out, never erased whole.
    ///
    /// This pins the peeling: with `# Files mentioned by the user:` in the injected-prefix table,
    /// out of 76 such messages on this machine the human's own text vanished in 73 — not a prompt,
    /// not a turn boundary, not usable as a gist. That is exactly the direction injection
    /// detection must avoid.
    #[test]
    fn a_human_request_wrapped_in_an_attachment_list_is_still_a_prompt() {
        let text = concat!(
            r#"{"type":"session_meta","payload":{"id":"s","cwd":"/r"}}"#,
            "\n",
            r##"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# Files mentioned by the user:\n\n## clip.png: /tmp/clip.png\n\n## My request for Codex:\nmake me a table of these checkpoint scores\n\n<image name=[Image #1] path=\"/tmp/clip.png\">\n</image>"}]}}"##,
        );
        let s = Codex.parse(text).unwrap();
        assert_eq!(
            s.counts().prompts,
            1,
            "the text a human typed counts as one prompt"
        );
        assert_eq!(
            s.gist(14).as_deref(),
            Some("make me a tabl…"),
            "gist takes the span after the marker line, not the runtime-generated file list"
        );
    }

    /// Editor state injected by the IDE is peeled off, leaving only the human's actual question.
    ///
    /// # This pins a mislabeling bug, not just a count
    ///
    /// The header runs 291 to 2909 characters (current file, open tabs, selected lines) while the
    /// human's actual question is a few dozen. Unpeeled, one person asking two questions in a row
    /// about the same file produces two messages whose bigram Jaccard lands between 0.90 and 1.00,
    /// so `outcome.rs` reads "the same question was asked N times over" as `Failed`.
    ///
    /// Across the corpus, 218 such messages spread over 31 sessions; auditing 20 `failed` labels,
    /// three trace back to this one (oc-19 / oc-28 / oc-33 in `eval/outcomes_to_label.jsonl`),
    /// while none of those 31 sessions was actually stuck.
    #[test]
    fn ide_context_is_peeled_so_only_the_human_question_remains() {
        let one = |q: &str| {
            format!(
                concat!(
                    r#"{{"type":"session_meta","payload":{{"id":"s","cwd":"/r"}}}}"#,
                    "\n",
                    r##"{{"type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"# Context from my IDE setup:\n## Active file: src/thing.py\n## Open tabs:\n- a.py: src/a.py\n- b.py: src/b.py\n\n## My request for Codex:\n{}"}}]}}}}"##,
                ),
                q
            )
        };

        let s = Codex.parse(&one("why return None here")).unwrap();
        assert_eq!(
            s.counts().prompts,
            1,
            "the text a human typed counts as one prompt"
        );
        assert_eq!(
            s.gist(20).as_deref(),
            Some("why return None here"),
            "gist is the human's question, not the editor state"
        );

        // The key property: **two different questions must not become similar by sharing that
        // header**.
        let a = Codex.parse(&one("why return None here")).unwrap();
        let b = Codex.parse(&one("vectorize this loop for me")).unwrap();
        let ga = crate::domain::text::bigrams(a.gist(200).unwrap().as_str());
        let gb = crate::domain::text::bigrams(b.gist(200).unwrap().as_str());
        let sim = crate::domain::text::similarity(&ga, &gb);
        assert!(
            sim < 0.5,
            "with the header peeled, two different questions must not look alike: got {sim:.3}"
        );
    }

    #[test]
    fn wrapped_prompt_keeps_annotations_and_explicit_selections_but_not_ambient_context() {
        let notes = "# Response annotations:\n<response-annotations>\n[{\"text\":\"quoted </response-annotations>\",\"annotation\":\"Why?\"}]\n</response-annotations>";
        let mut records =
            vec![r#"{"type":"session_meta","payload":{"id":"s","cwd":"/r"}}"#.to_owned()];
        for (header, tail) in [
            (notes, ""),
            ("# Selected text:\n## Selection 1\nselected words", ""),
            (
                "# Selected text:\n<selected-text>{\"text\":\"fragment\"}</selected-text>",
                "",
            ),
            (notes, "Explain."),
            ("# Files mentioned by the user:", "<image>pic</image>"),
            ("# Context from my IDE setup:\n## Active file: file", ""),
        ] {
            records.push(serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":format!("{header}\n## My request:\n{tail}")}]}}).to_string());
        }
        let session = Codex.parse(&records.join("\n")).unwrap();
        assert_eq!(session.gist(80).as_deref(), Some("Why?"));
        let prompts: Vec<_> = session
            .events
            .iter()
            .filter(|e| e.kind == EventKind::UserPrompt)
            .filter_map(|e| e.text.as_deref())
            .collect();
        assert_eq!(
            prompts,
            ["Why?", "selected words", "fragment", "Why?\nExplain."]
        );
        assert_eq!(
            crate::domain::turn::groups_of(&session).len(),
            prompts.len()
        );
    }

    /// The Codex app writes the state of its in-app browser ahead of every request and marks the
    /// request with `## My request:`. Peeled, the gist is what the person asked; unpeeled, every
    /// turn of a session with the browser open is titled by the same block. A marker line inside
    /// the request is part of it: peeling at the IDE's marker because it is listed first would cut
    /// the request short, or leave nothing and drop the turn.
    #[test]
    fn the_codex_app_browser_state_is_peeled_before_the_request() {
        let text = concat!(
            r#"{"type":"session_meta","payload":{"id":"s","cwd":"/r"}}"#,
            "\n",
            r##"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"\n<in-app-browser-context source=\"ambient-ui-state\">\nThis block is automatically supplied ambient UI state, not part of the user's request.\n# In app browser:\n- The user has the in-app browser open with 1 tab.\n</in-app-browser-context>\n\n## My request:\nmake the page darker"}]}}"##,
        );
        let s = Codex.parse(text).unwrap();
        assert_eq!(s.counts().prompts, 1);
        assert_eq!(s.gist(60).as_deref(), Some("make the page darker"));
        assert_eq!(
            wrapped_human_request(
                "<in-app-browser-context>\n- one tab\n</in-app-browser-context>\n\n## My request:\nExplain this IDE template:\n## My request for Codex:"
            ),
            Some("Explain this IDE template:\n## My request for Codex:".into())
        );
    }

    /// An image dropped in with nothing typed → not a prompt.
    #[test]
    fn an_attachment_only_message_is_not_a_prompt() {
        let text = r##"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# Files mentioned by the user:\n\n## a.png: /tmp/a.png\n\n## My request for Codex:\n\n\n<image name=[Image #1] path=\"/tmp/a.png\">\n</image>"}]}}"##;
        let s = Codex.parse(text).unwrap();
        assert_eq!(s.events[0].kind, EventKind::Other);
        assert_eq!(
            s.counts().prompts,
            0,
            "recording it as a prompt makes gist display a temp-file path"
        );
    }

    /// Peeling happens only when the whole message starts with a known wrapper.
    #[test]
    fn the_request_marker_only_peels_inside_a_known_wrapper() {
        // A human quoting the sentence themselves — it must not be cut at the marker line.
        let whole = "who added this `## My request for Codex:` marker line?";
        assert!(wrapped_human_request(whole).is_none());
        // A wrapper with no marker line → falls back to the prefix table, and the message is
        // still an injection.
        assert!(
            wrapped_human_request("# Files mentioned by the user:\n\n## a.png: /tmp/a.png")
                .is_none()
        );
        assert!(is_synthetic_user_text(
            "# Files mentioned by the user:\n\n## a.png: /tmp/a.png"
        ));
    }

    /// The test is a known prefix, not "starts with <".
    #[test]
    fn user_authored_angle_bracket_text_is_still_a_prompt() {
        // A user can perfectly well paste an HTML/XML fragment. Classifying it as synthetic
        // leaves agit log unable to tell what this stretch of work was — far worse than a count
        // running high.
        assert!(is_synthetic_user_text("<environment_context>\n x"));
        assert!(is_synthetic_user_text(
            "  <codex_internal_context source=\"goal\">"
        ));
        assert!(is_synthetic_user_text(
            "# Files mentioned by the user:\nfoo"
        ));

        assert!(!is_synthetic_user_text(
            "<div>rewrite this HTML for me</div>"
        ));
        assert!(!is_synthetic_user_text(
            "<T> how is this generic parameter written"
        ));
        assert!(!is_synthetic_user_text("an ordinary prose prompt"));
        assert!(!is_synthetic_user_text(""));
    }

    /// The forms added to the table after the census of 977 `role=user` messages on this machine,
    /// and the ones **deliberately left out**.
    ///
    /// The counterexample column matters more than the positive one: it shows why a generalization
    /// like "starts with `<` / `[`" does not work — most of them are text a user pasted in.
    #[test]
    fn the_injected_list_covers_what_the_census_found() {
        for s in [
            "<recommended_plugins>\nHere is a list of plugins",
            "<turn_aborted>\nThe user interrupted the previous turn on purpose.",
            "<command-name>/effort</command-name>",
            "<local-command-stdout>Set effort level to xhigh",
            "<task-notification>\n<task-id>bqou112pz</task-id>",
            "[Request interrupted by user]",
            "[Request interrupted by user for tool use]",
            "The following is the Codex agent history added since your last review",
            "# AGENTS.md instructions for /Users/nana/Projects/x\n\n<INSTRUCTIONS>",
            // A session the Codex CLI starts carries no path; the header runs straight into a
            // newline and then the body.
            "# AGENTS.md instructions\n\n<INSTRUCTIONS>\n# Global rules\nbe nice\n</INSTRUCTIONS>",
            "<skill>\n<name>browser:control-in-app-browser</name>",
        ] {
            assert!(is_synthetic_user_text(s), "must be an injection: {s}");
        }

        for s in [
            // A human naming this file in a prompt is not an injection: what follows the header
            // is neither a path nor a newline.
            "# AGENTS.md instructions could use a rewrite, right?",
            // An injection block followed by text a human typed. Calling the whole message an
            // injection makes `Hi` disappear.
            "<ide_opened_file>The user opened the file /x in the IDE.</ide_opened_file>\n\nHi",
            // A log the user pasted, not a tag.
            "<Trial 352671793 executor_1> wrapped-autoresearch [agent/trial]",
            "[Einsia][bridge] WS send 69270c43 5:90001+::",
            // An image followed by real words.
            "[Image #1] [Image #2] show me every command that pushes onto the message queue",
            // Goes down the peeling path; the whole message must not be called an injection.
            "# Selected text:\n\n## Selection 1\nx\n\n## My request for Codex:\nmake it like this",
        ] {
            assert!(!is_synthetic_user_text(s), "must not be an injection: {s}");
        }
    }

    /// Delegated tasks open turns even when their bodies are opaque; peer updates stay inside
    /// the active turn. Treating every agent message as a prompt fragments tool executions.
    #[test]
    fn delegated_tasks_open_turns_without_peer_messages_opening_more() {
        // Captured Codex 0.166.0 record shape; account, workspace, IDs and opaque body are fixture data.
        let fixture = include_str!("../../tests/fixtures/codex-delegated-task.jsonl");
        let captured: Vec<serde_json::Value> = fixture
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let task = captured[2]["payload"].clone();
        let mut records = vec![captured[0].clone(), captured[2].clone()];
        let final_body = "review complete\r\nPayload:\nquoted body marker";
        for (kind, newline, body) in [
            ("MESSAGE", "\n", "progress"),
            ("FINAL_ANSWER", "\r\n", final_body),
            ("NEW_TASK_EXTRA", "\n", "unrecognized"),
        ] {
            records.push(serde_json::json!({"type":"response_item", "payload":{
                "type":"agent_message", "author":"/root/peer", "recipient":"/root/worker",
                "content":[{"type":"input_text", "text":format!("Message Type: {kind}{newline}Payload:{newline}{body}") }]
            }}));
        }
        records.push(serde_json::json!({"type":"event_msg", "payload":{"type":"task_complete"}}));
        let session = parse_records(records.iter().enumerate());
        assert_eq!(session.counts().prompts, 1);
        assert_eq!(session.counts().interjections, 2);
        // Routing lines may use either newline convention; the body keeps its own bytes.
        assert_eq!(session.events[1].text.as_deref(), Some("progress"));
        assert_eq!(session.events[2].text.as_deref(), Some(final_body));
        assert_eq!(crate::domain::turn::completed_count(&session), 1);
        assert_eq!(crate::domain::turn::chain_of(&session).len(), 1);
        assert_eq!(session.events[0].line, Some(1));
        assert!(
            !session.events[0]
                .text
                .as_deref()
                .unwrap()
                .contains("opaque-task-body")
        );

        assert_eq!(
            session.gist(200).as_deref(),
            Some("Delegated task: conversation_corpus")
        );
        let open = parse_records(captured[..captured.len() - 1].iter().enumerate());
        assert_eq!(crate::domain::turn::completed_count(&open), 0);
        let mut parent = captured.clone();
        parent[0]["payload"] = serde_json::json!({"id":captured[0]["payload"]["parent_thread_id"],"cwd":"/workspace","source":"cli","agent_path":"/root/conversation_corpus"});
        assert_eq!(parse_records(parent.iter().enumerate()).counts().prompts, 0);

        let fragment = parse_records([(0, &captured[2])]);
        assert_eq!(fragment.counts().prompts, 0);

        let compacted = serde_json::json!({"type":"compacted", "payload":{
            "window_number":1, "replacement_history":[task]
        }});
        let retained = parse_records([(0, &captured[0]), (1, &compacted)]);
        assert_eq!(retained.counts().prompts, 1);
    }

    /// `task_complete` is recognized as a `TurnEnd`.
    ///
    /// It does not affect the version (a version is the snapshot at commit time and needs no
    /// termination signal), but it is a signal that genuinely exists in Codex's data: render skips
    /// it, and activity counts must not treat it as a reply. Reading it wrong inflates summaries
    /// like "N replies".
    #[test]
    fn task_complete_becomes_a_turn_end_event() {
        let text = concat!(
            r#"{"type":"session_meta","payload":{"id":"AB","cwd":"/w"}}"#,
            "\n",
            r#"{"type":"response_item","timestamp":"t1","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"do something"}]}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"t2","payload":{"type":"task_complete","turn_id":"x","last_agent_message":"done"}}"#,
            "\n",
        );
        let s = Codex.parse(text).unwrap();
        assert_eq!(
            s.events
                .iter()
                .filter(|e| e.kind == EventKind::TurnEnd)
                .count(),
            1,
            "task_complete produces one TurnEnd"
        );
        // It counts toward no activity total.
        let c = s.counts();
        assert_eq!(c.prompts, 1);
        assert_eq!(c.replies, 0);
        assert_eq!(c.dropped, 0, "a TurnEnd is not a dropped event");

        // End to end: it changes neither the turn count nor that turn's hash.
        let chain = crate::domain::turn::chain_of(&s);
        assert_eq!(chain.len(), 1, "a marker does not form a turn of its own");
    }
}

#[cfg(test)]
mod bookkeeping_tests {
    use super::*;

    /// Only the pure counters are metadata. Every record kind this build reads, including a
    /// turn's context, the world state and applied settings, which can carry instruction text,
    /// is content judged through the projection; an event of a payload type this build has not
    /// seen, and a record of unknown shape, are unknown. A classification that called the
    /// context or the settings metadata would leave their text behind without the projection
    /// looking; one that called the events settlement reads unknown refuses every merge of a
    /// Codex session whose next turn has started.
    #[test]
    fn only_counters_are_metadata_and_new_events_are_unknown() {
        use crate::adapter::{Adapter as _, RecordClass};
        let codex = Codex;
        let class = |record: serde_json::Value| codex.record_class(&record);
        for record in [
            serde_json::json!({"type":"event_msg","payload":{"type":"token_count"}}),
            serde_json::json!({"type":"token_usage_record","payload":{}}),
        ] {
            assert_eq!(class(record.clone()), RecordClass::Metadata, "{record}");
        }
        for record in [
            serde_json::json!({"type":"event_msg","payload":{"type":"thread_settings_applied"}}),
            serde_json::json!({"type":"turn_context","payload":{"cwd":"/w","model":"m"}}),
            serde_json::json!({"type":"world_state","payload":{}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"task_started"}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"item_completed"}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"task_complete"}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"user_message","message":"hi"}}),
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user"}}),
            serde_json::json!({"type":"response_item","payload":{"type":"a-later-payload"}}),
        ] {
            assert_eq!(class(record.clone()), RecordClass::Content, "{record}");
        }
        for record in [
            serde_json::json!({"type":"event_msg","payload":{"type":"a_later_event"}}),
            serde_json::json!({"type":"event_msg","payload":{}}),
            serde_json::json!({"type":"a_later_record","payload":{}}),
            serde_json::json!({"unsettled":true}),
        ] {
            assert_eq!(class(record.clone()), RecordClass::Unknown, "{record}");
        }
    }
}
