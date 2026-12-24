pub mod runtime;
pub mod update_check;

use crate::assets::{DAEMON_VERSION, PROTOCOL_VERSION};
use crate::config::resolve_app_home;
use crate::daemon::runtime::{
    ensure_private_dir, generate_token_hex, now_unix_secs, read_runtime, remove_runtime_if_pid,
    write_runtime_private, RuntimeInfo,
};
use crate::herdr::installer::auto_sync_on_startup;
use crate::herdr::SystemHerdrAppRunner;
use crate::ws::protocol::{ClientFrame, ServerFrame};
use crate::ws::{RunningWsServer, WsServerConfig, DEFAULT_AUTH_TIMEOUT};
use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::{self, Message};

const PROBE_TIMEOUT: Duration = Duration::from_millis(400);
const SPAWN_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureOutput {
    pub port: u16,
    pub token: String,
    pub protocol_version: u32,
}

/// Zero-runtime synchronous WebSocket auth probe used on the warm `ensure` fast path
/// so warm calls avoid `tokio` runtime startup/teardown overhead (< 10 ms target).
pub fn probe_daemon_sync(port: u16, token: &str) -> bool {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let Ok(stream) = TcpStream::connect_timeout(&addr, PROBE_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(PROBE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(PROBE_TIMEOUT));

    let url = format!("ws://127.0.0.1:{port}");
    let Ok((mut ws, _)) = tungstenite::client(url, stream) else {
        return false;
    };
    let Ok(auth) = serde_json::to_string(&ClientFrame::Auth {
        token: token.to_string(),
        protocol_version: PROTOCOL_VERSION,
        client: "herdr-coach-ensure".to_string(),
    }) else {
        return false;
    };
    if ws.send(Message::Text(auth.into())).is_err() {
        return false;
    }
    let Ok(reply) = ws.read() else {
        return false;
    };
    let Ok(text) = reply.into_text() else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<ServerFrame>(&text) else {
        return false;
    };
    matches!(parsed, ServerFrame::AuthOk { .. })
}

/// Fast synchronous warm-path check for `herdr-coach ensure`: returns immediately without
/// building a `tokio` runtime when a matching Companion Daemon is already alive.
pub fn try_ensure_warm_sync(coach_home: &Path) -> Option<EnsureOutput> {
    let existing = read_runtime(coach_home)?;
    if runtime_matches_current(&existing) && probe_daemon_sync(existing.port, &existing.token) {
        Some(EnsureOutput {
            port: existing.port,
            token: existing.token,
            protocol_version: PROTOCOL_VERSION,
        })
    } else {
        None
    }
}

pub async fn probe_daemon(port: u16, token: &str) -> bool {
    let url = format!("ws://127.0.0.1:{port}");
    let fut = async {
        let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.ok()?;
        let auth = serde_json::to_string(&ClientFrame::Auth {
            token: token.to_string(),
            protocol_version: PROTOCOL_VERSION,
            client: "herdr-coach-ensure".to_string(),
        })
        .ok()?;
        ws.send(Message::Text(auth.into())).await.ok()?;
        let reply = ws.next().await?.ok()?;
        let text = reply.into_text().ok()?;
        let parsed: ServerFrame = serde_json::from_str(&text).ok()?;
        let _ = ws.close(None).await;
        matches!(parsed, ServerFrame::AuthOk { .. })
            .then_some(())
    };

    tokio::time::timeout(PROBE_TIMEOUT, fut)
        .await
        .ok()
        .flatten()
        .is_some()
}

fn runtime_matches_current(info: &RuntimeInfo) -> bool {
    info.protocol_version == PROTOCOL_VERSION
        && info.daemon_version.as_deref().unwrap_or(DAEMON_VERSION) == DAEMON_VERSION
}

pub async fn ensure_daemon(
    coach_home: &Path,
    current_exe: &Path,
    idle_grace: Duration,
) -> Result<EnsureOutput> {
    // Fast warm path (no lock needed when a live, matching daemon is already responding).
    if let Some(existing) = read_runtime(coach_home) {
        if runtime_matches_current(&existing)
            && probe_daemon(existing.port, &existing.token).await
        {
            return Ok(EnsureOutput {
                port: existing.port,
                token: existing.token,
                protocol_version: PROTOCOL_VERSION,
            });
        }
    }

    ensure_private_dir(coach_home)?;
    let lock_path = coach_home.join("ensure.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open ensure lock {}", lock_path.display()))?;
    lock_file
        .lock()
        .with_context(|| format!("lock {}", lock_path.display()))?;

    // Re-check under lock in case another Herdr window just spawned the daemon.
    if let Some(existing) = read_runtime(coach_home) {
        if runtime_matches_current(&existing)
            && probe_daemon(existing.port, &existing.token).await
        {
            return Ok(EnsureOutput {
                port: existing.port,
                token: existing.token,
                protocol_version: PROTOCOL_VERSION,
            });
        }
        // An older version / protocol daemon is still running (e.g. right after `brew upgrade`);
        // stop it cleanly before booting the upgraded binary.
        let _ = stop_running_daemon(coach_home).await;
    }

    let child_pid = spawn_detached_daemon(current_exe, coach_home, idle_grace)?;

    let deadline = Instant::now() + SPAWN_WAIT_TIMEOUT;
    while Instant::now() < deadline {
        if let Some(info) = read_runtime(coach_home) {
            if info.pid == child_pid
                && info.protocol_version == PROTOCOL_VERSION
                && probe_daemon(info.port, &info.token).await
            {
                return Ok(EnsureOutput {
                    port: info.port,
                    token: info.token,
                    protocol_version: PROTOCOL_VERSION,
                });
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    Err(anyhow!(
        "Timed out waiting for Companion Daemon (pid {child_pid}) to start"
    ))
}

fn spawn_detached_daemon(
    current_exe: &Path,
    coach_home: &Path,
    idle_grace: Duration,
) -> Result<u32> {
    let mut cmd = Command::new(current_exe);
    cmd.arg("daemon")
        .arg("--coach-home")
        .arg(coach_home)
        .arg("--idle-grace-ms")
        .arg(idle_grace.as_millis().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Safety: `setsid()` is async-signal-safe and detaches the daemon into its
        // own session so Herdr's `exec()` never waits on child handles or process groups.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Clear inherit flags on our caller-provided stdio pipes so the detached
        // daemon never keeps parent `exec()` / `spawnSync()` / `Command::output()`
        // stdout/stderr pipes open until `idle_grace` elapses.
        disable_windows_std_handle_inherit();
        // Per Win32 docs, CREATE_NO_WINDOW is ignored with DETACHED_PROCESS; pair
        // DETACHED_PROCESS with CREATE_NEW_PROCESS_GROUP so console events cannot
        // terminate the background daemon.
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    let child = cmd.spawn().with_context(|| {
        format!(
            "spawn detached Companion Daemon from {}",
            current_exe.display()
        )
    })?;
    Ok(child.id())
}

pub async fn run_daemon(
    coach_home: &Path,
    auth_timeout: Duration,
    idle_grace: Duration,
) -> Result<()> {
    // Cold daemon startup auto-sync for Herdr upgrades and `herdr-coach` binary upgrades
    // (never runs synchronously on warm `ensure` calls).
    if let (Ok(app_home), Ok(current_exe)) = (resolve_app_home(), std::env::current_exe()) {
        let coach_home_sync = coach_home.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || {
            let runner = SystemHerdrAppRunner;
            let _ = auto_sync_on_startup(&app_home, &coach_home_sync, &current_exe, &runner);
        })
        .await;
    }

    let token = generate_token_hex()?;
    let server = RunningWsServer::start_daemon(WsServerConfig {
        token: token.clone(),
        coach_home: coach_home.to_path_buf(),
        auth_timeout,
        idle_grace,
    })
    .await?;

    let my_pid = std::process::id();
    let info = RuntimeInfo {
        pid: my_pid,
        port: server.addr.port(),
        token,
        protocol_version: PROTOCOL_VERSION,
        started_at: now_unix_secs(),
        daemon_version: Some(DAEMON_VERSION.to_string()),
    };
    write_runtime_private(coach_home, &info)?;

    let shutdown_tx = server.shutdown_tx.clone();
    tokio::spawn(async move {
        wait_for_termination_signal().await;
        let _ = shutdown_tx.send(true);
    });

    let res = server.handle.await.context("daemon server task panicked")?;
    remove_runtime_if_pid(coach_home, my_pid);
    res
}

pub fn default_auth_timeout() -> Duration {
    DEFAULT_AUTH_TIMEOUT
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonCircuitReset {
    NotRunning,
    Reset { was_open: bool },
    Unreachable(String),
}

/// Connects to a currently running Companion Daemon recorded in `<coachHome>/runtime.json`,
/// authenticates, and sends `provider.reset_circuit_breaker` so `herdr-coach doctor` clears
/// an open ACP circuit breaker cleanly.
pub async fn reset_daemon_circuit_breaker(coach_home: &Path) -> DaemonCircuitReset {
    let Some(info) = read_runtime(coach_home) else {
        return DaemonCircuitReset::NotRunning;
    };
    let url = format!("ws://127.0.0.1:{}", info.port);
    let fut = async {
        let (mut ws, _) = match tokio_tungstenite::connect_async(&url).await {
            Ok(conn) => conn,
            Err(_) => return DaemonCircuitReset::NotRunning,
        };
        let auth = match serde_json::to_string(&ClientFrame::Auth {
            token: info.token.clone(),
            protocol_version: PROTOCOL_VERSION,
            client: "herdr-coach-doctor".to_string(),
        }) {
            Ok(s) => s,
            Err(err) => return DaemonCircuitReset::Unreachable(err.to_string()),
        };
        if let Err(err) = ws.send(Message::Text(auth.into())).await {
            return DaemonCircuitReset::Unreachable(format!("send auth frame failed: {err}"));
        }
        let Some(Ok(reply)) = ws.next().await else {
            return DaemonCircuitReset::Unreachable("daemon closed before auth reply".to_string());
        };
        let Ok(text) = reply.into_text() else {
            return DaemonCircuitReset::Unreachable("non-text auth reply from daemon".to_string());
        };
        match serde_json::from_str::<ServerFrame>(&text) {
            Ok(ServerFrame::AuthOk { .. }) => {}
            Ok(ServerFrame::AuthError { message, .. }) => {
                let _ = ws.close(None).await;
                return DaemonCircuitReset::Unreachable(message);
            }
            _ => {
                let _ = ws.close(None).await;
                return DaemonCircuitReset::Unreachable("unexpected auth response".to_string());
            }
        }

        let reset = serde_json::to_string(&ClientFrame::ProviderResetCircuitBreaker)
            .expect("ProviderResetCircuitBreaker serializes");
        if let Err(err) = ws.send(Message::Text(reset.into())).await {
            return DaemonCircuitReset::Unreachable(format!("send reset frame failed: {err}"));
        }

        while let Some(Ok(msg)) = ws.next().await {
            let Ok(text) = msg.into_text() else {
                continue;
            };
            if let Ok(ServerFrame::ProviderCircuitBreakerReset { was_open }) =
                serde_json::from_str::<ServerFrame>(&text)
            {
                let _ = ws.close(None).await;
                return DaemonCircuitReset::Reset { was_open };
            }
        }

        DaemonCircuitReset::Unreachable("daemon closed before reset confirmation".to_string())
    };

    match tokio::time::timeout(Duration::from_secs(2), fut).await {
        Ok(res) => res,
        Err(_) => DaemonCircuitReset::Unreachable("timed out contacting running daemon".to_string()),
    }
}

/// Gracefully stops the Companion Daemon recorded in `<coachHome>/runtime.json`
/// after proving via `probe_daemon` that the port/token belong to our live daemon.
pub async fn stop_running_daemon(coach_home: &Path) -> bool {
    let Some(info) = read_runtime(coach_home) else {
        return false;
    };
    if !probe_daemon(info.port, &info.token).await {
        // Stale runtime.json; clean up without signalling any recycled PID.
        remove_runtime_if_pid(coach_home, info.pid);
        return false;
    }

    #[cfg(unix)]
    {
        if let Ok(pid) = libc::pid_t::try_from(info.pid) {
            unsafe {
                let _ = libc::kill(pid, libc::SIGTERM);
            }
        }
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, TerminateProcess, PROCESS_TERMINATE,
        };
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, 0, info.pid);
            if !handle.is_null() {
                let _ = TerminateProcess(handle, 0);
                let _ = CloseHandle(handle);
            }
        }
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if read_runtime(coach_home).is_none_or(|r| r.pid != info.pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    remove_runtime_if_pid(coach_home, info.pid);
    true
}

#[cfg(windows)]
pub(crate) fn disable_windows_std_handle_inherit() {
    use windows_sys::Win32::Foundation::{
        SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for std_handle in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            let handle = GetStdHandle(std_handle);
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                let _ = SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

async fn wait_for_termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        // Detached consoleless Windows processes can fail to register a Ctrl-C handler;
        // never treat that error as a shutdown request.
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}
