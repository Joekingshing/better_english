use crate::config::resolve_coach_home;
use crate::daemon::{default_auth_timeout, ensure_daemon, run_daemon, try_ensure_warm_sync};
use crate::ws::DEFAULT_IDLE_GRACE;
use anyhow::{Context, Result};
use std::path::PathBuf;
use std::time::Duration;

pub fn cmd_ensure(idle_grace_ms: Option<u64>) -> Result<()> {
    let coach_home = resolve_coach_home()?;

    // Fast synchronous warm path (< 10 ms): probe running daemon FIRST without spawning
    // `herdr-app --version` or even constructing a Tokio runtime.
    if let Some(out) = try_ensure_warm_sync(&coach_home) {
        println!("{}", serde_json::to_string(&out)?);
        return Ok(());
    }

    // Cold path: start detached daemon (which performs Herdr-version and coach-version auto-sync).
    let current_exe = std::env::current_exe().context("resolve current executable path")?;
    let idle_grace = idle_grace_ms
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_IDLE_GRACE);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let out = rt.block_on(ensure_daemon(&coach_home, &current_exe, idle_grace))?;
    println!("{}", serde_json::to_string(&out)?);
    Ok(())
}

pub fn cmd_daemon(coach_home: Option<PathBuf>, idle_grace_ms: Option<u64>) -> Result<()> {
    let coach_home = match coach_home {
        Some(p) => p,
        None => resolve_coach_home()?,
    };
    let idle_grace = idle_grace_ms
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_IDLE_GRACE);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_daemon(&coach_home, default_auth_timeout(), idle_grace))
}
