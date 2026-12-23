pub mod runtime;
pub mod update_check;

use crate::assets::PROTOCOL_VERSION;
use crate::daemon::runtime::{
    ensure_private_dir, generate_token_hex, now_unix_secs, read_runtime, remove_runtime_if_pid,
    write_runtime_private, RuntimeInfo,
};
use crate::ws::protocol::{ClientFrame, ServerFrame};
use crate::ws::{RunningWsServer, WsServerConfig, DEFAULT_AUTH_TIMEOUT};
use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;

const PROBE_TIMEOUT: Duration = Duration::from_millis(400);
const SPAWN_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureOutput {
    pub port: u16,
    pub token: String,
    pub protocol_version: u32,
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

pub async fn ensure_daemon(
    coach_home: &Path,
    current_exe: &Path,
    idle_grace: Duration,
) -> Result<EnsureOutput> {
    // Fast warm path (no lock needed when a live daemon is already responding).
    if let Some(existing) = read_runtime(coach_home) {
        if existing.protocol_version == PROTOCOL_VERSION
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
        if existing.protocol_version == PROTOCOL_VERSION
            && probe_daemon(existing.port, &existing.token).await
        {
            return Ok(EnsureOutput {
                port: existing.port,
                token: existing.token,
                protocol_version: PROTOCOL_VERSION,
            });
        }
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
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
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
        let _ = tokio::signal::ctrl_c().await;
    }
}
