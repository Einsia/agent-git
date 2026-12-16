//! Explicit native sources can be inspected without installing a runtime export or a claim.

#[cfg(feature = "cli")]
pub(crate) mod continuation;

use std::io::Read;
use std::path::{Path, PathBuf};

pub const MAX_NATIVE_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_CAPTURE_BYTES: usize = 512 * 1024 * 1024;
pub const MAX_NATIVE_RECORDS: usize = 262_144;
pub const MAX_WORKING_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_LOOKUP_ENTRIES: usize = 262_144;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub bytes: usize,
    pub records: usize,
    /// Admission covers owned read buffers, not SQLite coordination or later native validation.
    pub working_bytes: usize,
    pub lookup_entries: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: MAX_NATIVE_BYTES,
            records: MAX_NATIVE_RECORDS,
            working_bytes: MAX_WORKING_BYTES,
            lookup_entries: MAX_LOOKUP_ENTRIES,
        }
    }
}

impl Limits {
    /// Selected exports cover admitted capture prefixes; read-only callers retain their own limits.
    pub(crate) fn capture() -> Self {
        Self {
            bytes: MAX_CAPTURE_BYTES,
            working_bytes: MAX_CAPTURE_BYTES * 2,
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Lookup,
    Count,
    Read,
    Reconstruct,
    Stream,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Limit {
    Entries,
    Records,
    Bytes,
    WorkingBytes,
    RecordBytes,
    Depth,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BudgetHit {
    pub stage: Stage,
    pub limit: Limit,
    pub observed: usize,
    pub limit_value: usize,
}

impl Unavailable {
    pub(crate) fn hit(stage: Stage, limit: Limit, observed: usize, limit_value: usize) -> Self {
        Self::Limit(BudgetHit {
            stage,
            limit,
            observed,
            limit_value,
        })
    }

    #[cfg(any(feature = "secret-vault", test))]
    pub(crate) fn is_budget(&self) -> bool {
        matches!(self, Self::BudgetExceeded | Self::Limit(_))
    }
}

/// Missing or incomplete evidence never establishes an empty native history.
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, thiserror::Error, serde::Serialize, serde::Deserialize,
)]
pub enum Unavailable {
    #[error("the explicit native session was not found")]
    NotFound,
    #[error("a Trae image is unavailable; open the original image in Trae, then capture again")]
    ImageUnavailable,
    #[error("the explicit native session identifies multiple sources")]
    Ambiguous,
    #[error("this runtime has no read-only native snapshot provider")]
    Unsupported,
    #[error("the native inspection budget was exhausted")]
    BudgetExceeded,
    #[error("the native inspection reached its {0:?} limit")]
    Limit(BudgetHit),
    #[error("the native source could not be read completely")]
    Read,
    #[error("the native database schema or row is unavailable")]
    Database,
    #[error("the native source contains an incomplete record")]
    Incomplete,
    #[error("the native source changed while it was being inspected")]
    Changed,
}

pub type Result<T> = std::result::Result<T, Unavailable>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Source {
    pub runtime: &'static str,
    pub session_id: String,
    pub path: PathBuf,
    pub(crate) database: bool,
}

/// A complete byte read is not proof that its records establish native lineage.
#[derive(Debug)]
pub struct Snapshot {
    pub source: Source,
    pub bytes: Vec<u8>,
    pub records: usize,
}

/// How many bytes one inspection may stream through a digest without keeping them.
#[cfg(feature = "cli")]
pub(crate) const HASHING_ALLOWANCE: usize = 512 * 1024 * 1024;

pub(crate) struct Budget {
    remaining: usize,
    #[cfg(feature = "cli")]
    hashing: usize,
}

impl Budget {
    pub(crate) fn new(bytes: usize) -> Self {
        Self {
            remaining: bytes,
            #[cfg(feature = "cli")]
            hashing: HASHING_ALLOWANCE,
        }
    }

    #[cfg(feature = "cli")]
    pub(crate) fn reserve_hashing(&mut self, bytes: usize) -> Result<()> {
        self.hashing = self
            .hashing
            .checked_sub(bytes)
            .ok_or(Unavailable::BudgetExceeded)?;
        Ok(())
    }

    pub(crate) fn reserve(&mut self, bytes: usize) -> Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or(Unavailable::BudgetExceeded)?;
        Ok(())
    }
}

pub(crate) fn validate_id(id: &str, limits: Limits) -> Result<()> {
    if id.is_empty() || id.contains(['\0', '/', '\\']) {
        return Err(Unavailable::NotFound);
    }
    if id.len() > limits.bytes.min(limits.working_bytes) {
        return Err(Unavailable::BudgetExceeded);
    }
    Ok(())
}

/// Lookup accepts a full native identity, never a prefix or a current-session inference.
pub(crate) fn lookup_files(runtime: &'static str, id: &str, limits: Limits) -> Result<Source> {
    validate_id(id, limits)?;
    if runtime == "codex"
        && let Some(path) = super::codex_index::native_path_readonly(id, limits)?
    {
        let path = super::codex_rollout::restore(&path).map_err(|_| Unavailable::Read)?;
        return file_source(runtime, id, path);
    }
    lookup_files_without_database(runtime, id, limits)
}

/// Strict observation never opens a runtime database, whose read locks may create sidecars.
pub(crate) fn lookup_files_without_database(
    runtime: &'static str,
    id: &str,
    limits: Limits,
) -> Result<Source> {
    validate_id(id, limits)?;
    if runtime == "antigravity-cli" {
        return super::antigravity_cli::lookup_file_without_database(id, limits);
    }
    if runtime == "antigravity-ide" {
        return super::antigravity_ide::lookup_file_without_database(id, limits);
    }
    let root = super::get(runtime)
        .map_err(|_| Unavailable::Unsupported)?
        .native_files_root()
        .map_err(|_| Unavailable::Unsupported)?;
    if runtime == "pi"
        && let Some(omp) = super::pi::omp_sessions_dir()
    {
        return lookup_files_in(runtime, id, &[&root, &omp], limits);
    }
    lookup_files_at(runtime, id, &root, limits)
}

/// Resolve a Codex history pointer by the immutable rollout id carried in its filename.
///
/// The state database is deliberately not consulted: after a rollback the logical thread row can
/// point at a replacement rollout while existing children still reference the original physical
/// carrier. Archived rollouts retain their filename and remain valid history bases, and so do cold
/// rollouts Codex has compressed: those are restored to their plain name before they are returned.
pub(crate) fn lookup_codex_rollout(id: &str, limits: Limits) -> Result<Source> {
    let home = super::codex::codex_home().map_err(|_| Unavailable::Read)?;
    lookup_codex_rollout_in(&home, id, limits)
}

pub(crate) fn lookup_codex_rollout_in(home: &Path, id: &str, limits: Limits) -> Result<Source> {
    let path = codex_carrier_in(home, id, limits)?;
    let path = super::codex_rollout::restore(&path).map_err(|_| Unavailable::Read)?;
    file_source("codex", id, path)
}

/// The rollout carrier as it is on disk: plain, or compressed when the rollout is cold.
///
/// Header readers use this instead of [`lookup_codex_rollout`]: walking a lineage must not
/// decode every ancestor a page may never reach.
#[cfg(feature = "rc")]
pub(crate) fn codex_carrier(id: &str, limits: Limits) -> Result<PathBuf> {
    let home = super::codex::codex_home().map_err(|_| Unavailable::Read)?;
    codex_carrier_in(&home, id, limits)
}

pub(crate) fn codex_carrier_in(home: &Path, id: &str, limits: Limits) -> Result<PathBuf> {
    validate_id(id, limits)?;
    let mut selected = None;
    let mut visited = 0usize;
    for root in [home.join("sessions"), home.join("archived_sessions")] {
        match std::fs::symlink_metadata(&root) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            _ => return Err(Unavailable::Read),
        }
        for entry in walkdir::WalkDir::new(root) {
            if visited >= limits.lookup_entries {
                return Err(Unavailable::hit(
                    Stage::Reconstruct,
                    Limit::Entries,
                    visited + 1,
                    limits.lookup_entries,
                ));
            }
            visited += 1;
            let entry = entry.map_err(|_| Unavailable::Read)?;
            let path = entry.path();
            // While Codex compresses or restores a rollout both carriers exist briefly; they are
            // one rollout, and the plain one is current.
            if super::codex_rollout::is_carrier(path)
                && super::codex::id_from_filename(path).as_deref() == Some(id)
            {
                if selected.is_some() {
                    return Err(Unavailable::Ambiguous);
                }
                selected = Some(path.to_owned());
            }
        }
    }
    // Restoring during the walk could surface the new plain file as a second match.
    selected.ok_or(Unavailable::NotFound)
}

/// The source of `runtime`'s session `id` at `path`, for a runtime whose own lookup found the file.
pub(crate) fn source_at(runtime: &'static str, id: &str, path: PathBuf) -> Result<Source> {
    file_source(runtime, id, path)
}

fn file_source(runtime: &'static str, id: &str, path: PathBuf) -> Result<Source> {
    let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Unavailable::NotFound
        } else {
            Unavailable::Read
        }
    })?;
    if !metadata.file_type().is_file() {
        return Err(Unavailable::Read);
    }
    Ok(Source {
        runtime,
        session_id: id.to_owned(),
        path,
        database: false,
    })
}

fn lookup_files_at(runtime: &'static str, id: &str, root: &Path, limits: Limits) -> Result<Source> {
    lookup_files_in(runtime, id, &[root], limits)
}

// The entry budget and ambiguous-id check cover the whole runtime, not each store separately.
fn lookup_files_in(
    runtime: &'static str,
    id: &str,
    roots: &[&Path],
    limits: Limits,
) -> Result<Source> {
    let mut selected = None;
    let mut visited = 0;
    let mut seen = std::collections::HashSet::new();
    for &root in roots {
        // Agent directories may alias each other, but a sessions symlink must fail even
        // when it points to a store we have already searched.
        match std::fs::symlink_metadata(root) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            _ => return Err(Unavailable::Read),
        }
        if roots.len() > 1
            && !seen.insert(same_file::Handle::from_path(root).map_err(|_| Unavailable::Read)?)
        {
            continue;
        }
        find_file(runtime, id, root, limits, &mut visited, &mut selected)?;
    }
    let path = selected.ok_or(Unavailable::NotFound)?;
    // Readers of the returned source need its records, so restore a cold carrier.
    let path = if runtime == "codex" {
        super::codex_rollout::restore(&path).map_err(|_| Unavailable::Read)?
    } else {
        path
    };
    file_source(runtime, id, path)
}

fn find_file(
    runtime: &str,
    id: &str,
    root: &Path,
    limits: Limits,
    visited: &mut usize,
    selected: &mut Option<PathBuf>,
) -> Result<()> {
    let mut entries = walkdir::WalkDir::new(root);
    if runtime == "pi" {
        entries = entries.max_depth(2);
    }
    for entry in entries {
        *visited += 1;
        if *visited > limits.lookup_entries {
            return Err(Unavailable::hit(
                Stage::Lookup,
                Limit::Entries,
                *visited,
                limits.lookup_entries,
            ));
        }
        let entry = entry.map_err(|_| Unavailable::Read)?;
        let path = entry.path();
        // A cold Codex rollout is a compressed carrier; it counts while its plain name is absent.
        let carrier = if runtime == "codex" {
            super::codex_rollout::is_carrier(path)
        } else {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        };
        let matches = carrier
            && match runtime {
                "codex" => super::codex::id_from_filename(path).as_deref() == Some(id),
                "cursor" => {
                    path.file_stem().is_some_and(|stem| stem == id)
                        && path.strip_prefix(root).is_ok_and(|relative| {
                            relative
                                .components()
                                .any(|part| part.as_os_str() == "agent-transcripts")
                        })
                }
                // Pi names a session `<time>_<id>.jsonl`; the time holds no `_`.
                "pi" => entry.depth() == 2 && super::pi::named_id(path) == Some(id),
                _ => path.file_stem().is_some_and(|stem| stem == id),
            };
        if matches {
            if selected.is_some() {
                return Err(Unavailable::Ambiguous);
            }
            *selected = Some(path.to_owned());
        }
    }
    Ok(())
}

pub(crate) fn finish(source: Source, bytes: Vec<u8>, limits: Limits) -> Result<Snapshot> {
    let records = bytes.iter().filter(|byte| **byte == b'\n').count();
    if bytes.len() > limits.bytes {
        return Err(Unavailable::hit(
            Stage::Read,
            Limit::Bytes,
            bytes.len(),
            limits.bytes,
        ));
    }
    if records > limits.records {
        return Err(Unavailable::hit(
            Stage::Count,
            Limit::Records,
            records,
            limits.records,
        ));
    }
    if !bytes.is_empty() && bytes.last() != Some(&b'\n') {
        return Err(Unavailable::Incomplete);
    }
    Ok(Snapshot {
        source,
        bytes,
        records,
    })
}

pub(crate) fn read_file(source: &Source, limits: Limits) -> Result<Snapshot> {
    if source.database {
        return Err(Unavailable::Unsupported);
    }
    finish(
        source.clone(),
        read_file_bytes(&source.path, limits)?,
        limits,
    )
}

/// Byte inspection pins a regular carrier; record completeness belongs to the caller.
pub(crate) fn read_file_bytes(path: &Path, limits: Limits) -> Result<Vec<u8>> {
    read_file_bytes_until(path, limits, None)
}

pub(crate) fn read_file_bytes_until(
    path: &Path,
    limits: Limits,
    deadline: Option<std::time::Instant>,
) -> Result<Vec<u8>> {
    check_deadline(deadline)?;
    let (file, opened) = open_unchanged(path, |len| admit_bytes(Stage::Read, len, limits))?;
    let capacity = usize::try_from(opened.len()).map_err(|_| Unavailable::BudgetExceeded)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(capacity)
        .map_err(|_| Unavailable::BudgetExceeded)?;
    read_bounded_until(&file, &mut bytes, limits, deadline)?;
    finish_unchanged(&file, path, &opened, bytes.len())?;
    check_deadline(deadline)?;
    Ok(bytes)
}

pub(crate) fn check_deadline(deadline: Option<std::time::Instant>) -> Result<()> {
    if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
        return Err(Unavailable::BudgetExceeded);
    }
    Ok(())
}

/// The longest first line [`read_file_after`] keeps.
#[cfg(feature = "cli")]
pub(crate) const FIRST_LINE_LIMIT: usize = 1024 * 1024;

/// What [`read_file_after`] found past a recorded prefix.
#[cfg(feature = "cli")]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum After {
    /// Every byte past the prefix, which matched its digest and ended a line, and the prefix's
    /// first line when it fits in [`FIRST_LINE_LIMIT`] (empty when it doesn't, or there is no
    /// prefix). The first line is part of what the digest vouched for.
    Bytes { first_line: Vec<u8>, tail: Vec<u8> },
    /// The file no longer starts with that prefix: shorter, different, or cut inside a line.
    PrefixDiffers,
}

/// Reads what follows the first `start` bytes of `path` once they match `sha256`. The prefix is
/// streamed through the digest and never kept, so only the bytes after it count against
/// `limits`. A read that outlasts `expired` stops as over budget.
#[cfg(feature = "cli")]
pub(crate) fn read_file_after(
    path: &Path,
    start: u64,
    sha256: &str,
    limits: Limits,
    expired: impl Fn() -> bool,
) -> Result<After> {
    use sha2::Digest as _;
    let (file, opened) = open_unchanged(path, |_| Ok(()))?;
    let Some(after) = opened.len().checked_sub(start) else {
        return Ok(After::PrefixDiffers);
    };
    let capacity = usize::try_from(after).map_err(|_| Unavailable::BudgetExceeded)?;
    if capacity > limits.bytes || capacity > limits.working_bytes {
        return Err(Unavailable::BudgetExceeded);
    }
    let mut digest = sha2::Sha256::new();
    let mut prefix = (&file).take(start);
    let mut chunk = vec![0; 1 << 20];
    let mut read = 0u64;
    let mut last = None;
    let mut first_line = Vec::new();
    let mut first_line_done = false;
    loop {
        if expired() {
            return Err(Unavailable::BudgetExceeded);
        }
        let count = prefix.read(&mut chunk).map_err(|_| Unavailable::Read)?;
        if count == 0 {
            break;
        }
        digest.update(&chunk[..count]);
        if !first_line_done {
            match chunk[..count].iter().position(|byte| *byte == b'\n') {
                Some(end) => {
                    first_line.extend_from_slice(&chunk[..=end]);
                    first_line_done = true;
                }
                None => first_line.extend_from_slice(&chunk[..count]),
            }
            if !first_line_done && first_line.len() > FIRST_LINE_LIMIT {
                first_line = Vec::new();
                first_line_done = true;
            }
        }
        last = Some(chunk[count - 1]);
        read += count as u64;
    }
    if read != start
        || last.is_some_and(|byte| byte != b'\n')
        || hex::encode(digest.finalize()) != sha256
    {
        return Ok(After::PrefixDiffers);
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(capacity)
        .map_err(|_| Unavailable::BudgetExceeded)?;
    read_bounded_until(&file, &mut bytes, limits, None)?;
    let total = usize::try_from(start)
        .ok()
        .and_then(|start| start.checked_add(bytes.len()))
        .ok_or(Unavailable::BudgetExceeded)?;
    finish_unchanged(&file, path, &opened, total)?;
    // A first line that never ended inside the limit is not kept.
    if !first_line.ends_with(b"\n") {
        first_line.clear();
    }
    Ok(After::Bytes {
        first_line,
        tail: bytes,
    })
}

/// Opens `path` as the same regular file its name showed before the open, once `admit` accepts
/// its length.
pub(crate) fn open_unchanged(
    path: &Path,
    admit: impl FnOnce(usize) -> Result<()>,
) -> Result<(std::fs::File, std::fs::Metadata)> {
    // Windows timestamps can survive replacement; keep the initial file identity alive.
    #[cfg(windows)]
    let initial = open_attributes(path).map_err(|_| Unavailable::Read)?;
    #[cfg(windows)]
    let before = initial.metadata().map_err(|_| Unavailable::Read)?;
    #[cfg(not(windows))]
    let before = std::fs::symlink_metadata(path).map_err(|_| Unavailable::Read)?;
    if !before.file_type().is_file() {
        return Err(Unavailable::Read);
    }
    #[cfg(windows)]
    let initial_identity = file_identity(&initial)?;
    admit(usize::try_from(before.len()).map_err(|_| Unavailable::BudgetExceeded)?)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A substituted pipe must not wait before the opened-file check can reject it.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(test)]
    read_observation::notify(read_observation::Stage::BeforeOpen);
    let file = options.open(path).map_err(|_| Unavailable::Read)?;
    let opened = file.metadata().map_err(|_| Unavailable::Read)?;
    if !same_file(&before, &opened) {
        return Err(Unavailable::Changed);
    }
    #[cfg(windows)]
    if file_identity(&file)? != initial_identity {
        return Err(Unavailable::Changed);
    }
    Ok((file, opened))
}

/// Appends the rest of `file` to `bytes`, refusing to grow past `limits`.
fn read_bounded_until(
    file: &std::fs::File,
    bytes: &mut Vec<u8>,
    limits: Limits,
    deadline: Option<std::time::Instant>,
) -> Result<()> {
    let cap = limits
        .bytes
        .checked_add(1)
        .ok_or(Unavailable::BudgetExceeded)?;
    let start = bytes.len();
    let allowed = cap.min(limits.working_bytes);
    let mut reader = file.take(u64::try_from(allowed).map_err(|_| Unavailable::BudgetExceeded)?);
    let mut chunk = [0; 8192];
    loop {
        check_deadline(deadline)?;
        let read = reader.read(&mut chunk).map_err(|_| Unavailable::Read)?;
        if read == 0 {
            return Ok(());
        }
        let next = (bytes.len() - start)
            .checked_add(read)
            .ok_or(Unavailable::BudgetExceeded)?;
        admit_bytes(Stage::Read, next, limits)?;
        if bytes.len() + read > bytes.capacity() {
            bytes
                .try_reserve_exact(read)
                .map_err(|_| Unavailable::BudgetExceeded)?;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
}

/// The file read through `file` is still the one `opened` described, all `read` bytes of it.
pub(crate) fn finish_unchanged(
    file: &std::fs::File,
    path: &Path,
    opened: &std::fs::Metadata,
    read: usize,
) -> Result<()> {
    if u64::try_from(read).ok() != Some(opened.len()) {
        return Err(Unavailable::Changed);
    }
    verify_unchanged(file, path, opened)
}

pub(crate) fn verify_unchanged(
    file: &std::fs::File,
    path: &Path,
    opened: &std::fs::Metadata,
) -> Result<()> {
    #[cfg(test)]
    read_observation::notify(read_observation::Stage::BeforeVerify);
    let after = file.metadata().map_err(|_| Unavailable::Read)?;
    let current = std::fs::symlink_metadata(path).map_err(|_| Unavailable::Changed)?;
    if !same_file(opened, &after) || !same_file(opened, &current) || !is_current_file(file, path)? {
        return Err(Unavailable::Changed);
    }
    Ok(())
}

pub(crate) fn admit_bytes(stage: Stage, len: usize, limits: Limits) -> Result<()> {
    if len > limits.bytes {
        return Err(Unavailable::hit(stage, Limit::Bytes, len, limits.bytes));
    }
    if len > limits.working_bytes {
        return Err(Unavailable::hit(
            stage,
            Limit::WorkingBytes,
            len,
            limits.working_bytes,
        ));
    }
    Ok(())
}

pub(crate) fn read_parent_prefix(
    path: &Path,
    end: u64,
    limits: Limits,
    deadline: Option<std::time::Instant>,
) -> Result<Vec<u8>> {
    check_deadline(deadline)?;
    let (file, opened) = open_unchanged(path, |len| {
        if end > len as u64 {
            return Err(Unavailable::Incomplete);
        }
        admit_bytes(Stage::Reconstruct, end as usize, limits)
    })?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(end as usize)
        .map_err(|_| Unavailable::BudgetExceeded)?;
    let mut reader = (&file).take(end);
    let mut chunk = [0; 8192];
    while reader.limit() > 0 {
        check_deadline(deadline)?;
        let count = reader.read(&mut chunk).map_err(|_| Unavailable::Read)?;
        if count == 0 {
            return Err(Unavailable::Changed);
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    verify_unchanged(&file, path, &opened)?;
    Ok(bytes)
}

#[cfg(test)]
mod read_observation {
    use std::cell::RefCell;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum Stage {
        BeforeOpen,
        BeforeVerify,
    }

    type Observer = Box<dyn FnMut(Stage)>;
    thread_local! {
        static OBSERVER: RefCell<Option<Observer>> = const { RefCell::new(None) };
    }

    pub(super) fn notify(stage: Stage) {
        OBSERVER.with_borrow_mut(|observer| {
            if let Some(observer) = observer {
                observer(stage);
            }
        });
    }

    pub(super) fn during<T>(observer: impl FnMut(Stage) + 'static, run: impl FnOnce() -> T) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                OBSERVER.with_borrow_mut(|observer| *observer = None);
            }
        }
        OBSERVER.with_borrow_mut(|slot| {
            assert!(slot.is_none(), "native read observations must not nest");
            *slot = Some(Box::new(observer));
        });
        let _reset = Reset;
        run()
    }
}

#[cfg(windows)]
fn open_attributes(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };
    std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

#[cfg(windows)]
fn file_identity(file: &std::fs::File) -> Result<(u32, u32, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
    };
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0
        || information.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(Unavailable::Read);
    }
    Ok((
        information.dwVolumeSerialNumber,
        information.nFileIndexHigh,
        information.nFileIndexLow,
    ))
}

#[cfg(windows)]
fn is_current_file(file: &std::fs::File, path: &Path) -> Result<bool> {
    let current = open_attributes(path).map_err(|_| Unavailable::Changed)?;
    Ok(file_identity(file)? == file_identity(&current)?)
}

#[cfg(not(windows))]
fn is_current_file(file: &std::fs::File, path: &Path) -> Result<bool> {
    Ok(same_file(
        &file.metadata().map_err(|_| Unavailable::Read)?,
        &std::fs::symlink_metadata(path).map_err(|_| Unavailable::Changed)?,
    ))
}

fn same_file(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    let same = left.file_type().is_file()
        && right.file_type().is_file()
        && left.len() == right.len()
        && left
            .modified()
            .ok()
            .zip(right.modified().ok())
            .is_some_and(|(a, b)| a == b);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        same && left.dev() == right.dev()
            && left.ino() == right.ino()
            && left.ctime() == right.ctime()
            && left.ctime_nsec() == right.ctime_nsec()
    }
    #[cfg(not(unix))]
    {
        same && left
            .created()
            .ok()
            .zip(right.created().ok())
            .is_some_and(|(a, b)| a == b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_bytes_preserve_an_incomplete_tail_without_weakening_snapshots() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("native.jsonl");
        let bytes = b"{\"type\":\"complete\"}\n{\"type\":";
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(read_file_bytes(&path, Limits::default()).unwrap(), bytes);
        let source = Source {
            runtime: "codex",
            session_id: "native".into(),
            path: path.clone(),
            database: false,
        };
        assert_eq!(
            read_file(&source, Limits::default()).unwrap_err(),
            Unavailable::Incomplete
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn substituted_regular_carriers_are_refused_at_both_read_boundaries() {
        use read_observation::Stage;
        for stage in [Stage::BeforeOpen, Stage::BeforeVerify] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("native.jsonl");
            let moved = root.path().join("retained.jsonl");
            std::fs::write(&path, b"{}\n").unwrap();
            let replacement = path.clone();
            let retained = moved.clone();
            let result = read_observation::during(
                move |current| {
                    if current == stage {
                        std::fs::rename(&replacement, &retained).unwrap();
                        std::fs::write(&replacement, b"{}\n").unwrap();
                        let modified = std::fs::metadata(&retained).unwrap().modified().unwrap();
                        std::fs::OpenOptions::new()
                            .write(true)
                            .open(&replacement)
                            .unwrap()
                            .set_times(std::fs::FileTimes::new().set_modified(modified))
                            .unwrap();
                    }
                },
                || read_file_bytes(&path, Limits::default()),
            );
            assert_eq!(result.unwrap_err(), Unavailable::Changed);
            assert_eq!(std::fs::read(path).unwrap(), b"{}\n");
            assert_eq!(std::fs::read(moved).unwrap(), b"{}\n");
        }
    }

    #[cfg(windows)]
    #[test]
    fn matching_windows_timestamps_cannot_rebind_the_native_carrier() {
        use read_observation::Stage;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle, SetFileTime,
        };

        for stage in [Stage::BeforeOpen, Stage::BeforeVerify] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("native.jsonl");
            let moved = root.path().join("retained.jsonl");
            std::fs::write(&path, b"{}\n").unwrap();
            let replacement = path.clone();
            let retained = moved.clone();
            let result = read_observation::during(
                move |current| {
                    if current == stage {
                        std::fs::rename(&replacement, &retained).unwrap();
                        std::fs::write(&replacement, b"{}\n").unwrap();
                        let original = std::fs::File::open(&retained).unwrap();
                        let substitute = std::fs::OpenOptions::new()
                            .write(true)
                            .open(&replacement)
                            .unwrap();
                        let mut information = BY_HANDLE_FILE_INFORMATION::default();
                        assert_ne!(
                            unsafe {
                                GetFileInformationByHandle(
                                    original.as_raw_handle(),
                                    &mut information,
                                )
                            },
                            0
                        );
                        assert_ne!(
                            unsafe {
                                SetFileTime(
                                    substitute.as_raw_handle(),
                                    &information.ftCreationTime,
                                    std::ptr::null(),
                                    &information.ftLastWriteTime,
                                )
                            },
                            0
                        );
                        drop(substitute);
                        let substitute = std::fs::File::open(&replacement).unwrap();
                        assert!(same_file(
                            &original.metadata().unwrap(),
                            &substitute.metadata().unwrap()
                        ));
                        assert_ne!(
                            file_identity(&original).unwrap(),
                            file_identity(&substitute).unwrap()
                        );
                    }
                },
                || read_file_bytes(&path, Limits::default()),
            );
            assert_eq!(result.unwrap_err(), Unavailable::Changed);
            assert_eq!(std::fs::read(path).unwrap(), b"{}\n");
            assert_eq!(std::fs::read(moved).unwrap(), b"{}\n");
        }
    }

    #[cfg(unix)]
    #[test]
    fn substituted_symlinks_are_refused_before_open_and_after_read() {
        use read_observation::Stage;
        for stage in [Stage::BeforeOpen, Stage::BeforeVerify] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("native.jsonl");
            let target = root.path().join("foreign.jsonl");
            std::fs::write(&path, b"{}\n").unwrap();
            std::fs::write(&target, b"{}\n").unwrap();
            let replacement = path.clone();
            let foreign = target.clone();
            let result = read_observation::during(
                move |current| {
                    if current == stage {
                        std::fs::remove_file(&replacement).unwrap();
                        std::os::unix::fs::symlink(&foreign, &replacement).unwrap();
                    }
                },
                || read_file_bytes(&path, Limits::default()),
            );
            assert!(matches!(
                result,
                Err(Unavailable::Read | Unavailable::Changed)
            ));
            assert!(
                std::fs::symlink_metadata(path)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read(target).unwrap(), b"{}\n");
        }
    }

    #[cfg(unix)]
    #[test]
    fn substituted_fifo_cannot_block_before_the_carrier_check() {
        use std::os::unix::ffi::OsStrExt;
        const CHILD: &str = "AGIT_TEST_NATIVE_FIFO_CHILD";
        if let Some(path) = std::env::var_os(CHILD) {
            let path = std::path::PathBuf::from(path);
            let replacement = path.clone();
            let result = read_observation::during(
                move |stage| {
                    if stage == read_observation::Stage::BeforeOpen {
                        std::fs::remove_file(&replacement).unwrap();
                        let name =
                            std::ffi::CString::new(replacement.as_os_str().as_bytes()).unwrap();
                        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
                    }
                },
                || read_file_bytes(&path, Limits::default()),
            );
            assert_eq!(result.unwrap_err(), Unavailable::Changed);
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("native.jsonl");
        std::fs::write(&path, b"{}\n").unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "adapter::native_snapshot::tests::substituted_fifo_cannot_block_before_the_carrier_check", "--nocapture"])
            .env(CHILD, &path).spawn().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "FIFO carrier refusal child failed");
                break;
            }
            if std::time::Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("FIFO substitution blocked native carrier inspection");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        use std::os::unix::fs::FileTypeExt;
        assert!(
            std::fs::symlink_metadata(path)
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }

    #[test]
    fn selected_files_are_bounded_complete_and_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("native.jsonl");
        let original = b"{\"type\":\"unknown\",\"payload\":\"kept\"}\n";
        std::fs::write(&path, original).unwrap();
        let source =
            lookup_files_at("claude-code", "native", root.path(), Limits::default()).unwrap();
        let exact = Limits {
            bytes: original.len(),
            ..Limits::default()
        };
        let snapshot = read_file(&source, exact).unwrap();
        assert_eq!(
            read_file_bytes_until(&path, exact, Some(std::time::Instant::now())).unwrap_err(),
            Unavailable::BudgetExceeded
        );
        assert_eq!(snapshot.bytes, original);
        assert_eq!(snapshot.records, 1);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        for limits in [
            Limits {
                bytes: original.len() - 1,
                ..exact
            },
            Limits {
                records: 0,
                ..exact
            },
            Limits {
                working_bytes: original.len() - 1,
                ..exact
            },
        ] {
            assert!(read_file(&source, limits).unwrap_err().is_budget());
        }
        std::fs::write(&path, b"{\"type\":\"pending\"}").unwrap();
        assert_eq!(
            read_file(&source, Limits::default()).unwrap_err(),
            Unavailable::Incomplete
        );
        std::fs::write(&path, b"{\"type\":\"a\",\"type\":\"b\"}\n").unwrap();
        assert_eq!(
            read_file(&source, Limits::default()).unwrap().bytes,
            b"{\"type\":\"a\",\"type\":\"b\"}\n"
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_replaced_path_does_not_identify_the_opened_native_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("native.jsonl");
        std::fs::write(&path, b"{}\n").unwrap();
        let held = std::fs::File::open(&path).unwrap();
        assert!(is_current_file(&held, &path).unwrap());
        std::fs::rename(&path, directory.path().join("retained.jsonl")).unwrap();
        std::fs::write(&path, b"{}\n").unwrap();
        assert!(!is_current_file(&held, &path).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_another_native_file_is_not_a_regular_snapshot_source() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("other.jsonl");
        let selected = directory.path().join("selected.jsonl");
        std::fs::write(&target, b"{}\n").unwrap();
        std::os::unix::fs::symlink(&target, &selected).unwrap();
        let source = Source {
            runtime: "claude-code",
            session_id: "selected".into(),
            path: selected,
            database: false,
        };
        assert_eq!(
            read_file(&source, Limits::default()).unwrap_err(),
            Unavailable::Read
        );
        assert_eq!(std::fs::read(target).unwrap(), b"{}\n");
    }

    #[test]
    fn lookup_does_not_read_transcripts_or_choose_duplicate_identities() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("first")).unwrap();
        let path = root.path().join("first/native.jsonl");
        std::fs::write(&path, b"invalid transcript").unwrap();
        assert_eq!(
            lookup_files_at("claude-code", "native", root.path(), Limits::default())
                .unwrap()
                .path,
            path
        );
        assert_eq!(
            lookup_files_at("claude-code", "nativ", root.path(), Limits::default()).unwrap_err(),
            Unavailable::NotFound
        );
        assert_eq!(
            lookup_files_at(
                "claude-code",
                "native",
                root.path(),
                Limits {
                    lookup_entries: 1,
                    ..Limits::default()
                }
            )
            .unwrap_err(),
            Unavailable::hit(Stage::Lookup, Limit::Entries, 2, 1)
        );
        std::fs::create_dir(root.path().join("second")).unwrap();
        std::fs::write(root.path().join("second/native.jsonl"), b"different").unwrap();
        assert_eq!(
            lookup_files_at("claude-code", "native", root.path(), Limits::default()).unwrap_err(),
            Unavailable::Ambiguous
        );
        assert_eq!(std::fs::read(path).unwrap(), b"invalid transcript");
    }

    /// A Pi session is found by the id after the time in its file name, `<time>_<id>.jsonl`, as
    /// `agit import --from pi <id>` asks for it. A lookup that compared the whole file name with
    /// the id never finds one, and an explicit import of a Pi conversation fails as not found.
    #[test]
    fn a_pi_session_is_found_by_the_id_after_its_time() {
        let root = tempfile::tempdir().unwrap();
        let id = "01a1e173-e5ad-708a-8b59-54fe90ac5adb";
        std::fs::create_dir(root.path().join("--work--")).unwrap();
        let path = root
            .path()
            .join(format!("--work--/2026-11-15T07-00-00-000Z_{id}.jsonl"));
        std::fs::write(&path, b"{}\n").unwrap();
        assert_eq!(
            lookup_files_at("pi", id, root.path(), Limits::default())
                .unwrap()
                .path,
            path
        );
        assert_eq!(
            lookup_files_at("pi", &id[..8], root.path(), Limits::default()).unwrap_err(),
            Unavailable::NotFound
        );
        let omp = tempfile::tempdir().unwrap();
        let dir = omp.path().join("project");
        std::fs::create_dir(&dir).unwrap();
        let other = dir.join(path.file_name().unwrap());
        std::fs::copy(&path, &other).unwrap();
        let lookup = || lookup_files_in("pi", id, &[root.path(), omp.path()], Limits::default());
        assert_eq!(lookup().unwrap_err(), Unavailable::Ambiguous);
        let one_store = Limits {
            lookup_entries: 3,
            ..Limits::default()
        };
        let bounded = |second: &Path| lookup_files_in("pi", id, &[root.path(), second], one_store);
        assert_eq!(bounded(root.path()).unwrap().path, path);
        assert_eq!(
            bounded(omp.path()).unwrap_err(),
            Unavailable::hit(Stage::Lookup, Limit::Entries, 4, 3)
        );
        #[cfg(unix)]
        {
            let link = omp.path().join("sessions");
            std::os::unix::fs::symlink(root.path(), &link).unwrap();
            assert_eq!(bounded(&link).unwrap_err(), Unavailable::Read);
        }
        std::fs::remove_file(path).unwrap();
        assert_eq!(lookup().unwrap().path, other);
    }
}
