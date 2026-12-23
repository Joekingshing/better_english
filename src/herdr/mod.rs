pub mod install_js;
pub mod installer;
pub mod keys;
pub mod layout;

use crate::daemon::update_check::parse_semver;
use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub trait HerdrAppRunner {
    fn check_mod(&self, app_home: &Path, mod_dir: &Path) -> Result<()>;
    fn switch_layout_if_running(&self, app_home: &Path, layout_name: &str) -> bool;

    fn herdr_version(&self, _app_home: &Path) -> Option<String> {
        None
    }

    fn active_layout_if_running(&self, _app_home: &Path) -> Option<String> {
        None
    }
}

/// Extracts a normalized semver string (`"0.1.21"`) from `herdr-app --version` output.
pub fn parse_herdr_version(output: &str) -> Option<String> {
    for token in output.split_whitespace().rev() {
        let cleaned = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-');
        if let Some((maj, min, pat)) = parse_semver(cleaned) {
            return Some(format!("{maj}.{min}.{pat}"));
        }
    }
    None
}

/// Formats a UTC timestamp suitable for backup suffixes (`YYYYMMDDTHHMMSSZ`), e.g. `main-coach.bak-20261223T081500Z`.
pub fn format_backup_timestamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}{m:02}{d:02}T{hour:02}{minute:02}{second:02}Z")
}

pub fn now_backup_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_backup_timestamp(secs)
}

#[derive(Debug, Default, Clone)]
pub struct SystemHerdrAppRunner;

impl SystemHerdrAppRunner {
    pub fn find_binary() -> Result<PathBuf> {
        if let Some(explicit) = std::env::var_os("HERDR_APP_BIN").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(explicit));
        }

        if let Some(path_var) = std::env::var_os("PATH") {
            let candidates: &[&str] = if cfg!(windows) {
                &["herdr-app.exe", "herdr-app"]
            } else {
                &["herdr-app"]
            };
            for dir in std::env::split_paths(&path_var) {
                for name in candidates {
                    let candidate = dir.join(name);
                    if candidate.is_file() {
                        return Ok(candidate);
                    }
                }
            }
        }

        #[cfg(unix)]
        {
            if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
                let fallback = PathBuf::from(home).join(".local/bin/herdr-app");
                if fallback.is_file() {
                    return Ok(fallback);
                }
            }
        }

        #[cfg(windows)]
        {
            if let Some(local_app_data) =
                std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())
            {
                let base = PathBuf::from(local_app_data);
                for rel in ["Programs\\herdr-app\\herdr-app.exe", "herdr-app\\herdr-app.exe"] {
                    let fallback = base.join(rel);
                    if fallback.is_file() {
                        return Ok(fallback);
                    }
                }
            }
        }

        Err(anyhow!(
            "Could not locate `herdr-app` binary in PATH or default install locations"
        ))
    }
}

fn herdr_command(bin: &Path) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = Command::new(bin);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    {
        Command::new(bin)
    }
}

impl HerdrAppRunner for SystemHerdrAppRunner {
    fn check_mod(&self, app_home: &Path, mod_dir: &Path) -> Result<()> {
        let bin = Self::find_binary()?;
        let output = herdr_command(&bin)
            .arg("check")
            .arg(mod_dir)
            .env("HERDR_APP_HOME", app_home)
            .output()
            .with_context(|| {
                format!(
                    "execute `{} check {}`",
                    bin.display(),
                    mod_dir.display()
                )
            })?;

        if !output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(anyhow!(
                "herdr-app check failed for {} (exit {:?}):\n{}{}",
                mod_dir.display(),
                output.status.code(),
                stdout,
                stderr
            ));
        }

        Ok(())
    }

    fn switch_layout_if_running(&self, app_home: &Path, layout_name: &str) -> bool {
        #[cfg(unix)]
        if !app_home.join("herdr-app.sock").exists() {
            return false;
        }

        let Ok(bin) = Self::find_binary() else {
            return false;
        };
        let payload = serde_json::json!({ "name": layout_name }).to_string();
        match herdr_command(&bin)
            .args(["do", "layout.switch", &payload])
            .env("HERDR_APP_HOME", app_home)
            .output()
        {
            Ok(out) => out.status.success(),
            Err(_) => false,
        }
    }

    fn herdr_version(&self, app_home: &Path) -> Option<String> {
        let bin = Self::find_binary().ok()?;
        let output = herdr_command(&bin)
            .arg("--version")
            .env("HERDR_APP_HOME", app_home)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_herdr_version(&stdout).or_else(|| {
            let stderr = String::from_utf8_lossy(&output.stderr);
            parse_herdr_version(&stderr)
        })
    }

    fn active_layout_if_running(&self, app_home: &Path) -> Option<String> {
        #[cfg(unix)]
        if !app_home.join("herdr-app.sock").exists() {
            return None;
        }

        let bin = Self::find_binary().ok()?;
        let output = herdr_command(&bin)
            .arg("status")
            .env("HERDR_APP_HOME", app_home)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
        parsed
            .get("layout")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    }
}
