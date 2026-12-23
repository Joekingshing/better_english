pub mod coach_config;
pub mod secrets;
pub mod state;
pub mod watcher;

use anyhow::{anyhow, Result};
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

fn non_empty_os(val: Option<&OsStr>) -> Option<&OsStr> {
    val.filter(|v| !v.is_empty())
}

pub fn current_home_dir() -> Option<OsString> {
    if let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(h);
    }
    if let Some(h) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Some(h);
    }
    match (
        std::env::var_os("HOMEDRIVE").filter(|v| !v.is_empty()),
        std::env::var_os("HOMEPATH").filter(|v| !v.is_empty()),
    ) {
        (Some(mut drive), Some(path)) => {
            drive.push(path);
            Some(drive)
        }
        _ => None,
    }
}

fn resolve_home_dir_from(
    env_override: Option<&OsStr>,
    xdg_config_home: Option<&OsStr>,
    home_dir: Option<&OsStr>,
    app_subdir: &str,
) -> Result<PathBuf> {
    if let Some(explicit) = non_empty_os(env_override) {
        return Ok(PathBuf::from(explicit));
    }
    if let Some(xdg) = non_empty_os(xdg_config_home) {
        return Ok(PathBuf::from(xdg).join(app_subdir));
    }
    if let Some(home) = non_empty_os(home_dir) {
        return Ok(PathBuf::from(home).join(".config").join(app_subdir));
    }
    Err(anyhow!(
        "Could not resolve home directory (HOME / USERPROFILE not set)"
    ))
}

/// Resolves `<appHome>` via `$HERDR_APP_HOME` > `$XDG_CONFIG_HOME/herdr-app` > `~/.config/herdr-app`.
pub fn resolve_app_home_from(
    herdr_app_home: Option<&OsStr>,
    xdg_config_home: Option<&OsStr>,
    home_dir: Option<&OsStr>,
) -> Result<PathBuf> {
    resolve_home_dir_from(herdr_app_home, xdg_config_home, home_dir, "herdr-app")
}

/// Resolves `<appHome>` from the current process environment.
pub fn resolve_app_home() -> Result<PathBuf> {
    let herdr_app_home = std::env::var_os("HERDR_APP_HOME");
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    let home = current_home_dir();
    resolve_app_home_from(herdr_app_home.as_deref(), xdg.as_deref(), home.as_deref())
}

/// Resolves `<coachHome>` via `$HERDR_COACH_HOME` > `$XDG_CONFIG_HOME/herdr-coach` > `~/.config/herdr-coach`.
pub fn resolve_coach_home_from(
    herdr_coach_home: Option<&OsStr>,
    xdg_config_home: Option<&OsStr>,
    home_dir: Option<&OsStr>,
) -> Result<PathBuf> {
    resolve_home_dir_from(herdr_coach_home, xdg_config_home, home_dir, "herdr-coach")
}

/// Resolves `<coachHome>` from the current process environment.
pub fn resolve_coach_home() -> Result<PathBuf> {
    let herdr_coach_home = std::env::var_os("HERDR_COACH_HOME");
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    let home = current_home_dir();
    resolve_coach_home_from(herdr_coach_home.as_deref(), xdg.as_deref(), home.as_deref())
}
