//! Read-only probes retain a classified failure without exposing native diagnostic secrets.

use super::*;
use std::io::{BufRead, BufReader};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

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
        if ["timed out", "timeout was reached", "operation too slow"]
            .iter()
            .any(|marker| lower.contains(marker))
        {
            return Self::new("Git destination read timed out", true);
        }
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
    capture_limited(dir, args, Some(transport), idle, is_http(url))
}

fn is_http(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

pub(super) fn publication_timeout(url: &str) -> Duration {
    if is_http(url) {
        PUBLICATION_REF_READ
    } else {
        PROBE_TIMEOUT
    }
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
        let incoming = Arc::new(AtomicU64::new(0));
        let output = Arc::new(AtomicU64::new(0));
        let (stdout, stderr) = if http_idle {
            (
                drain(ProgressReader(stdout, output.clone())),
                drain_http(stderr, incoming.clone()),
            )
        } else {
            (drain(stdout), drain(stderr))
        };
        let mut previous = (0, 0);
        let mut last_progress = Instant::now();
        let mut next_notice = last_progress + Duration::from_secs(5);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    let now = Instant::now();
                    let budget = if http_idle {
                        let received = (
                            incoming.load(Ordering::Relaxed),
                            output.load(Ordering::Relaxed),
                        );
                        if received != previous {
                            last_progress = now;
                            previous = received;
                        }
                        if now >= next_notice {
                            crate::ui::publication::ref_read_notice(received.0, received.1);
                            next_notice = now + Duration::from_secs(10);
                        }
                        idle_budget(timeout, received.0.max(received.1))
                    } else {
                        timeout
                    };
                    if now - last_progress < budget {
                        std::thread::sleep(Duration::from_millis(25));
                        continue;
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    if http_idle {
                        return Err(Failure::new(
                            format!(
                                "the Git destination read made no progress for {} s",
                                budget.as_secs_f64()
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

fn idle_budget(base: Duration, bytes: u64) -> Duration {
    base.saturating_add(Duration::from_secs(bytes / (64 * 1024)))
        .min(Duration::from_secs(120))
}

struct ProgressReader<R>(R, Arc<AtomicU64>);

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let bytes = self.0.read(buf)?;
        if bytes > 0 {
            self.1.fetch_add(bytes as u64, Ordering::Relaxed);
        }
        Ok(bytes)
    }
}

/// Git can buffer the entire HTTP advertisement before emitting any refs on stdout.
/// Consume its receive events privately. Trace payloads must never enter diagnostic classification.
fn drain_http(
    pipe: impl Read + Send + 'static,
    progress: Arc<AtomicU64>,
) -> std::sync::mpsc::Receiver<Vec<u8>> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut pipe = BufReader::new(pipe);
        let mut line = Vec::new();
        let mut diagnostics = Vec::new();
        while let Ok(1..) = pipe.read_until(b'\n', &mut line) {
            if let Some(summary) = line
                .strip_prefix(b"<= Recv data, ")
                .or_else(|| line.strip_prefix(b"<= Recv header, "))
            {
                if let Some(bytes) = summary
                    .split(|byte| *byte == b' ')
                    .next()
                    .and_then(|field| std::str::from_utf8(field).ok())
                    .and_then(|field| field.parse::<u64>().ok())
                {
                    progress.fetch_add(bytes, Ordering::Relaxed);
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_responses_earn_more_idle_time_but_cannot_disable_stall_detection() {
        let cold = idle_budget(PUBLICATION_REF_READ, 0);
        let growing = idle_budget(PUBLICATION_REF_READ, 1024 * 1024);
        assert!(cold < growing && growing < idle_budget(PUBLICATION_REF_READ, u64::MAX));
        assert_eq!(
            idle_budget(PUBLICATION_REF_READ, u64::MAX),
            Duration::from_secs(120)
        );
    }
}
