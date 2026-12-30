//! Owner-authenticated local RPC and the byte-preserving SSH bridge.
//!
//! This listener is never enabled by a Hub daemon. Peer credentials establish
//! authority; wire caller claims cannot widen it. Disconnecting a viewer leaves
//! supervised processes and their durable start receipts in the daemon.

#[cfg(unix)]
use anyhow::Context;
use anyhow::ensure;
use clap::{Args as ClapArgs, Subcommand};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(windows)]
#[path = "local_windows.rs"]
mod windows;
#[cfg(windows)]
use windows::bridge;
#[cfg(windows)]
pub(super) fn wait_ready(going: &dyn Fn() -> crate::Result<()>) -> crate::Result<()> {
    windows::wait_ready_sync(going)
}
#[cfg(windows)]
pub(super) use windows::{Listener, Stream, authenticate_client, listen};
#[cfg(unix)]
pub(super) type Listener = tokio::net::UnixListener;
#[cfg(unix)]
pub(super) type Stream = tokio::net::UnixStream;

#[cfg(unix)]
pub(super) fn authenticate_client(socket: &Stream) -> std::io::Result<()> {
    if socket.peer_cred()?.uid() != unsafe { libc::geteuid() } {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Local RPC client belongs to another user",
        ));
    }
    Ok(())
}

pub use super::endpoint::{MAX_FRAME, WORKSPACE};

#[derive(ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Read Hub catalog data using this device's existing Agit credentials.
    Catalog,
    /// Access team projects through a fixed, authenticated Hub operation.
    TeamProject,
    /// Forward a project-agent JSON request to the signed-in Hub.
    #[command(after_help = "HTTP timeout: 40 seconds per request, including memory/ask.")]
    ProjectAgent,
    /// Start the independent local owner daemon.
    Start {
        #[arg(long)]
        detach: bool,
    },
    /// Bridge stdin/stdout to local RPC; suitable for a persistent SSH channel.
    Bridge {
        #[arg(long)]
        ensure: bool,
        /// Require an additional RPC feature before forwarding any client bytes.
        #[arg(long = "require-feature")]
        required_features: Vec<String>,
        /// Require this bridge's exact build, including same-version replacements.
        #[arg(long)]
        require_current_build: bool,
    },
    /// Inspect the local daemon.
    Status,
    /// Stop the local daemon and its supervised sessions.
    Stop,
    /// Replace the running local daemon only when no user work would be interrupted.
    Restart {
        #[arg(long, required = true)]
        if_idle: bool,
    },
    /// Recover Unix control socket state without starting a daemon.
    Recover {
        /// Confirm all daemons and starters in this local namespace have exited, including in containers.
        #[arg(long, required = true)]
        confirm_stopped: bool,
    },
    #[command(hide = true)]
    AfterUpgrade {
        #[arg(long)]
        target: String,
    },
    #[command(hide = true)]
    WatchUpgrade {
        #[arg(long)]
        target: String,
    },
    #[command(hide = true)]
    ReconcileInstalled {
        #[arg(long)]
        allow_other_installation: bool,
    },
}

pub fn run(args: Args) -> crate::commands::CmdResult {
    super::select_local_authority();
    match args.action {
        operation @ (Action::Catalog | Action::TeamProject | Action::ProjectAgent) => {
            use std::io::Read;
            let read_input = || -> crate::Result<String> {
                let mut input = String::new();
                std::io::stdin().take(65537).read_to_string(&mut input)?;
                ensure!(input.len() <= 65536, "Hub request is too large");
                Ok(input)
            };
            let result = if matches!(operation, Action::ProjectAgent) {
                read_input().and_then(|input| {
                    crate::hub::Client::from_env_with_timeout(std::time::Duration::from_secs(40))
                        .project_agent(&input)
                })
            } else {
                let input = read_input()?;
                let client = crate::hub::Client::from_env();
                if matches!(operation, Action::Catalog) {
                    let request = serde_json::from_str(&input)?;
                    client.catalog_read(request)
                } else {
                    let request = serde_json::from_str(&input)?;
                    client.team_project(request)
                }
            };
            let result = match result {
                Ok(value) => serde_json::json!({"ok":true,"value":value}),
                Err(error) => serde_json::json!({"ok":false,"error":error.to_string()}),
            };
            println!("{}", serde_json::to_string(&result)?);
        }
        Action::Start { detach } => {
            if detach {
                ensure_daemon()?;
            } else {
                start_foreground()?;
            }
        }
        Action::Bridge {
            ensure,
            required_features,
            require_current_build,
        } => {
            super::lifecycle::attach(ensure, &required_features, require_current_build)?;
            bridge()?;
        }
        Action::Restart { if_idle: _ } => {
            let outcome = super::lifecycle::restart_if_idle()?;
            super::lifecycle::report(&outcome)?;
            println!("{}", serde_json::to_string(&outcome)?);
            if matches!(outcome, super::lifecycle::Outcome::Deferred { .. }) {
                return Ok(crate::ExitCode::Precondition);
            }
        }
        Action::Recover { confirm_stopped: _ } => {
            let removed = super::lifecycle::recover_stopped()?;
            println!(
                "{}",
                serde_json::json!({"status": "recovered", "socket_removed": removed})
            );
        }
        Action::AfterUpgrade { target } => {
            let target: super::lifecycle::UpgradeTarget = serde_json::from_str(&target)?;
            let outcome = super::lifecycle::after_upgrade(target.clone())?;
            if matches!(outcome, super::lifecycle::Outcome::Deferred { .. }) {
                super::lifecycle::schedule_upgrade_watch(&std::env::current_exe()?, &target)?;
            }
            println!("{}", serde_json::to_string(&outcome)?);
        }
        Action::WatchUpgrade { target } => {
            super::lifecycle::watch_upgrade(serde_json::from_str(&target)?)?;
        }
        Action::ReconcileInstalled {
            allow_other_installation,
        } => {
            let outcome = super::lifecycle::reconcile_installed(allow_other_installation)?;
            println!("{}", serde_json::to_string(&outcome)?);
        }
        Action::Status => {
            use super::control::{self, Presence};
            let reply = control::ask(&control::Request::Status).map_err(|error| {
                match control::presence() {
                    Presence::Absent => anyhow::anyhow!("no local daemon is running"),
                    Presence::Running(pid) => anyhow::anyhow!(
                        "local daemon (pid {pid}) did not answer the status request: {error}"
                    ),
                    Presence::Unclear(why) => anyhow::anyhow!(
                        "cannot establish local daemon state: {why}; status request failed: {error}"
                    ),
                }
            })?;
            let mut reply = serde_json::to_value(&reply)?;
            if let Some(reply) = reply.as_object_mut() {
                reply.insert(
                    "pending_upgrade".into(),
                    serde_json::to_value(super::lifecycle::pending_upgrade())?,
                );
            }
            println!("{}", serde_json::to_string(&reply)?);
        }
        Action::Stop => println!(
            "{}",
            serde_json::to_string(&super::lifecycle::stop_and_wait()?)?
        ),
    }
    Ok(crate::ExitCode::Ok)
}

fn rpc_path() -> crate::Result<PathBuf> {
    Ok(super::control::socket_path()?.with_extension("rpc"))
}

/// Runs the local daemon in this process. The daemon outlives the command that starts it, and every
/// RC runtime it starts runs the agent's tools in its environment, for other people's turns too, so
/// it keeps none of one command's flags (`AGIT_YES`, `AGIT_QUIET`, `AGIT_TUI`): [`spawn_daemon`]
/// starts it without them, and a command that would become the daemon while holding them
/// (`agit -y rc start`, `agit -y rc local start`) leaves them behind here first.
pub fn start_foreground() -> crate::Result<()> {
    let invocation = crate::commands::resume::INVOCATION_ONLY;
    if invocation
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        // Changing this process's environment is unsound once it runs other threads, which the
        // command that got here may have. Unix replaces the process with the daemon itself, started
        // without them, as `spawn_daemon` starts it.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            let mut daemon = std::process::Command::new(std::env::current_exe()?);
            daemon.args(["rc", "local", "start"]);
            for name in invocation {
                daemon.env_remove(name);
            }
            // `exec` returns only when it could not replace the process.
            return Err(anyhow::Error::new(daemon.exec()).context("the daemon could not start"));
        }
        #[cfg(windows)]
        for name in invocation {
            // SAFETY: Windows serializes every access to a process's environment block.
            unsafe { std::env::remove_var(name) };
        }
    }
    // In a debug build whose `AGIT_TEST_DAEMON_EXIT_AT_START` is set, the daemon says so in its
    // startup output and exits before it reports online, so a test can show a start ends at once
    // on such an exit and carries that line. A release build ignores it.
    #[cfg(all(unix, debug_assertions))]
    if std::env::var_os("AGIT_TEST_DAEMON_EXIT_AT_START").is_some() {
        eprintln!("agitd: exiting at start as AGIT_TEST_DAEMON_EXIT_AT_START asks");
        std::process::exit(3);
    }
    let _guard = super::daemon_guard::install();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(super::daemon::Daemon::run(super::daemon::Options {
        local_owner: true,
        hub: WORKSPACE.into(),
    }))
}

pub fn ensure_daemon() -> crate::Result<()> {
    super::lifecycle::attach(true, &[], false)
}

/// Waits until the daemon takes connections on its socket, for as long as `going` allows: it fails
/// once the daemon has exited or the start's time is up, and its error ends the wait.
#[cfg(unix)]
pub(super) fn wait_ready(going: &dyn Fn() -> crate::Result<()>) -> crate::Result<()> {
    loop {
        if let Ok(socket) =
            super::control::connect_within(&rpc_path()?, std::time::Duration::from_secs(1))
        {
            authenticate_server(socket, unsafe { libc::geteuid() })?;
            return Ok(());
        }
        going()?;
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// How a daemon [`spawn_daemon`] started has ended, once it has. The thread that reaps the process
/// records it, so a start that waits on the daemon learns of its exit as soon as it happens rather
/// than when a time limit runs out.
#[derive(Clone, Default)]
pub(super) struct ExitWatch(std::sync::Arc<std::sync::Mutex<Option<String>>>);

impl ExitWatch {
    fn set(&self, how: String) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = Some(how);
        }
    }

    /// How the daemon ended, or `None` while it runs.
    pub(super) fn exited(&self) -> Option<String> {
        self.0.lock().ok()?.clone()
    }
}

/// A daemon [`spawn_daemon`] started: its process, the log its startup output goes to, when that
/// log was made, by the clock of the filesystem it is on, so what the daemon wrote since can be
/// told from what an earlier daemon left, and how it ended once it has.
pub(super) struct Started {
    pub(super) pid: u32,
    pub(super) log: PathBuf,
    pub(super) at: std::time::SystemTime,
    pub(super) exit: ExitWatch,
}

pub(super) fn spawn_daemon() -> crate::Result<Started> {
    #[cfg(unix)]
    use std::os::unix::process::CommandExt;
    let log = tempfile::Builder::new()
        .prefix(super::daemon_guard::LOG_PREFIX)
        .suffix(super::daemon_guard::LOG_SUFFIX)
        .tempfile_in(super::rc_dir()?)?;
    let (log, path) = log.keep()?;
    let at = log.metadata()?.modified()?;
    eprintln!("agitd: startup diagnostics: {}", path.display());
    let exit = ExitWatch::default();
    #[cfg(windows)]
    let pid = windows::spawn_daemon(log, exit.clone())?;
    #[cfg(unix)]
    let pid = {
        let mut command = crate::infra::background::command(std::env::current_exe()?);
        command
            .args(["rc", "local", "start"])
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        // The daemon outlives this command and keeps none of its flags; see `start_foreground`.
        for name in crate::commands::resume::INVOCATION_ONLY {
            command.env_remove(name);
        }
        // Detachment is process ownership, not a promise made by the SSH channel.
        #[cfg(unix)]
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let pid = child.id();
        let watch = exit.clone();
        std::thread::spawn(move || {
            watch.set(match child.wait() {
                Ok(status) => status.to_string(),
                Err(error) => format!("an exit that could not be read: {error}"),
            });
        });
        pid
    };
    Ok(Started {
        pid,
        log: path,
        at,
        exit,
    })
}

#[cfg(unix)]
fn bridge() -> crate::Result<()> {
    let socket = super::control::connect_within(&rpc_path()?, std::time::Duration::from_secs(5))
        .context("local daemon disappeared before bridge attachment; retry the connection")?;
    let mut socket = authenticate_server(socket, unsafe { libc::geteuid() })?;
    let mut input = socket.try_clone()?;
    // The output owner exits on socket closure even while stdin has no data.
    std::thread::spawn(move || {
        let _ = copy_flushed(&mut std::io::stdin().lock(), &mut input);
        let _ = input.shutdown(std::net::Shutdown::Write);
    });
    copy_flushed(&mut socket, &mut std::io::stdout().lock())?;
    Ok(())
}

#[cfg(unix)]
fn authenticate_server(
    socket: std::os::unix::net::UnixStream,
    owner: libc::uid_t,
) -> crate::Result<std::os::unix::net::UnixStream> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    let _guard = runtime.enter();
    socket.set_nonblocking(true)?;
    let socket = tokio::net::UnixStream::from_std(socket)?;
    ensure!(
        socket.peer_cred()?.uid() == owner,
        "Local RPC server belongs to another user"
    );
    let socket = socket.into_std()?;
    socket.set_nonblocking(false)?;
    Ok(socket)
}

#[cfg(unix)]
fn copy_flushed(
    reader: &mut impl std::io::Read,
    writer: &mut impl std::io::Write,
) -> std::io::Result<()> {
    let mut bytes = [0; 32768];
    loop {
        let count = match reader.read(&mut bytes) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            return Ok(());
        }
        writer.write_all(&bytes[..count])?;
        // Interactive protocol bytes must be visible before the next input arrives.
        writer.flush()?;
    }
}

#[cfg(unix)]
pub fn listen() -> crate::Result<UnixListener> {
    // The control listener already holds exclusive daemon ownership.
    let path = rpc_path()?;
    if let Ok(metadata) = std::fs::symlink_metadata(&path) {
        use std::os::unix::fs::FileTypeExt;
        ensure!(
            metadata.file_type().is_socket(),
            "local RPC path is not a socket"
        );
        std::fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn bridge_authenticates_server_before_forwarding_bytes() {
        let (client, mut server) = std::os::unix::net::UnixStream::pair().unwrap();
        let owner = unsafe { libc::geteuid() };
        let error = authenticate_server(client, owner.wrapping_add(1)).unwrap_err();
        assert!(error.to_string().contains("another user"));
        assert_eq!(server.read(&mut [0; 1]).unwrap(), 0);

        let (client, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(authenticate_server(client, owner).is_ok());
    }
}
