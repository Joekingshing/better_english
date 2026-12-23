pub mod install_js;
pub mod installer;
pub mod layout;

use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub trait HerdrAppRunner {
    fn check_mod(&self, app_home: &Path, mod_dir: &Path) -> Result<()>;
    fn switch_layout_if_running(&self, app_home: &Path, layout_name: &str) -> bool;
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
                let fallback = PathBuf::from(local_app_data).join("herdr-app\\herdr-app.exe");
                if fallback.is_file() {
                    return Ok(fallback);
                }
            }
        }

        Err(anyhow!(
            "Could not locate `herdr-app` binary in PATH or default install locations"
        ))
    }
}

impl HerdrAppRunner for SystemHerdrAppRunner {
    fn check_mod(&self, app_home: &Path, mod_dir: &Path) -> Result<()> {
        let bin = Self::find_binary()?;
        let output = Command::new(&bin)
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
        match Command::new(&bin)
            .args(["do", "layout.switch", &payload])
            .env("HERDR_APP_HOME", app_home)
            .output()
        {
            Ok(out) => out.status.success(),
            Err(_) => false,
        }
    }
}
