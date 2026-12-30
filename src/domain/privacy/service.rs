//! Business callers receive content even when the isolated privacy worker is unavailable.

use super::projector::{MAX_UNIT_BYTES, Mode, Outcome, ProtocolCause, Reason, ReplyShape, Status};
use super::worker::{self, Request};
use anyhow::{Context, ensure};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const LIVE_BUDGET: Duration = Duration::from_millis(750);
const DURABLE_BASE: Duration = Duration::from_secs(5);
const DURABLE_PER_MIB: Duration = Duration::from_secs(1);
const DURABLE_CAP: Duration = Duration::from_secs(60);
/// A viewer's text waits a moment for the worker, so one caller ahead of it does not withhold it.
const LIVE_LOCK_WAIT: Duration = Duration::from_millis(250);
/// How long a new worker may take to load a repository's dictionary and policy. It is spent
/// before, and apart from, any caller's budget.
const STARTUP_DEADLINE: Duration = Duration::from_secs(10);
const RETRY_DELAY: Duration = Duration::from_secs(10);
const BATCH_BYTES: usize = 128 * 1024;

/// How long a caller lets the worker take, from the moment the worker is ready.
#[derive(Clone, Copy)]
pub(crate) enum Budget {
    /// Remote-control text a viewer is waiting for.
    Live,
    /// Saving, importing, pushing, memory and share or export: seconds, more for more bytes.
    Durable,
    /// Durable metadata must pass protection before a new session can persist its claim.
    Metadata,
    ImportRecord,
}

impl Budget {
    /// How long a caller waits for another caller in this process to finish with the worker.
    /// Durable callers do not wait here: each has its own retry.
    fn lock_wait(self) -> Duration {
        match self {
            Self::Live => LIVE_LOCK_WAIT,
            Self::Durable | Self::Metadata | Self::ImportRecord => Duration::ZERO,
        }
    }

    fn for_input(self, bytes: usize) -> Duration {
        match self {
            Self::Live => LIVE_BUDGET,
            Self::ImportRecord => Duration::MAX,
            Self::Durable | Self::Metadata => {
                let mib = u32::try_from(bytes.div_ceil(1024 * 1024)).unwrap_or(u32::MAX);
                DURABLE_BASE
                    .saturating_add(DURABLE_PER_MIB.saturating_mul(mib))
                    .min(DURABLE_CAP)
            }
        }
    }
}

/// Why one request to the worker produced no reply for its caller.
#[derive(Debug, thiserror::Error)]
enum Failure {
    /// An earlier request is still in flight.
    #[error("privacy worker is busy")]
    Busy,
    /// The caller's deadline passed; the worker keeps the request and its late reply is discarded.
    #[error("privacy worker deadline expired")]
    Deadline,
    /// The reply was missing or malformed; the worker cannot be trusted with another request.
    #[error("privacy worker failed: {0:#}")]
    Protocol(anyhow::Error),
}

/// A worker reply that could not be read, known by its size and shape alone.
#[derive(Debug, thiserror::Error)]
#[error("the privacy worker's reply could not be read")]
struct Unreadable(ProtocolCause);

impl Unreadable {
    fn reply(bytes: usize, shape: ReplyShape) -> Self {
        Self(ProtocolCause::UnreadableReply { bytes, shape })
    }
}

/// Which way a [`Failure::Protocol`] ended: a reply that parsed but did not match is
/// [`ReplyShape::Inconsistent`].
fn protocol_cause(error: &anyhow::Error) -> ProtocolCause {
    error
        .downcast_ref::<Unreadable>()
        .map(|unreadable| unreadable.0)
        .unwrap_or(ProtocolCause::UnreadableReply {
            bytes: 0,
            shape: ReplyShape::Inconsistent,
        })
}

struct Process {
    child: Child,
    #[cfg(windows)]
    job: Option<crate::rc::windows_job::Job>,
    send: mpsc::SyncSender<Zeroizing<Vec<u8>>>,
    receive: mpsc::Receiver<crate::Result<worker::Response>>,
    io: Option<std::thread::JoinHandle<()>>,
    next_id: u64,
    /// The repository the worker last loaded its dictionary and policy for.
    prepared: Option<Option<std::path::PathBuf>>,
}

/// The executable that hosts the worker: this one. A debug build lets a test that runs privacy
/// code inside its own test binary, which cannot host the worker, name the agit executable
/// instead; a release build ignores the variable.
fn worker_executable() -> std::io::Result<std::path::PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("AGIT_TEST_PRIVACY_WORKER") {
        return Ok(path.into());
    }
    crate::infra::own_image::own_image()
}

impl Process {
    fn start() -> crate::Result<Self> {
        let mut command = Command::new(worker_executable()?);
        command.arg(worker::WORKER).env(
            crate::infra::own_image::PARENT_BUILD,
            crate::infra::own_image::BUILD,
        );
        Self::spawn(command)
    }

    fn spawn(mut command: Command) -> crate::Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        let job = {
            let job = crate::rc::windows_job::Job::new()?;
            job.limit_memory(1024 * 1024 * 1024)?;
            crate::rc::windows_job::Job::configure_std(&mut command);
            job
        };
        let mut child = command.spawn()?;
        #[cfg(windows)]
        if let Err(error) = job.attach_std(&child) {
            let _ = child.kill();
            let _ = job.terminate_and_close();
            return Err(error.into());
        }
        let mut input = child.stdin.take().context("privacy input is unavailable")?;
        let mut output = child
            .stdout
            .take()
            .context("privacy output is unavailable")?;
        let (send, requests) = mpsc::sync_channel::<Zeroizing<Vec<u8>>>(1);
        let (responses, receive) = mpsc::sync_channel(1);
        let io = std::thread::Builder::new()
            .name("privacy-io".into())
            .spawn(move || {
                #[cfg(unix)]
                unsafe {
                    let mut blocked = std::mem::zeroed();
                    libc::sigemptyset(&mut blocked);
                    libc::sigaddset(&mut blocked, libc::SIGPIPE);
                    libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, std::ptr::null_mut());
                }
                while let Ok(bytes) = requests.recv() {
                    let result = (|| -> crate::Result<worker::Response> {
                        worker::write_frame(&mut input, &bytes)?;
                        let reply = worker::read_frame(&mut output)
                            .context(Unreadable::reply(0, ReplyShape::Missing))?;
                        let response: worker::Response =
                            serde_json::from_slice(&reply).map_err(|error| {
                                Unreadable::reply(reply.len(), ReplyShape::of(&reply, &error))
                            })?;
                        if response.outcome.content.len() > MAX_UNIT_BYTES + 1024 * 1024 {
                            return Err(
                                Unreadable::reply(reply.len(), ReplyShape::OverBudget).into()
                            );
                        }
                        Ok(response)
                    })();
                    let failed = result.is_err();
                    if responses.send(result).is_err() || failed {
                        break;
                    }
                }
                drop(input);
                let _ = std::io::copy(&mut output, &mut std::io::sink());
            });
        let io = match io {
            Ok(io) => io,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                #[cfg(windows)]
                let _ = job.terminate_and_close();
                return Err(error.into());
            }
        };
        Ok(Self {
            child,
            #[cfg(windows)]
            job: Some(job),
            send,
            receive,
            io: Some(io),
            next_id: 0,
            prepared: None,
        })
    }

    fn request(
        &mut self,
        repo: Option<&Path>,
        context: &str,
        text: &str,
        mode: Mode,
        remaining: Duration,
    ) -> Result<Outcome, Failure> {
        self.request_with_policy(repo, context, text, mode, remaining, false)
    }

    fn request_with_policy(
        &mut self,
        repo: Option<&Path>,
        context: &str,
        text: &str,
        mode: Mode,
        remaining: Duration,
        retry_journal: bool,
    ) -> Result<Outcome, Failure> {
        // A reply that arrived after its caller stopped waiting belongs to no one now.
        while let Ok(stale) = self.receive.try_recv() {
            if let Err(error) = stale {
                return Err(Failure::Protocol(error));
            }
        }
        self.next_id += 1;
        let id = self.next_id;
        let request = Request {
            id,
            retry_journal,
            deadline_ms: u64::try_from(remaining.as_millis())
                .unwrap_or(worker::NO_REQUEST_DEADLINE),
            repo: repo.map(Path::to_owned),
            mode,
            text: text.to_owned(),
            context: context.to_owned(),
        };
        let bytes =
            Zeroizing::new(serde_json::to_vec(&request).map_err(|e| Failure::Protocol(e.into()))?);
        self.send.try_send(bytes).map_err(|error| match error {
            mpsc::TrySendError::Full(_) => Failure::Busy,
            mpsc::TrySendError::Disconnected(_) => {
                Failure::Protocol(Unreadable::reply(0, ReplyShape::Missing).into())
            }
        })?;
        let started = Instant::now();
        loop {
            let response = if remaining == Duration::MAX {
                self.receive
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
            } else {
                self.receive
                    .recv_timeout(remaining.saturating_sub(started.elapsed()))
            };
            match response {
                Ok(Ok(response)) if response.id == id => return Ok(response.outcome),
                Ok(Ok(_)) => continue,
                Ok(Err(error)) => return Err(Failure::Protocol(error)),
                Err(mpsc::RecvTimeoutError::Timeout) => return Err(Failure::Deadline),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(Failure::Protocol(
                        Unreadable::reply(0, ReplyShape::Missing).into(),
                    ));
                }
            }
        }
    }

    fn terminate(&mut self) {
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            let _ = job.terminate_and_close();
        }
        // A reaped worker's id may already name another process group.
        #[cfg(unix)]
        if matches!(self.child.try_wait(), Ok(None)) {
            unsafe {
                libc::killpg(self.child.id() as i32, libc::SIGKILL);
            }
        }
        let _ = self.child.kill();
        let (closed, receiver) = mpsc::sync_channel(0);
        drop(receiver);
        self.send = closed;
    }

    /// Ends the worker's input and waits for it to exit, which closes its journal. An idle worker
    /// exits as soon as its input ends. One still working on a request whose caller gave up gets
    /// the least time the watchdog gives any request and is then killed: nobody reads that
    /// result, and SQLite recovers whatever the kill interrupts.
    fn close(&mut self) {
        let until = Instant::now() + worker::WATCHDOG_FLOOR;
        let (closed, receiver) = mpsc::sync_channel(0);
        drop(receiver);
        self.send = closed;
        // The io thread's replies end once the worker's output does, when the worker exits.
        loop {
            match self
                .receive
                .recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.terminate();
                    break;
                }
            }
        }
        let _ = self.child.wait();
    }

    fn reaped(&mut self) -> bool {
        let process_done = matches!(self.child.try_wait(), Ok(Some(_)));
        let io_done = self.io.as_ref().is_none_or(|io| io.is_finished());
        if io_done && let Some(io) = self.io.take() {
            let _ = io.join();
        }
        process_done && io_done
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[derive(Default)]
struct State {
    process: Option<Process>,
    failed_until: Option<Instant>,
}

/// The worker state, once no other caller in this process holds it, or `None` after `wait`.
fn lock_within(wait: Duration) -> Option<std::sync::MutexGuard<'static, State>> {
    let until = Instant::now() + wait;
    loop {
        match shared().try_lock() {
            Ok(state) => return Some(state),
            // A caller panicked while it held the worker, maybe with a request in flight: the
            // worker is not trusted with another one, and the next caller starts a new one.
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                let mut state = poisoned.into_inner();
                shared().clear_poison();
                if let Some(process) = &mut state.process {
                    process.terminate();
                }
                state.failed_until = Some(Instant::now());
                return Some(state);
            }
            Err(std::sync::TryLockError::WouldBlock) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(std::sync::TryLockError::WouldBlock) => return None,
        }
    }
}

fn shared() -> &'static Mutex<State> {
    static STATE: Mutex<State> = Mutex::new(State {
        process: None,
        failed_until: None,
    });
    &STATE
}

/// Explicit publication needs one frozen dictionary and complete results, not foreground fallback.
pub(crate) struct PublicationHydrator {
    process: Process,
    repo: std::path::PathBuf,
    started: Instant,
    retain_private: bool,
}

impl PublicationHydrator {
    pub fn new(
        repo: &Path,
        preserve_protocol_ids: bool,
        retain_private: bool,
    ) -> crate::Result<Self> {
        let mut session = Self {
            process: Process::start()?,
            repo: repo.to_owned(),
            started: Instant::now(),
            retain_private,
        };
        let frozen = session.control_request(
            if preserve_protocol_ids {
                "true"
            } else {
                "false"
            },
            Mode::FreezeHydration,
        )?;
        ensure!(
            frozen.content == "true",
            "publication dictionary could not be frozen"
        );
        Ok(session)
    }

    fn request_raw(&mut self, text: &str, mode: Mode) -> crate::Result<Outcome> {
        let remaining = Duration::from_secs(120)
            .saturating_sub(self.started.elapsed())
            .min(Duration::from_secs(25));
        ensure!(
            !remaining.is_zero(),
            "publication hydration timed out; retry before publishing"
        );
        self.process
            .request(Some(&self.repo), "", text, mode, remaining)
            .map_err(anyhow::Error::new)
            .context("publication hydration failed; restore the source dictionary or retry before publishing")
    }

    fn control_request(&mut self, text: &str, mode: Mode) -> crate::Result<Outcome> {
        let outcome = self.request_raw(text, mode)?;
        ensure!(
            outcome.status == Status::Complete && outcome.unresolved == 0,
            "publication hydration is incomplete; restore the source dictionary or unlock the original publication"
        );
        Ok(outcome)
    }

    fn ensure_hydrated(&self, outcome: &Outcome, large_event: bool) -> crate::Result<()> {
        if outcome.status == Status::Complete && outcome.unresolved == 0 {
            return Ok(());
        }
        // Plain delivery publishes only projected output and never seals a private original
        // envelope, so placeholders never held by this device's complete dictionary stay literal.
        if !self.retain_private
            && outcome.status == Status::Partial
            && outcome.reason == Some(Reason::UnheldPlaceholders)
        {
            return Ok(());
        }
        if outcome.reason == Some(Reason::UnheldPlaceholders) {
            anyhow::bail!(
                "publication hydration is incomplete ({}); snapshot contains placeholders not held by this device's dictionary (quoted foreign placeholders or unsynced records); restore the source dictionary or unlock the original publication",
                reason_name(outcome.reason)
            );
        }
        if large_event {
            anyhow::bail!(
                "publication hydration is incomplete ({}); restore the source dictionary or review the input limits",
                reason_name(outcome.reason)
            );
        }
        if outcome.reason.is_some() {
            anyhow::bail!(
                "publication hydration is incomplete ({}); restore the source dictionary or unlock the original publication",
                reason_name(outcome.reason)
            );
        }
        anyhow::bail!(
            "publication hydration is incomplete; restore the source dictionary or unlock the original publication"
        );
    }

    pub fn jsonl(&mut self, text: &str) -> crate::Result<Zeroizing<String>> {
        let mut output = Zeroizing::new(String::new());
        let operation = uuid::Uuid::new_v4().to_string();
        let mut cursor = 0;
        while cursor < text.len() {
            let mut end = cursor;
            for line in text[cursor..].split_inclusive('\n') {
                if end > cursor && end + line.len() - cursor > BATCH_BYTES {
                    break;
                }
                end += line.len();
                if end - cursor >= BATCH_BYTES {
                    break;
                }
            }
            let outcome = if end - cursor > MAX_UNIT_BYTES {
                let started = self.started;
                let remaining = || {
                    Duration::from_secs(120)
                        .saturating_sub(started.elapsed())
                        .min(Duration::from_secs(25))
                };
                let outcome = hydrate_event(
                    &mut self.process,
                    Some(&self.repo),
                    &operation,
                    &text[cursor..end],
                    Mode::HydrateFrozenJsonl,
                    (if self.retain_private {
                        crate::domain::privacy_envelope::MAX_PRIVATE_BYTES
                    } else {
                        crate::domain::storage::MAX_MATERIALIZED_BYTES
                    })
                    .saturating_sub(output.len()),
                    &remaining,
                )
                .map_err(anyhow::Error::new)?;
                self.ensure_hydrated(&outcome, true)?;
                outcome
            } else {
                let outcome = self.request_raw(&text[cursor..end], Mode::HydrateFrozenJsonl)?;
                self.ensure_hydrated(&outcome, false)?;
                outcome
            };
            validate(&text[cursor..end], &outcome, Mode::HydrateJsonl)?;
            let size = output
                .len()
                .checked_add(outcome.content.len())
                .context("publication hydration size overflow")?;
            if self.retain_private {
                crate::domain::privacy_layer::PrivateLayer::check_session_size(size, 0)?;
            } else {
                ensure!(
                    size <= crate::domain::storage::MAX_MATERIALIZED_BYTES,
                    "publication hydration exceeds input budget"
                );
            }
            output.push_str(&outcome.content);
            cursor = end;
        }
        Ok(output)
    }

    pub fn metadata(&mut self, metadata: &mut crate::domain::meta::Meta) -> crate::Result<()> {
        let fields = observation_fields(metadata);
        let input = Zeroizing::new(serde_json::to_string(&fields)?);
        let hydrated = self.jsonl(&input)?;
        let values: Vec<String> = serde_json::from_str(&hydrated)?;
        ensure!(
            fields.len() == values.len(),
            "publication hydration changed metadata fields"
        );
        for (field, value) in fields.into_iter().zip(values) {
            *field = value;
        }
        Ok(())
    }

    pub fn used_values(&mut self) -> crate::Result<std::collections::BTreeSet<String>> {
        let values = Zeroizing::new(self.control_request("", Mode::HydrationValues)?.content);
        Ok(serde_json::from_str(&values)?)
    }
}

impl Drop for PublicationHydrator {
    fn drop(&mut self) {
        self.process.terminate();
        let _ = self.process.child.wait();
    }
}

pub(crate) fn project_delivery(repo: &Path, text: &str) -> crate::Result<()> {
    let mut process = Process::start()?;
    let result = process.request(
        Some(repo),
        "",
        text,
        Mode::ProjectDelivery,
        Duration::from_secs(600),
    );
    process.terminate();
    let _ = process.child.wait();
    let outcome = result
        .map_err(anyhow::Error::new)
        .context("delivery projection worker failed")?;
    ensure!(
        outcome.status == Status::Complete && outcome.content == "true",
        "delivery projection worker did not finish"
    );
    Ok(())
}

/// Whether `outcome` passed protection in full, so that its content may be committed or
/// published. A unit-test binary is not the agit executable and cannot host the worker, so there
/// an unprocessed outcome also counts and unit tests keep exercising their own logic; the
/// integration tests drive the real worker, where only a complete outcome counts.
pub fn passed(outcome: &Outcome) -> bool {
    (outcome.status == Status::Complete && outcome.unprocessed == 0)
        || (cfg!(test) && outcome.status == Status::Skipped)
}

/// The leading part of `outcome.content` that the worker processed, and how many input bytes it
/// stands for. The rest of the content, if any, is the input unchanged and must not be committed
/// or published. As in [`passed`], a unit-test binary counts an unprocessed outcome as processed.
pub fn processed<'a>(outcome: &'a Outcome, input: &str) -> (&'a str, usize) {
    if cfg!(test) && outcome.status == Status::Skipped {
        return (&outcome.content, input.len());
    }
    let unprocessed = if outcome.status == Status::Skipped {
        input.len()
    } else {
        outcome.unprocessed.min(input.len())
    };
    let content = outcome.content.len().saturating_sub(unprocessed);
    (&outcome.content[..content], input.len() - unprocessed)
}

/// Content the privacy worker did not protect in full is not committed.
#[derive(Debug)]
pub struct Pending {
    pub reason: Option<Reason>,
}

impl Pending {
    pub fn of(outcome: &Outcome) -> Self {
        Self {
            reason: outcome.reason,
        }
    }
}

impl std::fmt::Display for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.reason == Some(Reason::UnsupportedScalar) {
            return write!(
                f,
                "privacy check refused: a numeric or boolean data value matches a blocked literal; use a string value or review the privacy rule before trying again; nothing was committed"
            );
        }
        if self.reason == Some(Reason::Oversize) {
            return write!(
                f,
                "privacy check refused: a record exceeds the supported size; reduce the record before trying again; nothing was committed"
            );
        }
        if self.reason == Some(Reason::SourceIncomplete) {
            return write!(
                f,
                "privacy check pending (source_incomplete); nothing was committed; {}",
                super::pending::SOURCE_INCOMPLETE_STEP
            );
        }
        if self.reason == Some(Reason::StoreAccess) {
            return write!(
                f,
                "privacy check pending (store_access); nothing was committed; {}",
                super::pending::STORE_ACCESS_STEP
            );
        }
        write!(
            f,
            "privacy check pending ({}); nothing was committed, and the next attempt tries again",
            reason_name(self.reason)
        )
    }
}

impl std::error::Error for Pending {}

/// `text` protected for a commit, or [`Pending`] while it has not passed protection in full.
pub fn protect_for_commit(repo: Option<&Path>, text: &str, mode: Mode) -> Result<String, Pending> {
    checked_content(transform(repo, text, mode))
}

fn checked_content(outcome: Outcome) -> Result<String, Pending> {
    if !passed(&outcome) {
        return Err(Pending::of(&outcome));
    }
    Ok(outcome.content)
}

/// The name a reason is reported and counted under.
pub fn reason_name(reason: Option<Reason>) -> &'static str {
    match reason {
        Some(Reason::Deadline) => "deadline",
        Some(Reason::LockBusy) => "lock_busy",
        Some(Reason::Backoff) => "backoff",
        Some(Reason::SpawnFailed) => "spawn_failed",
        Some(Reason::ProtocolError) => "protocol_error",
        Some(Reason::Oversize) => "oversize",
        Some(Reason::StoreBusy) => "store_busy",
        Some(Reason::StoreAccess) => "store_access",
        Some(Reason::SourceIncomplete) => "source_incomplete",
        Some(Reason::FindingsCap) => "findings_cap",
        Some(Reason::DeviceRules) => "device_rules",
        Some(Reason::LegacyRules) => "legacy_rules",
        Some(Reason::UnsupportedScalar) => "unsupported_scalar",
        Some(Reason::UnheldPlaceholders) => "unheld_placeholders",
        None => "unknown",
    }
}

/// Whether a wait reported under `reason` (a [`reason_name`]) is eligible for bounded retries.
/// Incomplete loading can make progress, but an unavailable dependency can keep it incomplete;
/// retry eligibility does not promise recovery without repair.
pub fn transient(reason: &str) -> bool {
    matches!(
        reason,
        "deadline"
            | "lock_busy"
            | "backoff"
            | "spawn_failed"
            | "store_busy"
            | "protocol_error"
            | "source_incomplete"
    )
}

fn skipped(text: &str, reason: Reason) -> Outcome {
    let mut outcome = Outcome::skipped(text);
    outcome.reason = Some(reason);
    outcome
}

/// Protection for content that is saved, imported, pushed, collected into memory, shared or
/// exported: a durable budget that grows with the input.
pub fn transform(repo: Option<&Path>, text: &str, mode: Mode) -> Outcome {
    transform_with(repo, "", text, mode, Budget::Durable)
}

pub(crate) fn protect_import_record(repo: &Path, record: &str) -> Outcome {
    transform_with(
        Some(repo),
        "",
        record,
        Mode::ProtectJsonl,
        Budget::ImportRecord,
    )
}

/// Protection for remote-control text a viewer is waiting for: the live budget.
pub(crate) fn transform_live(repo: Option<&Path>, text: &str, mode: Mode) -> Outcome {
    transform_with(repo, "", text, mode, Budget::Live)
}

fn transform_with(
    repo: Option<&Path>,
    context: &str,
    text: &str,
    mode: Mode,
    budget: Budget,
) -> Outcome {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        context
            .is_empty()
            .then(|| worker::inline(repo, text, mode))
            .flatten()
            .unwrap_or_else(|| transform_inner(repo, context, text, mode, budget))
    }))
    .unwrap_or_else(|_| {
        let mut outcome = skipped(text, Reason::ProtocolError);
        outcome.protocol = Some(ProtocolCause::CheckStopped);
        outcome
    });
    if outcome.status != Status::Complete || outcome.unprocessed > 0 {
        crate::telemetry::observe(crate::telemetry::Observation::PrivacyPending {
            budget: match budget {
                Budget::Live => "live",
                Budget::Durable | Budget::Metadata => "durable",
                Budget::ImportRecord => "import_record",
            },
            reason: reason_name(outcome.reason),
        });
    }
    outcome
}

fn transform_inner(
    repo: Option<&Path>,
    context: &str,
    text: &str,
    mode: Mode,
    budget: Budget,
) -> Outcome {
    if matches!(
        mode,
        Mode::HydrateText | Mode::HydrateJsonl | Mode::HydrateEnvelopes
    ) && !super::detector::placeholder::may_contain_token(text)
        && !super::projector::may_carry_encoded_text(text)
    {
        return Outcome {
            content: text.into(),
            status: Status::Complete,
            replacements: 0,
            unresolved: 0,
            consumed: None,
            unprocessed: 0,
            omitted: 0,
            reason: None,
            protocol: None,
        };
    }
    let Some(mut state) = lock_within(budget.lock_wait()) else {
        return skipped(text, Reason::LockBusy);
    };
    if let Some(until) = state.failed_until {
        if Instant::now() < until {
            return skipped(text, Reason::Backoff);
        }
        if state
            .process
            .as_mut()
            .is_some_and(|process| !process.reaped())
        {
            return skipped(text, Reason::Backoff);
        }
        state.process = None;
        state.failed_until = None;
    }
    let mut spawn_ms = 0;
    if state.process.is_none() {
        let spawning = Instant::now();
        match Process::start() {
            Ok(process) => state.process = Some(process),
            Err(_) => {
                state.failed_until = Some(Instant::now() + RETRY_DELAY);
                return skipped(text, Reason::SpawnFailed);
            }
        }
        spawn_ms = spawning.elapsed().as_millis();
    }
    // Loading the repository's dictionary and policy has its own deadline; the caller's budget
    // starts once the worker is ready.
    let target = repo.map(Path::to_path_buf);
    let process = state.process.as_mut().expect("worker started");
    if process.prepared.as_ref() != Some(&target) {
        let preparing = Instant::now();
        match process.request(repo, "", "", Mode::Prepare, STARTUP_DEADLINE) {
            Ok(ready) => {
                process.prepared = Some(target);
                let phases = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                    &ready.content,
                )
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(name, ms)| Some((name, u128::from(ms.as_u64()?))))
                .collect();
                crate::telemetry::observe(crate::telemetry::Observation::PrivacyStartup {
                    spawn_ms,
                    ready_ms: preparing.elapsed().as_millis(),
                    phases,
                });
            }
            Err(Failure::Busy | Failure::Deadline) => return skipped(text, Reason::SpawnFailed),
            Err(Failure::Protocol(_)) => {
                process.terminate();
                state.failed_until = Some(Instant::now() + RETRY_DELAY);
                return skipped(text, Reason::SpawnFailed);
            }
        }
    }
    let protects = matches!(
        mode,
        Mode::ProtectText | Mode::ProtectJsonl | Mode::ProtectEnvelopes
    );
    let hydrates = matches!(
        mode,
        Mode::HydrateText | Mode::HydrateJsonl | Mode::HydrateEnvelopes
    );
    let hydration_operation = hydrates.then(|| uuid::Uuid::new_v4().to_string());
    // Placeholders can be much shorter than their originals; the durable cap bounds restoration.
    let per_request = matches!(budget, Budget::ImportRecord);
    let retry_journal = matches!(budget, Budget::Metadata);
    let budget = budget.for_input(if hydrates {
        crate::domain::storage::MAX_MATERIALIZED_BYTES
    } else {
        text.len()
    });
    let started = Instant::now();
    let mut outcome = Outcome {
        content: String::with_capacity(text.len()),
        status: Status::Complete,
        replacements: 0,
        unresolved: 0,
        consumed: None,
        unprocessed: 0,
        omitted: 0,
        reason: None,
        protocol: None,
    };
    let mut stopped = None;
    let mut cause = None;
    let mut cursor = 0;
    while cursor < text.len() {
        if !per_request && budget.saturating_sub(started.elapsed()).is_zero() {
            stopped = Some(Reason::Deadline);
            break;
        }
        let end = if hydrates && !matches!(mode, Mode::HydrateText) {
            cursor
                + text[cursor..]
                    .split_inclusive('\n')
                    .next()
                    .map_or(0, str::len)
        } else if matches!(
            mode,
            Mode::ProtectJsonl
                | Mode::ProtectEnvelopes
                | Mode::HydrateJsonl
                | Mode::HydrateEnvelopes
        ) {
            let mut end = cursor;
            for line in text[cursor..].split_inclusive('\n') {
                if end > cursor && end + line.len() - cursor > BATCH_BYTES {
                    break;
                }
                end += line.len();
                if end - cursor >= BATCH_BYTES {
                    break;
                }
            }
            end
        } else {
            text.len()
        };
        // The worker counts the context against the same bound, so the check here does too.
        let carried = if cursor == 0 { context.len() } else { 0 };
        let oversized = carried + end - cursor > MAX_UNIT_BYTES;
        if oversized
            && !hydrates
            && !matches!(
                mode,
                Mode::ProtectJsonl | Mode::ProtectText | Mode::ProtectEnvelopes
            )
        {
            stopped = Some(Reason::Oversize);
            if protects {
                break;
            }
            outcome.content.push_str(&text[cursor..end]);
            outcome.status = Status::Partial;
            cursor = end;
            continue;
        }
        let process = state.process.as_mut().expect("worker started");
        let remaining = || {
            if per_request {
                budget
            } else {
                budget.saturating_sub(started.elapsed())
            }
        };
        let result = if let Some(operation) = &hydration_operation {
            hydrate_event(
                process,
                repo,
                operation,
                &text[cursor..end],
                mode,
                crate::domain::storage::MAX_MATERIALIZED_BYTES
                    .saturating_sub(outcome.content.len()),
                &remaining,
            )
        } else if oversized && matches!(mode, Mode::ProtectText) {
            protect_windows(process, repo, context, text, &remaining)
        } else if oversized && matches!(mode, Mode::ProtectEnvelopes) {
            protect_oversized_envelope(process, repo, &text[cursor..end], &remaining)
        } else if oversized {
            protect_oversized_line(process, repo, &text[cursor..end], &remaining, retry_journal)
        } else {
            process
                .request_with_policy(
                    repo,
                    if cursor == 0 { context } else { "" },
                    &text[cursor..end],
                    mode,
                    remaining(),
                    retry_journal,
                )
                .and_then(|batch| {
                    validate(&text[cursor..end], &batch, mode).map_err(Failure::Protocol)?;
                    Ok(batch)
                })
        };
        match result {
            Ok(batch) => {
                if hydrates
                    && outcome.content.len().saturating_add(batch.content.len())
                        > crate::domain::storage::MAX_MATERIALIZED_BYTES
                {
                    stopped = Some(Reason::Oversize);
                    break;
                }
                if matches!(mode, Mode::ProtectStream) {
                    return batch;
                }
                // A batch the worker answered without processing it ends the processed prefix.
                if protects && batch.status == Status::Skipped {
                    stopped = batch.reason.or(Some(Reason::StoreBusy));
                    cause = batch.protocol;
                    break;
                }
                if outcome.content.is_empty() {
                    outcome.content = batch.content;
                } else {
                    outcome.content.push_str(&batch.content);
                }
                outcome.replacements += batch.replacements;
                outcome.unresolved += batch.unresolved;
                outcome.omitted += batch.omitted;
                if batch.status != Status::Complete {
                    outcome.status = Status::Partial;
                    outcome.reason = outcome
                        .reason
                        .or(batch.reason)
                        .or(Some(Reason::SourceIncomplete));
                    outcome.protocol = outcome.protocol.or(batch.protocol);
                }
                cursor = end;
            }
            // A request an earlier one keeps from reaching the worker is contention, not this
            // input's failure.
            Err(Failure::Busy) => {
                stopped = Some(Reason::LockBusy);
                break;
            }
            // The worker keeps the request it was given; its late reply is recognized by id and
            // discarded, so a deadline costs neither the worker nor a back-off.
            Err(Failure::Deadline) => {
                stopped = Some(Reason::Deadline);
                break;
            }
            Err(Failure::Protocol(error)) => {
                state.process.as_mut().expect("worker started").terminate();
                state.failed_until = Some(Instant::now() + RETRY_DELAY);
                stopped = Some(Reason::ProtocolError);
                cause = Some(protocol_cause(&error));
                break;
            }
        }
    }
    if let Some(operation) = hydration_operation {
        let command = super::hydration::Command::Close { operation };
        if let Ok(context) = serde_json::to_string(&command) {
            // Closing clears event and dictionary buffers. It needs its own bounded allowance,
            // even when processing used the pass's budget, before another request reuses the worker.
            let _ = state.process.as_mut().expect("worker started").request(
                repo,
                &context,
                "",
                Mode::HydrateTransfer,
                STARTUP_DEADLINE,
            );
        }
    }
    if cursor < text.len() {
        if hydrates
            && outcome.content.len().saturating_add(text.len() - cursor)
                > crate::domain::storage::MAX_MATERIALIZED_BYTES
        {
            return skipped(text, Reason::Oversize);
        }
        outcome.content.push_str(&text[cursor..]);
        if cursor == 0 {
            outcome.status = Status::Skipped;
        } else if protects {
            // The status describes what the worker processed; `unprocessed` marks the rest.
            outcome.unprocessed = text.len() - cursor;
        } else {
            outcome.status = Status::Partial;
        }
        outcome.reason = stopped.or(outcome.reason);
        outcome.protocol = cause.or(outcome.protocol);
    } else if stopped.is_some() {
        outcome.reason = outcome.reason.or(stopped);
        outcome.protocol = outcome.protocol.or(cause);
    }
    outcome
}

/// A complete event stays inside the worker's native parser; only its transport is divided.
/// Decoding JSON fragments on the caller would lose encoded-carrier and protocol-ID semantics.
fn hydrate_event(
    process: &mut Process,
    repo: Option<&Path>,
    operation: &str,
    text: &str,
    mode: Mode,
    output_limit: usize,
    remaining: &dyn Fn() -> Duration,
) -> Result<Outcome, Failure> {
    use super::hydration::{CHUNK_BYTES, Command};
    use crate::domain::storage::MAX_EVENT_BYTES;
    if !super::detector::placeholder::may_contain_token(text)
        && !super::projector::may_carry_encoded_text(text)
    {
        return Ok(Outcome {
            content: text.into(),
            status: Status::Complete,
            replacements: 0,
            unresolved: 0,
            consumed: None,
            unprocessed: 0,
            omitted: 0,
            reason: None,
            protocol: None,
        });
    }
    if text.len() > MAX_EVENT_BYTES || text.len() > output_limit {
        return Ok(skipped(text, Reason::Oversize));
    }
    let mut offset = 0;
    loop {
        let mut end = text.len().min(offset + CHUNK_BYTES);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let command = if offset == 0 {
            Command::Begin {
                operation: operation.into(),
                mode,
                bytes: text.len(),
                output_limit,
            }
        } else {
            Command::Append {
                operation: operation.into(),
                offset,
            }
        };
        let context =
            serde_json::to_string(&command).map_err(|error| Failure::Protocol(error.into()))?;
        let ack = process.request(
            repo,
            &context,
            &text[offset..end],
            Mode::HydrateTransfer,
            remaining(),
        )?;
        if ack.status != Status::Complete || ack.consumed != Some(end) || !ack.content.is_empty() {
            return Err(Failure::Protocol(anyhow::anyhow!(
                "invalid hydration input acknowledgement"
            )));
        }
        offset = end;
        if offset == text.len() {
            break;
        }
    }
    let mut output: Option<Outcome> = None;
    let mut total = None;
    loop {
        let offset = output.as_ref().map_or(0, |output| output.content.len());
        let context = serde_json::to_string(&Command::Read {
            operation: operation.into(),
            offset,
        })
        .map_err(|error| Failure::Protocol(error.into()))?;
        let mut part = process.request(repo, &context, "", Mode::HydrateTransfer, remaining())?;
        let size = part.consumed.ok_or_else(|| {
            Failure::Protocol(anyhow::anyhow!("hydration output length is missing"))
        })?;
        if size > output_limit
            || total.is_some_and(|total| total != size)
            || part.content.len() > CHUNK_BYTES
            || offset.saturating_add(part.content.len()) > size
            || (part.content.is_empty() && offset != size)
        {
            return Err(Failure::Protocol(anyhow::anyhow!(
                "invalid hydration output page"
            )));
        }
        total = Some(size);
        if let Some(output) = &mut output {
            if output.status != part.status
                || output.replacements != part.replacements
                || output.unresolved != part.unresolved
                || output.reason != part.reason
            {
                return Err(Failure::Protocol(anyhow::anyhow!(
                    "hydration result changed between pages"
                )));
            }
            output.content.push_str(&part.content);
        } else {
            part.consumed = None;
            output = Some(part);
        }
        if output
            .as_ref()
            .is_some_and(|output| output.content.len() == size)
        {
            break;
        }
    }
    let output = output.expect("hydration output received");
    validate(text, &output, mode).map_err(Failure::Protocol)?;
    Ok(output)
}

/// How much of an oversized string one request carries, and the room an oversized record keeps
/// below the request bound once its largest strings are taken out.
const WINDOW_BYTES: usize = 4 * 1024 * 1024;
const WINDOW_CONTEXT_BYTES: usize = 16 * 1024;
/// The smallest window a part with too many findings is divided into.
const SMALLEST_WINDOW: usize = 64 * 1024;

pub(crate) use super::projector::{CROWDED_TEXT, OMITTED_TEXT};

/// The envelope is storage framing; only its native content crosses the privacy boundary.
/// Recomputing its address after protection keeps the stored event valid on older readers.
fn protect_oversized_envelope(
    process: &mut Process,
    repo: Option<&Path>,
    line: &str,
    remaining: &dyn Fn() -> Duration,
) -> Result<Outcome, Failure> {
    let mut envelope =
        crate::domain::storage::parse_envelope_line(line).map_err(Failure::Protocol)?;
    let native = envelope.content.to_string();
    let mut outcome = protect_oversized_line(process, repo, &native, remaining, false)?;
    if !passed(&outcome) {
        return Ok(skipped(
            line,
            outcome.reason.unwrap_or(Reason::SourceIncomplete),
        ));
    }
    if outcome.replacements == 0 && outcome.omitted == 0 {
        outcome.content = line.to_owned();
    } else {
        envelope.content = serde_json::from_str(&outcome.content)
            .map_err(|error| Failure::Protocol(error.into()))?;
        envelope.object_hash = crate::domain::transcript::object_hash(&envelope.content);
        outcome.content = crate::domain::storage::envelope_line(&envelope);
    }
    validate(line, &outcome, Mode::ProtectEnvelopes).map_err(Failure::Protocol)?;
    Ok(outcome)
}

/// One JSONL line too large for a request, protected in parts. Its base64 media payloads stay
/// here, since media is never scanned, and every other string too large to travel with the record
/// is protected on its own, window by window, each window with the text before it as context. The
/// line keeps its bytes unless something in it was replaced or left out.
///
/// When the record is still too large without those strings, its largest arrays and objects are
/// left out, largest first, each replaced by [`OMITTED_TEXT`], until the rest fits one request;
/// the rest, keys included, is then checked as one record. Nothing left out is sent or kept.
fn protect_oversized_line(
    process: &mut Process,
    repo: Option<&Path>,
    line: &str,
    remaining: &dyn Fn() -> Duration,
    retry_journal: bool,
) -> Result<Outcome, Failure> {
    let body = line.strip_suffix('\n').unwrap_or(line);
    let newline = &line[body.len()..];
    let Ok(mut record) = serde_json::from_str::<serde_json::Value>(body) else {
        // Not a record: the whole line is text.
        let mut protected = protect_windows(process, repo, "", body, remaining)?;
        if passed(&protected) {
            protected.content.push_str(newline);
        }
        return Ok(protected);
    };
    let mut strings = Vec::new();
    oversized_strings(&record, &mut String::new(), None, None, &mut strings);
    let encoded = |text: &str| serde_json::Value::from(text).to_string().len();
    // Media always stays here; then the largest strings, until the rest fits one request.
    strings.sort_by_key(|part| (!part.media, std::cmp::Reverse(part.bytes)));
    let mut size = body.len();
    let mut parts = Vec::new();
    for (index, part) in strings.into_iter().enumerate() {
        if !part.media && size <= MAX_UNIT_BYTES - WINDOW_CONTEXT_BYTES {
            break;
        }
        // JSON carriers need the complete decoded keys and values. Text windows cannot prove
        // their protection, and replacing them with stubs would hide that requirement from the
        // native projector. Refuse the record instead of treating an unexamined carrier as text.
        if !part.media
            && record
                .pointer(&part.pointer)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|text| {
                    serde_json::from_str::<&serde_json::value::RawValue>(text).is_ok()
                })
        {
            return Ok(skipped(line, Reason::Oversize));
        }
        let mut stub = format!("agit-oversized-part-{index}");
        while body.contains(&stub) {
            stub.push('-');
        }
        let slot = record
            .pointer_mut(&part.pointer)
            .expect("the pointer was collected from this record");
        let original = std::mem::replace(slot, serde_json::Value::from(stub.as_str()));
        size = size - part.bytes + encoded(&stub);
        parts.push((part, stub, original));
    }
    // From here the record is measured as it is sent, re-encoded: a number written as `1e9` in
    // the line encodes longer, so the line's own length can fall far short of the request.
    let mut encoded = record.to_string().len() + newline.len();
    let mut omitted = Vec::new();
    if size > MAX_UNIT_BYTES - WINDOW_CONTEXT_BYTES
        || encoded > MAX_UNIT_BYTES - WINDOW_CONTEXT_BYTES
    {
        omitted = omit_containers(&mut record, body, &mut encoded);
        parts.retain(|(part, _, _)| !omitted.iter().any(|at| within(&part.pointer, at)));
    }
    let stubbed = format!("{record}{newline}");
    if encoded > MAX_UNIT_BYTES - WINDOW_CONTEXT_BYTES || stubbed.len() > MAX_UNIT_BYTES {
        return Ok(skipped(line, Reason::Oversize));
    }
    let batch = process.request_with_policy(
        repo,
        "",
        &stubbed,
        Mode::ProtectJsonl,
        remaining(),
        retry_journal,
    )?;
    validate(&stubbed, &batch, Mode::ProtectJsonl).map_err(Failure::Protocol)?;
    if !passed(&batch) {
        return Ok(skipped(
            line,
            batch.reason.unwrap_or(Reason::SourceIncomplete),
        ));
    }
    let mut protected = serde_json::from_str::<serde_json::Value>(
        batch.content.strip_suffix('\n').unwrap_or(&batch.content),
    )
    .map_err(|error| Failure::Protocol(error.into()))?;
    let mut replacements = batch.replacements;
    for (part, stub, original) in parts {
        let slot = protected
            .pointer_mut(&part.pointer)
            .filter(|slot| slot.as_str() == Some(stub.as_str()))
            .ok_or_else(|| {
                Failure::Protocol(anyhow::anyhow!("an oversized part did not return"))
            })?;
        *slot = if part.media {
            original
        } else {
            let text = original.as_str().unwrap_or_default();
            // The field name leads the first window, as it would lead the value in the record.
            let lead = part
                .field
                .as_deref()
                .filter(|field| field.len() <= 128 && field.is_ascii())
                .map(|field| format!("{field} = "))
                .unwrap_or_default();
            // Text carried as base64 is checked as the text it is, as in a record that fits.
            let (unreadable, carried) =
                match super::projector::payload(text, part.declared.as_deref()) {
                    super::projector::Payload::Text { prefix, decoded } => {
                        (false, Some((prefix, decoded)))
                    }
                    super::projector::Payload::Unreadable => (true, None),
                    _ => (false, None),
                };
            if unreadable {
                omitted.push(part.pointer.clone());
                serde_json::Value::from(super::projector::UNREADABLE_TEXT)
            } else {
                let input = carried
                    .as_ref()
                    .map_or(text, |(_, decoded)| decoded.as_str());
                let windows = protect_windows(process, repo, &lead, input, remaining)?;
                if windows.reason == Some(Reason::Oversize) {
                    // No cut in any window that fits a request leaves a finding whole: the
                    // string is omitted rather than holding the session back for good.
                    omitted.push(part.pointer.clone());
                    serde_json::Value::from(OMITTED_TEXT)
                } else if !passed(&windows) {
                    return Ok(skipped(
                        line,
                        windows.reason.unwrap_or(Reason::SourceIncomplete),
                    ));
                } else {
                    replacements += windows.replacements;
                    serde_json::Value::from(match &carried {
                        Some((prefix, decoded)) => {
                            super::projector::reencoded(text, prefix, decoded, &windows.content)
                        }
                        None => windows.content,
                    })
                }
            }
        };
    }
    Ok(Outcome {
        content: if replacements == 0 && omitted.is_empty() {
            line.to_owned()
        } else {
            format!("{protected}{newline}")
        },
        status: Status::Complete,
        replacements,
        unresolved: 0,
        consumed: None,
        unprocessed: 0,
        omitted: usize::from(!omitted.is_empty()),
        reason: None,
        protocol: None,
    })
}

/// How many containers one record may try to leave out. Each try judges the whole record under
/// every runtime, so a record whose large parts all decide what it is stops here and stays
/// refused instead of holding its settlement for long.
const MAX_OMISSION_TRIALS: usize = 64;

/// Whether the JSON pointer `pointer` is `container` or lies inside it.
fn within(pointer: &str, container: &str) -> bool {
    pointer
        .strip_prefix(container)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Leave out the largest arrays and objects of `record`, largest first, until it fits one request
/// with the room [`WINDOW_CONTEXT_BYTES`] keeps, and return where each was. `size` is the
/// record's length as serde encodes it, the measure each container is taken at, and follows every
/// change; a size taken from the line as written would not shrink by what a container encodes to.
///
/// Only containers [`collect_containers`] offers are left out, and one only if the record's
/// [`record_kind`] under every runtime, judged on `original`, the record as the runtime wrote it,
/// stays the same; otherwise the parts inside it are tried in turn.
fn omit_containers(
    record: &mut serde_json::Value,
    original: &str,
    size: &mut usize,
) -> Vec<String> {
    use crate::domain::publication_records::{RUNTIMES, record_kind};
    let Ok(mut judged) = serde_json::from_str::<serde_json::Value>(original) else {
        return Vec::new();
    };
    let kinds = |value: &serde_json::Value| {
        RUNTIMES
            .iter()
            .map(|runtime| record_kind(runtime, value))
            .collect::<Vec<_>>()
    };
    let before = kinds(&judged);
    let mut containers = Vec::new();
    collect_containers(record, &mut String::new(), 0, &mut containers);
    // An ancestor encodes larger than anything inside it, so it is always tried first.
    containers.sort_by_key(|(pointer, bytes)| (std::cmp::Reverse(*bytes), pointer.clone()));
    let placeholder = serde_json::Value::from(OMITTED_TEXT);
    let placeholder_bytes = placeholder.to_string().len();
    let mut omitted: Vec<String> = Vec::new();
    let mut trials = 0;
    for (pointer, bytes) in containers {
        if *size <= MAX_UNIT_BYTES - WINDOW_CONTEXT_BYTES || trials == MAX_OMISSION_TRIALS {
            break;
        }
        if omitted.iter().any(|at| within(&pointer, at)) {
            continue;
        }
        trials += 1;
        let Some(slot) = judged.pointer_mut(&pointer) else {
            continue;
        };
        let kept = std::mem::replace(slot, placeholder.clone());
        if kinds(&judged) != before {
            *judged
                .pointer_mut(&pointer)
                .expect("the pointer was just replaced") = kept;
            continue;
        }
        *record
            .pointer_mut(&pointer)
            .expect("the pointer was collected from this record") = placeholder.clone();
        *size = *size - bytes + placeholder_bytes;
        omitted.push(pointer);
    }
    omitted
}

/// How many levels of typed objects (ones with a string `type`, `role` or `kind`) the publication
/// classifiers read to tell what a record is: the record, its message or payload, and the
/// message's content parts.
const CLASSIFIED_LEVELS: usize = 3;

/// The arrays and objects below the top of `value` that may be left out, each with its pointer
/// and encoded size. A typed object within [`CLASSIFIED_LEVELS`], and every container holding
/// one, stays: a content-part list replaced by a string would publish a tool result as words the
/// person typed. Returns whether `value` itself stays for that reason; `typed_above` counts the
/// typed objects that hold it.
fn collect_containers(
    value: &serde_json::Value,
    pointer: &mut String,
    typed_above: usize,
    out: &mut Vec<(String, usize)>,
) -> bool {
    let typed = value.as_object().is_some_and(|object| {
        ["type", "role", "kind"]
            .iter()
            .any(|key| object.get(*key).is_some_and(serde_json::Value::is_string))
    });
    let levels = typed_above + usize::from(typed);
    let mut stays = typed && levels <= CLASSIFIED_LEVELS;
    let children: Box<dyn Iterator<Item = (String, &serde_json::Value)>> = match value {
        serde_json::Value::Array(values) => Box::new(
            values
                .iter()
                .enumerate()
                .map(|(index, value)| (index.to_string(), value)),
        ),
        serde_json::Value::Object(values) => Box::new(
            values
                .iter()
                .map(|(key, value)| (key.replace('~', "~0").replace('/', "~1"), value)),
        ),
        _ => return stays,
    };
    for (step, child) in children {
        if !(child.is_array() || child.is_object()) {
            continue;
        }
        let at = pointer.len();
        pointer.push('/');
        pointer.push_str(&step);
        if collect_containers(child, pointer, levels, out) {
            stays = true;
        } else {
            out.push((pointer.clone(), child.to_string().len()));
        }
        pointer.truncate(at);
    }
    stays
}

/// A string inside an oversized record: where it is, the field that holds it, its size as
/// encoded in the record, and whether it is a media payload.
struct OversizedString {
    pointer: String,
    field: Option<String>,
    /// The type a carrier field declares the string as.
    declared: Option<String>,
    bytes: usize,
    media: bool,
}

/// Strings in `value` large enough to matter for an oversized record. `declared` is the type a
/// carrier field declares `value` as (see [`super::projector::carrier`]).
fn oversized_strings(
    value: &serde_json::Value,
    pointer: &mut String,
    field: Option<&str>,
    declared: Option<&str>,
    out: &mut Vec<OversizedString>,
) {
    const SMALLEST: usize = 1024;
    match value {
        serde_json::Value::String(text) if text.len() >= SMALLEST => out.push(OversizedString {
            pointer: pointer.clone(),
            field: field.map(str::to_owned),
            declared: declared.map(str::to_owned),
            bytes: value.to_string().len(),
            media: super::projector::media_payload(declared, text),
        }),
        serde_json::Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                let at = pointer.len();
                pointer.push_str(&format!("/{index}"));
                oversized_strings(value, pointer, None, None, out);
                pointer.truncate(at);
            }
        }
        serde_json::Value::Object(values) => {
            let carried = super::projector::carrier(values);
            for (key, value) in values {
                let at = pointer.len();
                pointer.push('/');
                pointer.push_str(&key.replace('~', "~0").replace('/', "~1"));
                let declared = carried
                    .as_ref()
                    .filter(|(field, _)| field == key)
                    .map(|(_, media_type)| media_type.as_str());
                oversized_strings(value, pointer, Some(key), declared, out);
                pointer.truncate(at);
            }
        }
        _ => {}
    }
}

/// `text` protected in windows that each fit one request. Every window carries as context the
/// text before it that a rule can still need, the way a live stream does
/// ([`crate::domain::redact::context_start`]), and `lead` before the first, so a rule matches
/// across window edges; when that context no longer fits a request, the text is not protected. A
/// window ends where the worker's stream cut says no finding is split, and the last one is
/// protected whole. A window with no safe cut grows, and one with too many findings for a scan
/// shrinks to [`SMALLEST_WINDOW`]. A part that can neither shrink nor grow, the smallest window
/// still too crowded or a window with no cut below a crowded size, becomes [`CROWDED_TEXT`], so
/// the text always moves on and nothing in that part is published. The context's findings count
/// toward a scan too, so the window after a crowded part can be omitted with it.
fn protect_windows(
    process: &mut Process,
    repo: Option<&Path>,
    lead: &str,
    text: &str,
    remaining: &dyn Fn() -> Duration,
) -> Result<Outcome, Failure> {
    let mut outcome = Outcome {
        content: String::with_capacity(text.len()),
        status: Status::Complete,
        replacements: 0,
        unresolved: 0,
        consumed: None,
        unprocessed: 0,
        omitted: 0,
        reason: None,
        protocol: None,
    };
    let keys = crate::domain::redact::PrivateKeys::new(text);
    let mut start = 0;
    let mut window = WINDOW_BYTES;
    // The smallest window at `start` whose scan had too many findings to finish.
    let mut crowded: Option<usize> = None;
    while start < text.len() {
        let context = if start == 0 {
            lead
        } else {
            match crate::domain::redact::context_start(&text[..start]) {
                Some(from) => &text[from..start],
                None => return Ok(skipped(text, Reason::Oversize)),
            }
        };
        let room = MAX_UNIT_BYTES - context.len();
        window = window.min(room);
        let last = text.len() - start <= window;
        let mut end = if last { text.len() } else { start + window };
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let mode = if last {
            Mode::ProtectText
        } else {
            Mode::ProtectStream
        };
        let piece = process.request(repo, context, &text[start..end], mode, remaining())?;
        validate(&text[start..end], &piece, mode).map_err(Failure::Protocol)?;
        if !passed(&piece) {
            return Ok(skipped(
                text,
                piece.reason.unwrap_or(Reason::SourceIncomplete),
            ));
        }
        // A crowded window released nothing, or was replaced whole; either way it is divided.
        let capped = piece.reason == Some(Reason::FindingsCap);
        let consumed = if capped {
            0
        } else if last {
            end - start
        } else {
            piece.consumed.unwrap_or(0)
        };
        // A cut inside a private key that is still open is no safe cut: the header would leave
        // with this part and the rest of the body would reach a request that cannot recognize it.
        let consumed = if consumed > 0 && !last && keys.end_after(start + consumed).is_some() {
            0
        } else {
            consumed
        };
        if consumed == 0 {
            let size = end - start;
            if capped {
                crowded = Some(size);
            }
            let stuck = if capped {
                size <= SMALLEST_WINDOW
            } else {
                crowded.is_some_and(|crowded| size.saturating_mul(2) >= crowded)
            };
            if stuck {
                outcome.content.push_str(CROWDED_TEXT);
                outcome.replacements += 1;
                // The omission covers a private key it opens to the key's footer, so no part of
                // its body is left for a window that no longer sees the header.
                start = keys.end_after(end).unwrap_or(end);
                window = WINDOW_BYTES;
                crowded = None;
            } else if capped {
                window = (size / 2).max(SMALLEST_WINDOW);
            } else if window >= room {
                return Ok(skipped(text, Reason::Oversize));
            } else {
                window = window.saturating_mul(2).min(room);
            }
            continue;
        }
        outcome.content.push_str(&piece.content);
        outcome.replacements += piece.replacements;
        start += consumed;
        window = WINDOW_BYTES;
        crowded = None;
    }
    Ok(outcome)
}

/// Admission checks prevent a bad worker response from changing carrier boundaries.
fn validate(input: &str, output: &Outcome, mode: Mode) -> crate::Result<()> {
    if matches!(mode, Mode::ProtectStream) {
        let consumed = output
            .consumed
            .context("privacy stream cursor is missing")?;
        ensure!(
            consumed <= input.len() && input.is_char_boundary(consumed),
            "invalid privacy stream cursor"
        );
    }
    if matches!(
        mode,
        Mode::ProtectJsonl | Mode::ProtectEnvelopes | Mode::HydrateJsonl | Mode::HydrateEnvelopes
    ) {
        let mut lines = output.content.split_inclusive('\n');
        for before in input.split_inclusive('\n') {
            let after = lines
                .next()
                .context("privacy response lost a native line")?;
            ensure!(
                before.ends_with('\n') == after.ends_with('\n'),
                "privacy changed a record boundary"
            );
            match (
                serde_json::from_str::<&serde_json::value::RawValue>(before),
                serde_json::from_str::<&serde_json::value::RawValue>(after),
            ) {
                (Ok(before), Ok(after)) => {
                    // Only carrier identities need comparison. Borrow the large content instead
                    // of allocating a second restored event merely to inspect its header.
                    let fields = |raw: &serde_json::value::RawValue| {
                        serde_json::from_str::<
                            std::collections::BTreeMap<String, &serde_json::value::RawValue>,
                        >(raw.get())
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|(key, _)| {
                            matches!(
                                key.as_str(),
                                "_session_id"
                                    | "_source"
                                    | "session_id"
                                    | "sessionId"
                                    | "event_id"
                                    | "uuid"
                                    | "type"
                            )
                        })
                        .map(|(key, value)| {
                            serde_json::from_str::<serde_json::Value>(value.get())
                                .map(|value| (key, value))
                        })
                        .collect::<std::result::Result<std::collections::BTreeMap<_, _>, _>>()
                    };
                    let before = fields(before)?;
                    let after = fields(after)?;
                    for field in [
                        "_session_id",
                        "_source",
                        "session_id",
                        "sessionId",
                        "event_id",
                        "uuid",
                        "type",
                    ] {
                        // Native identities masked by legacy writers need their original value on restore.
                        let restored_native_identity = matches!(mode, Mode::HydrateJsonl)
                            && matches!(field, "session_id" | "sessionId" | "event_id" | "uuid")
                            && before
                                .get(field)
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|value| super::dictionary::token_id(value).is_some());
                        ensure!(
                            before.get(field) == after.get(field) || restored_native_identity,
                            "privacy changed a carrier identity"
                        );
                    }
                }
                (Err(_), Err(_)) => {}
                _ => anyhow::bail!("privacy changed native record framing"),
            }
        }
        ensure!(
            lines.next().is_none(),
            "privacy response added native lines"
        );
    }
    Ok(())
}

/// The outbox is durable, so scheduling cannot become a precondition of a successful push.
pub fn schedule_sync(hub: &str) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RUNNING: AtomicBool = AtomicBool::new(false);
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let started = (|| -> crate::Result<Child> {
        let mut command = crate::infra::own_image::command()?;
        command
            .args([worker::SYNC, hub])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        Ok(command.spawn()?)
    })();
    let Ok(mut child) = started else {
        RUNNING.store(false, Ordering::Release);
        return;
    };
    if std::thread::Builder::new()
        .name("privacy-sync".into())
        .spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(25);
            while !matches!(child.try_wait(), Ok(Some(_))) {
                if Instant::now() >= deadline {
                    #[cfg(unix)]
                    unsafe {
                        libc::killpg(child.id() as i32, libc::SIGKILL);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            RUNNING.store(false, Ordering::Release);
        })
        .is_err()
    {
        RUNNING.store(false, Ordering::Release);
    }
}

/// Missing recovery data cannot veto a native append. Unknown opaque spans retain history.
pub fn native_continuity(
    repo: &Path,
    committed: &str,
    live: &str,
) -> crate::Result<crate::domain::transcript::Continuity> {
    use crate::domain::{
        privacy::continuity,
        transcript::{self, Continuity},
    };
    let direct = transcript::continuity(committed, live);
    if direct != Continuity::Diverged {
        return Ok(direct);
    }
    let comparable = transform(Some(repo), committed, Mode::HydrateEnvelopes);
    let Some((end, _)) = continuity::retain_prefix(committed, &comparable.content, live)? else {
        return Ok(Continuity::Diverged);
    };
    Ok(
        if live[end..]
            .lines()
            .any(|line| serde_json::from_str::<serde_json::Value>(line).is_ok())
        {
            Continuity::Append
        } else {
            Continuity::Noop
        },
    )
}

/// Explicit management can report its own failure without making it a business prerequisite.
pub fn manage(
    repo: Option<&Path>,
    command: super::management::Command,
) -> crate::Result<serde_json::Value> {
    if !command.global
        && command.action == "add"
        && let Some(repo) = repo
    {
        super::association::register(repo);
    }
    let input = Zeroizing::new(serde_json::to_string(&command)?);
    let outcome = transform(repo, &input, Mode::Manage);
    ensure!(
        outcome.reason != Some(Reason::StoreAccess),
        "{}",
        super::pending::STORE_ACCESS_STEP
    );
    ensure!(
        outcome.status == Status::Complete,
        "privacy management is temporarily unavailable; recording and upload remain available"
    );
    Ok(serde_json::from_str(&outcome.content)?)
}

pub fn policy_sync_hint(status: &serde_json::Value) -> Option<String> {
    let sync = &status["policy_sync"];
    let unresolved = sync["unresolved_rules"].as_u64().unwrap_or(0);
    let pending = sync["pending_uploads"].as_u64().unwrap_or(0);
    (status["initialized"] == true && (sync["receipt_complete"] == false || unresolved > 0 || pending > 0))
        .then(||format!("privacy rules are still synchronizing ({pending} local events pending, {unresolved} rules waiting for values); capture and upload continue with available rules"))
}

/// One line for each journal of rules this device registered under another account or Hub that
/// it cannot read, naming the account and how to make the rules readable again; empty when every
/// rule reads. An error when the worker cannot say, which is not the same as nothing to report.
pub fn unreadable_rule_hints() -> crate::Result<Vec<String>> {
    let command = super::management::Command {
        action: "status".into(),
        global: true,
        id: None,
        name: None,
        secret: None,
    };
    let status = manage(None, command)?;
    let rows = status["unreadable_rules"]
        .as_array()
        .context("privacy status did not list unreadable rules")?;
    let mut hints: Vec<String> = rows
        .iter()
        .map(|row| match (row["hub"].as_str(), row["account"].as_str()) {
            (Some(hub), Some(account)) => format!(
                "rules this computer registered for account {account} on {hub} cannot be read; \
                 sign in to that account once with `agit login --hub {hub}` so agit can read them, \
                 then sign back in"
            ),
            _ => format!(
                "the privacy rules in {} cannot be read; the file may be damaged",
                row["path"].as_str().unwrap_or("an unreadable journal")
            ),
        })
        .collect();
    hints.extend(policy_sync_hint(&status));
    Ok(hints)
}

/// Ends this process's worker before the process exits, unless another thread is using it. No
/// caller is waiting on a request then, so one still in flight was abandoned.
///
/// The worker holds the privacy journal open. One that outlives its command is still closing the
/// journal when the next command opens it: that command's worker answers `store_busy` and a
/// settlement leaves its turn unsettled, and a running worker reading the device's rules finds
/// that journal unreadable and withholds what it checks.
pub fn shutdown() {
    let process = shared()
        .try_lock()
        .ok()
        .and_then(|mut state| state.process.take());
    if let Some(mut process) = process {
        process.close();
    }
}

/// Reload requests invalidate only the optional worker; its next caller gets a fresh snapshot.
pub fn invalidate() {
    if let Ok(mut state) = shared().try_lock() {
        if let Some(process) = &mut state.process {
            process.terminate();
        }
        state.failed_until = Some(Instant::now());
    }
}

/// Observations are optional privacy input; canonical IDs retain their exact values. The
/// metadata changes only once every observation passed protection; until then this returns
/// [`Pending`] and the caller must not commit the metadata.
pub fn protect_metadata(
    repo: &Path,
    metadata: &mut crate::domain::meta::Meta,
) -> Result<(), Pending> {
    let fields = observation_fields(metadata);
    let malformed = || Pending {
        reason: Some(Reason::ProtocolError),
    };
    let input = serde_json::to_string(&fields).map_err(|_| malformed())?;
    let protected = checked_content(transform_with(
        Some(repo),
        "",
        &input,
        Mode::ProtectJsonl,
        Budget::Metadata,
    ))?;
    let values = serde_json::from_str::<Vec<String>>(&protected)
        .ok()
        .filter(|values| values.len() == fields.len())
        .ok_or_else(malformed)?;
    for (field, value) in fields.into_iter().zip(values) {
        *field = value;
    }
    Ok(())
}

fn observation_fields(metadata: &mut crate::domain::meta::Meta) -> Vec<&mut String> {
    let mut fields = vec![&mut metadata.cwd];
    fields.extend(metadata.code.iter_mut());
    fields.extend(metadata.milestone.iter_mut());
    fields.extend(metadata.title.iter_mut());
    if let Some(state) = metadata.cwd_state.as_mut() {
        if !crate::domain::secrets::identity::empty_status_digest(state) {
            fields.extend(state.status_digest.iter_mut());
        }
        fields.extend(state.origin.iter_mut());
        fields.extend(state.branch.iter_mut());
    }
    fields
}

/// Missing mappings remain visible as opaque placeholders for callers to diagnose.
pub fn hydrate_metadata(repo: &Path, metadata: &mut crate::domain::meta::Meta) -> usize {
    let fields = observation_fields(metadata);
    let Ok(input) = serde_json::to_string(&fields) else {
        return usize::MAX;
    };
    let outcome = transform(Some(repo), &input, Mode::HydrateJsonl);
    let Ok(values) = serde_json::from_str::<Vec<String>>(&outcome.content) else {
        return usize::MAX;
    };
    if fields.len() != values.len() {
        return usize::MAX;
    }
    let mut unresolved = 0;
    for (field, value) in fields.into_iter().zip(values) {
        unresolved += super::projector::tokens(&value).count();
        *field = value;
    }
    unresolved
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Exit does not wait out a request whose caller gave up. A hydration request may run for its
    /// whole watchdog allowance, far longer than the floor; a close that waited for the reply, or
    /// for the worker to leave on its own, would hold the command's exit that long for a result
    /// nobody reads.
    #[test]
    fn closing_kills_a_worker_still_on_an_abandoned_hydration_request() {
        // A worker that never answers and ignores the end of its input.
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec sleep 60"]);
        let mut process = Process::spawn(command).unwrap();
        assert!(matches!(
            process.request(
                None,
                "",
                "",
                Mode::HydrationValues,
                Duration::from_millis(10)
            ),
            Err(Failure::Deadline)
        ));
        let started = Instant::now();
        process.close();
        assert!(started.elapsed() < worker::WATCHDOG_FLOOR + Duration::from_secs(2));
        assert!(matches!(process.child.try_wait(), Ok(Some(_))));
    }

    /// A record too large for the privacy check loses its largest parts without changing what it
    /// is to publication: a Claude tool result, a Claude tool call and a Codex function output each
    /// keep their kind under every runtime, their typed parts and the list holding them. One that
    /// left out the largest container a classifier reads, such as the content-part list, would
    /// publish the tool result as words the person typed while its kind stayed `Conversation`; one
    /// that judged only the containers' places would turn a withheld tool result into a published
    /// one.
    #[test]
    fn leaving_out_parts_keeps_what_a_record_is_to_publication() {
        use crate::domain::publication_records::{RUNTIMES, record_kind};
        let lines = |count: usize| -> Vec<String> {
            (0..count).map(|index| format!("line {index}")).collect()
        };
        let texts = |count: usize| -> Vec<serde_json::Value> {
            (0..count)
                .map(|index| serde_json::json!({"type": "text", "text": format!("part {index}")}))
                .collect()
        };
        let cases = [
            (
                "a tool result whose own body is largest",
                serde_json::json!({"type": "user", "message": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": texts(400)}
                ]}}),
                "/message/content/0/content",
            ),
            (
                "a tool result with a large structured result beside it",
                serde_json::json!({"type": "user", "message": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "done"}
                ]}, "toolUseResult": {"type": "update", "structuredPatch": [{"lines": lines(400)}]}}),
                "/toolUseResult/structuredPatch",
            ),
            (
                "a tool call with large input",
                serde_json::json!({"type": "assistant", "message": {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_1", "name": "MultiEdit",
                     "input": {"file_path": "a.rs", "edits": lines(400)}}
                ]}}),
                "/message/content/0/input",
            ),
            (
                // A part the classifier does not know keeps this record from publication; the
                // body as a string would publish it, so only that part goes.
                "a withheld tool result",
                serde_json::json!({"type": "user", "message": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                        {"type": "text", "text": "done"},
                        {"type": "tool_reference", "names": lines(400)}
                    ]}
                ]}}),
                "/message/content/0/content/1",
            ),
            (
                "a Codex function output",
                serde_json::json!({"type": "response_item", "payload": {
                    "type": "function_call_output", "call_id": "call_1",
                    "output": {"rows": lines(400)}
                }}),
                "/payload/output",
            ),
        ];
        let kinds = |value: &serde_json::Value| {
            RUNTIMES
                .iter()
                .map(|runtime| record_kind(runtime, value))
                .collect::<Vec<_>>()
        };
        for (case, original, left_out) in cases {
            let line = original.to_string();
            let mut record = original.clone();
            // Just over the bound, so the largest part that may go is the one that goes.
            let mut size = MAX_UNIT_BYTES - WINDOW_CONTEXT_BYTES + 1;
            let omitted = omit_containers(&mut record, &line, &mut size);
            assert_eq!(omitted, [left_out], "{case}");
            assert_eq!(record.pointer(left_out).unwrap(), OMITTED_TEXT, "{case}");
            assert!(size <= MAX_UNIT_BYTES - WINDOW_CONTEXT_BYTES, "{case}");
            assert_eq!(kinds(&record), kinds(&original), "{case}");
            for typed in ["/message/content/0", "/payload"] {
                if let Some(part) = original.pointer(typed) {
                    assert_eq!(
                        record.pointer(typed).unwrap()["type"],
                        part["type"],
                        "{case}"
                    );
                }
            }
        }
    }

    /// A worker reply the check can't read is named by its size and shape, never by what it
    /// holds: a message built from the parser's own error would quote the reply, which can hold a
    /// value the check exists to keep back.
    #[test]
    fn an_unreadable_reply_is_named_by_its_size_and_shape_only() {
        const VALUE: &str = "ghp_R7kQ2mXv9LpZ4tNc8WjF3bHy6sVd1aGe5uKr";
        for (reply, shape) in [
            (format!("partial {VALUE}"), "not JSON"),
            (
                format!("{{\"leaked_field\":\"{VALUE}\"}}"),
                "a JSON object that isn't a reply",
            ),
        ] {
            let error = serde_json::from_slice::<worker::Response>(reply.as_bytes())
                .err()
                .expect("not a reply");
            let message = crate::domain::redact::Withheld {
                reason: Some(Reason::ProtocolError),
                protocol: Some(protocol_cause(
                    &Unreadable::reply(reply.len(), ReplyShape::of(reply.as_bytes(), &error))
                        .into(),
                )),
            }
            .to_string();
            assert!(message.contains(shape), "{message}");
            assert!(
                message.contains(&format!("{} bytes", reply.len())),
                "{message}"
            );
            assert!(
                !message.contains(VALUE) && !message.contains("leaked_field"),
                "{message}"
            );
        }
    }
}
