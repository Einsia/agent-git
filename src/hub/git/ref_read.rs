//! Read-only probes retain a classified failure without exposing native diagnostic secrets.

use super::*;
use std::io::{BufRead, BufReader};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(super) struct Failure {
    message: String,
    pub transient: bool,
    /// The read ran out of its time rather than being refused or dropped.
    pub timed_out: bool,
}

impl Failure {
    fn new(message: impl Into<String>, transient: bool) -> Self {
        Self {
            message: message.into(),
            transient,
            timed_out: false,
        }
    }

    fn timed_out(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            transient: true,
            timed_out: true,
        }
    }

    fn diagnostic(stderr: &str) -> Self {
        let status = Outcome {
            code: 1,
            stderr: stderr.into(),
        }
        .http_status();
        if let Some(status) = status {
            return Self::new(
                format!("Git destination returned HTTP {status}"),
                matches!(status, 408 | 429 | 500 | 502 | 503 | 504),
            );
        }
        if looks_like_auth_failure(stderr) {
            return Self::new("Git destination rejected authentication", false);
        }
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("repository") && lower.contains("not found") {
            return Self::new("Git repository was not found or is inaccessible", false);
        }
        let transient = looks_like_transport_failure(stderr);
        Self::new(
            if transient {
                "Git destination connection failed temporarily"
            } else {
                "Git destination read failed (check repository access and transport configuration)"
            },
            transient,
        )
    }
}

pub(super) fn capture(
    dir: &Path,
    args: &[&str],
    transport: Option<&TransportIdentity>,
) -> std::result::Result<String, Failure> {
    capture_within(dir, args, transport, PROBE_TIMEOUT)
}

/// [`capture`] with its own deadline, for a read whose answer is expected to be large.
pub(super) fn capture_within(
    dir: &Path,
    args: &[&str],
    transport: Option<&TransportIdentity>,
    timeout: std::time::Duration,
) -> std::result::Result<String, Failure> {
    capture_limited(dir, args, transport, timeout, false)
}

pub(super) fn publication_refs(
    dir: &Path,
    url: &str,
    transport: &TransportIdentity,
    args: &[&str],
    idle: std::time::Duration,
) -> std::result::Result<String, Failure> {
    let http = url.starts_with("https://") || url.starts_with("http://");
    capture_limited(dir, args, Some(transport), idle, http)
}

fn capture_limited(
    dir: &Path,
    args: &[&str],
    transport: Option<&TransportIdentity>,
    timeout: std::time::Duration,
    http_idle: bool,
) -> std::result::Result<String, Failure> {
    let once = || -> std::result::Result<(bool, String, String), Failure> {
        let mut cmd = match transport {
            Some(transport) => transport.command(Some(dir)),
            None => {
                let mut command = transport_command();
                command.arg("-C").arg(dir);
                command
            }
        };
        cmd.args(args).env("GIT_TERMINAL_PROMPT", "0");
        if let Some(transport) = transport {
            for (key, value) in transport
                .environment_in(transport.execution.as_ref(), args.first() == Some(&"lfs"))
                .map_err(|_| {
                    Failure::new(
                        "Git transport account or configuration is unavailable or changed",
                        false,
                    )
                })?
            {
                cmd.env(key, value);
            }
        }
        if http_idle {
            cmd.env("GIT_TRACE_CURL", "1")
                .env("GIT_TRACE_BARE", "1")
                .env("GIT_TRACE_REDACT", "1")
                .env_remove("GIT_TRACE_CURL_NO_DATA")
                .env_remove("GIT_CURL_VERBOSE");
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| Failure::new("cannot start Git transport", false))?;
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Failure::new("cannot capture Git transport output", false));
        };
        let progress = Arc::new(AtomicBool::new(false));
        let (stdout, stderr) = if http_idle {
            (
                drain(ProgressReader(stdout, progress.clone())),
                drain_http(stderr, progress.clone()),
            )
        } else {
            (drain(stdout), drain(stderr))
        };
        let mut deadline = std::time::Instant::now() + timeout;
        let status = loop {
            if progress.swap(false, Ordering::Relaxed) {
                deadline = std::time::Instant::now() + timeout;
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(25))
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if http_idle {
                        return Err(Failure::new(
                            format!(
                                "the Git destination read made no progress for {} s",
                                timeout.as_secs_f64()
                            ),
                            true,
                        ));
                    }
                    return Err(Failure::timed_out("Git destination read timed out"));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Failure::new(
                        "Git destination read could not be observed",
                        false,
                    ));
                }
            }
        };
        let stdout = stdout
            .recv_timeout(timeout)
            .map_err(|_| Failure::timed_out("Git destination output timed out"))?;
        let stderr = stderr
            .recv_timeout(timeout)
            .map_err(|_| Failure::timed_out("Git destination diagnostics timed out"))?;
        Ok((
            status.success(),
            String::from_utf8_lossy(&stdout).into_owned(),
            String::from_utf8_lossy(&stderr).into_owned(),
        ))
    };
    let (ok, stdout, stderr) = once()?;
    if ok {
        return Ok(stdout);
    }
    if looks_like_auth_failure(&stderr)
        && let Some(transport) = transport
    {
        let refreshed = transport.refresh().map_err(|_| {
            Failure::new(
                "Git authentication could not be refreshed for the original account",
                false,
            )
        })?;
        if refreshed {
            let (ok, stdout, stderr) = once()?;
            return if ok {
                Ok(stdout)
            } else {
                Err(Failure::diagnostic(&stderr))
            };
        }
    }
    Err(Failure::diagnostic(&stderr))
}

struct ProgressReader<R>(R, Arc<AtomicBool>);

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let bytes = self.0.read(buf)?;
        if bytes > 0 {
            self.1.store(true, Ordering::Relaxed);
        }
        Ok(bytes)
    }
}

/// Git can buffer the entire HTTP advertisement before emitting any refs on stdout.
/// Consume its receive events privately. Trace payloads must never enter diagnostic classification.
fn drain_http(
    pipe: impl Read + Send + 'static,
    progress: Arc<AtomicBool>,
) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut pipe = BufReader::new(pipe);
        let mut line = Vec::new();
        let mut diagnostics = Vec::new();
        while let Ok(1..) = pipe.read_until(b'\n', &mut line) {
            if line.starts_with(b"<= Recv data,") || line.starts_with(b"<= Recv header,") {
                progress.store(true, Ordering::Relaxed);
            } else if ![b"<= ".as_slice(), b"=> ", b"== Info:"]
                .iter()
                .any(|prefix| line.starts_with(prefix))
            {
                diagnostics.extend_from_slice(&line);
            }
            line.clear();
        }
        let _ = send.send(diagnostics);
    });
    receive
}
