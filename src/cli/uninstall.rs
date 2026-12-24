use crate::cli::install::is_interactive_stdin;
use crate::cli::update::is_homebrew_install;
use crate::config::state::PersistedState;
use crate::config::{resolve_app_home, resolve_coach_home};
use crate::daemon::stop_running_daemon;
use crate::herdr::keys::remove_keys_uninstall;
use crate::herdr::layout::sha256_hex;
use crate::herdr::{HerdrAppRunner, SystemHerdrAppRunner};
use anyhow::{Context, Result};
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

/// Removes `target_dir` from a semicolon-delimited Windows `PATH` string
/// (case-insensitive and trailing-slash-insensitive). Returns `Some(updated)` only
/// when at least one entry was removed.
pub fn remove_dir_from_windows_path(path_env: &str, target_dir: &str) -> Option<String> {
    let normalize = |s: &str| -> String {
        s.trim()
            .trim_matches('"')
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };

    let target_norm = normalize(target_dir);
    if target_norm.is_empty() {
        return None;
    }

    let mut kept = Vec::new();
    let mut removed_any = false;
    for entry in path_env.split(';') {
        if entry.trim().is_empty() {
            continue;
        }
        if normalize(entry) == target_norm {
            removed_any = true;
        } else {
            kept.push(entry);
        }
    }

    if removed_any {
        Some(kept.join(";"))
    } else {
        None
    }
}

fn default_script_install_binary() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
        Some(PathBuf::from(home).join(".local/bin/herdr-coach"))
    }

    #[cfg(windows)]
    {
        let local_app_data = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())?;
        Some(
            PathBuf::from(local_app_data)
                .join("Programs")
                .join("herdr-coach")
                .join("herdr-coach.exe"),
        )
    }

    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    #[cfg(windows)]
    {
        let norm = |p: &Path| {
            crate::herdr::install_js::strip_windows_verbatim(&p.to_string_lossy())
                .replace('/', "\\")
                .to_ascii_lowercase()
        };
        norm(a) == norm(b)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Resolves the script-installed binary path for cleanup during uninstall.
/// Only removes a script-installed binary (and Windows user `PATH`) when either:
/// - `HERDR_COACH_INSTALL_BIN` is explicitly set (sandboxed tests / CI), OR
/// - `current_exe` matches the default script-install location (`~/.local/bin/herdr-coach`
///   or `%LOCALAPPDATA%\Programs\herdr-coach\herdr-coach.exe`) and is not a Homebrew install.
///
/// This ensures sandboxed cargo runs and Homebrew uninstalls never touch an unrelated host binary.
pub fn resolve_script_install_binary_for_exe(current_exe: Option<&Path>) -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("HERDR_COACH_INSTALL_BIN").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(explicit));
    }

    let exe = current_exe?;
    if is_homebrew_install(exe) {
        return None;
    }
    let default_bin = default_script_install_binary()?;
    paths_match(exe, &default_bin).then_some(default_bin)
}

pub fn resolve_script_install_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    resolve_script_install_binary_for_exe(exe.as_deref())
}

pub fn cmd_uninstall(purge: bool, yes: bool) -> Result<()> {
    let app_home = resolve_app_home()?;
    let coach_home = resolve_coach_home()?;
    let current_exe = std::env::current_exe().ok();
    let runner = SystemHerdrAppRunner;

    // 1. Switch Herdr away from `main-coach` if it is currently active.
    if runner.active_layout_if_running(&app_home).as_deref() == Some("main-coach")
        && runner.switch_layout_if_running(&app_home, "main")
    {
        println!("Switched active Herdr window from \"main-coach\" back to \"main\".");
    }

    // 2. Gracefully stop any running Companion Daemon before removing mods/files.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    if rt.block_on(stop_running_daemon(&coach_home)) {
        println!("Stopped running Companion Daemon.");
    }

    // 3. Remove both Herdr mods (`coach-composer` and `coach-lookup`).
    let mods_dir = app_home.join("mods");
    for mod_name in ["coach-composer", "coach-lookup"] {
        let dir = mods_dir.join(mod_name);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)
                .with_context(|| format!("remove mod directory {}", dir.display()))?;
            println!("Removed mod {}.", dir.display());
        }
    }

    // 4. Delete unedited `main-coach.json`; preserve user-edited layout with a clear notice.
    let state = PersistedState::load(&coach_home);
    let main_coach_path = app_home.join("layouts").join("main-coach.json");
    if main_coach_path.is_file() {
        let bytes = std::fs::read(&main_coach_path)
            .with_context(|| format!("read {}", main_coach_path.display()))?;
        let actual_hash = sha256_hex(&bytes);
        if state.main_coach_hash.as_deref() == Some(actual_hash.as_str()) {
            std::fs::remove_file(&main_coach_path)
                .with_context(|| format!("remove {}", main_coach_path.display()))?;
            println!("Removed unedited layout {}.", main_coach_path.display());
        } else {
            println!(
                "Preserved user-edited layout at {} (delete manually if no longer needed).",
                main_coach_path.display()
            );
        }
    }

    // 5. Prompt before removing our `keys.json` bindings (or remove directly with --yes).
    let interactive = is_interactive_stdin();
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    let keys_report = remove_keys_uninstall(&app_home, interactive, yes, &mut reader, &mut writer)?;
    drop(writer);
    drop(reader);

    if keys_report.removed {
        if let Some(bak) = keys_report.backup_path {
            println!("Backed up keys.json to {}.", bak.display());
        }
        println!("Removed Herdr Coach bindings from keys.json.");
    } else if !keys_report.found_bindings.is_empty() {
        println!(
            "Preserved Herdr Coach bindings in keys.json (harmless once mods are removed; pass --yes to remove)."
        );
    }

    // 6. Remove script-installed binary and Windows user PATH entry ONLY when running from
    //    the script-installed binary itself (or explicitly overridden via HERDR_COACH_INSTALL_BIN).
    if current_exe.as_deref().is_some_and(is_homebrew_install) {
        println!(
            "Note: herdr-coach is installed via Homebrew; run `brew uninstall herdr-coach` to remove the binary."
        );
    }
    if let Some(script_bin) = resolve_script_install_binary_for_exe(current_exe.as_deref()) {
        cleanup_script_install(&script_bin)?;
    }

    // 7. Retain ~/.config/herdr-coach/ unless --purge is passed.
    if purge {
        if coach_home.exists() {
            std::fs::remove_dir_all(&coach_home)
                .with_context(|| format!("purge {}", coach_home.display()))?;
            println!("Purged configuration and credentials directory {}.", coach_home.display());
        }
    } else {
        // Clear install tracking fields in state.json while retaining user config/secrets/UI preferences,
        // so `doctor` does not falsely diagnose a post-uninstall state as `brew uninstall --zap herdr-app`.
        if coach_home.join("state.json").is_file() {
            let mut updated_state = PersistedState::load(&coach_home);
            updated_state.main_coach_hash = None;
            updated_state.synced_herdr_version = None;
            updated_state.synced_coach_version = None;
            updated_state.sync_needed = false;
            let _ = updated_state.save(&coach_home);
        }
        if coach_home.exists() {
            println!(
                "Retained configuration directory {} (pass --purge to remove config.toml and secrets.toml).",
                coach_home.display()
            );
        }
    }

    Ok(())
}

fn cleanup_script_install(script_bin: &Path) -> Result<()> {
    if is_homebrew_install(script_bin) {
        return Ok(());
    }

    #[cfg(windows)]
    {
        if let Some(bin_dir) = script_bin.parent() {
            match remove_windows_user_path_entry(bin_dir) {
                Ok(true) => {
                    println!(
                        "Removed {} from Windows user PATH.",
                        bin_dir.display()
                    );
                }
                Ok(false) => {}
                Err(err) => {
                    eprintln!(
                        "Warning: could not remove {} from Windows user PATH: {err}",
                        bin_dir.display()
                    );
                }
            }

            let old_bin = bin_dir.join("herdr-coach.exe.old");
            let _ = std::fs::remove_file(&old_bin);
        }

        if script_bin.exists() {
            match std::fs::remove_file(script_bin) {
                Ok(()) => {
                    println!("Removed script-installed binary {}.", script_bin.display());
                    if let Some(dir) = script_bin.parent() {
                        let _ = std::fs::remove_dir(dir);
                    }
                }
                Err(_) => {
                    // Running executable on Windows cannot unlink itself directly;
                    // schedule a detached cleanup right after exit.
                    schedule_windows_deferred_delete(script_bin);
                    println!(
                        "Scheduled removal of script-installed binary {} upon exit.",
                        script_bin.display()
                    );
                }
            }
        }
    }

    #[cfg(not(windows))]
    {
        if script_bin.exists() || script_bin.symlink_metadata().is_ok() {
            std::fs::remove_file(script_bin).with_context(|| {
                format!("remove script-installed binary {}", script_bin.display())
            })?;
            println!("Removed script-installed binary {}.", script_bin.display());
        }
    }

    Ok(())
}

#[cfg(windows)]
fn remove_windows_user_path_entry(target_dir: &Path) -> Result<bool> {
    use anyhow::anyhow;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
    };

    let subkey: Vec<u16> = "Environment\0".encode_utf16().collect();
    let value_name: Vec<u16> = "Path\0".encode_utf16().collect();
    let mut hkey: HKEY = null_mut();

    let open_status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_READ | KEY_WRITE,
            &mut hkey,
        )
    };
    if open_status != ERROR_SUCCESS {
        return Err(anyhow!("RegOpenKeyExW(HKCU\\Environment) failed ({open_status})"));
    }

    let result = (|| -> Result<bool> {
        let mut reg_type: REG_VALUE_TYPE = 0;
        let mut buf_len: u32 = 0;
        let size_status = unsafe {
            RegQueryValueExW(
                hkey,
                value_name.as_ptr(),
                null(),
                &mut reg_type,
                null_mut(),
                &mut buf_len,
            )
        };
        if size_status != ERROR_SUCCESS || buf_len == 0 {
            return Ok(false);
        }
        if reg_type != REG_SZ && reg_type != REG_EXPAND_SZ {
            return Ok(false);
        }

        let mut buf = vec![0u8; buf_len as usize];
        let query_status = unsafe {
            RegQueryValueExW(
                hkey,
                value_name.as_ptr(),
                null(),
                &mut reg_type,
                buf.as_mut_ptr(),
                &mut buf_len,
            )
        };
        if query_status != ERROR_SUCCESS {
            return Err(anyhow!("RegQueryValueExW(Path) failed ({query_status})"));
        }

        let wide_len = (buf_len as usize) / 2;
        let mut wide = Vec::with_capacity(wide_len);
        for chunk in buf[..wide_len * 2].chunks_exact(2) {
            wide.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        while wide.last() == Some(&0) {
            wide.pop();
        }
        let current_path = String::from_utf16_lossy(&wide);
        let target_str = target_dir.to_string_lossy();
        let Some(updated_path) = remove_dir_from_windows_path(&current_path, &target_str) else {
            return Ok(false);
        };

        let updated_wide: Vec<u16> = std::ffi::OsStr::new(&updated_path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut updated_bytes = Vec::with_capacity(updated_wide.len() * 2);
        for unit in updated_wide {
            updated_bytes.extend_from_slice(&unit.to_le_bytes());
        }

        let cb_data = u32::try_from(updated_bytes.len())
            .map_err(|_| anyhow!("updated PATH exceeds registry value size limit"))?;
        let set_status = unsafe {
            RegSetValueExW(
                hkey,
                value_name.as_ptr(),
                0,
                reg_type,
                updated_bytes.as_ptr(),
                cb_data,
            )
        };
        if set_status != ERROR_SUCCESS {
            return Err(anyhow!("RegSetValueExW(Path) failed ({set_status})"));
        }

        let env_wide: Vec<u16> = "Environment\0".encode_utf16().collect();
        let mut msg_result: usize = 0;
        unsafe {
            let _ = SendMessageTimeoutW(
                HWND_BROADCAST,
                WM_SETTINGCHANGE,
                0,
                env_wide.as_ptr() as isize,
                SMTO_ABORTIFHUNG,
                1000,
                &mut msg_result,
            );
        }

        Ok(true)
    })();

    unsafe {
        let _ = RegCloseKey(hkey);
    }

    result
}

#[cfg(windows)]
fn schedule_windows_deferred_delete(script_bin: &Path) {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    crate::daemon::disable_windows_std_handle_inherit();
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    let bin_str = script_bin.display().to_string();
    let dir_str = script_bin
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let cmd_line = if dir_str.is_empty() {
        format!("ping 127.0.0.1 -n 2 >NUL & del /F /Q \"{bin_str}\"")
    } else {
        format!("ping 127.0.0.1 -n 2 >NUL & del /F /Q \"{bin_str}\" & rmdir \"{dir_str}\"")
    };

    let _ = Command::new("cmd.exe")
        .args(["/C", &cmd_line])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_windows_user_path_entry_case_and_slash_insensitively() {
        let before = r"C:\Windows\System32;C:\Users\Dev\AppData\Local\Programs\herdr-coach\;C:\Tools";
        let after = remove_dir_from_windows_path(
            before,
            r"c:\users\dev\appdata\local\programs\herdr-coach",
        )
        .unwrap();
        assert_eq!(after, r"C:\Windows\System32;C:\Tools");

        assert_eq!(
            remove_dir_from_windows_path(r"C:\Windows\System32;C:\Tools", r"C:\Other"),
            None
        );
    }
}
