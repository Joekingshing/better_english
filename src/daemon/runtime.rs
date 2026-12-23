use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeInfo {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub protocol_version: u32,
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_version: Option<String>,
}

pub fn runtime_path(coach_home: &Path) -> PathBuf {
    coach_home.join("runtime.json")
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn generate_token_hex() -> Result<String> {
    let mut buf = [0u8; 32];
    getrandom::getrandom(&mut buf).map_err(|e| anyhow::anyhow!("getrandom failed: {e}"))?;
    let mut out = String::with_capacity(64);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        if !dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .with_context(|| format!("create directory {}", dir.display()))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("create directory {}", dir.display()))?;
        Ok(())
    }
}

fn temp_sibling_path(dir: &Path, prefix: &str) -> PathBuf {
    let mut nonce = [0u8; 4];
    let _ = getrandom::getrandom(&mut nonce);
    dir.join(format!(
        "{prefix}.tmp.{}.{:02x}{:02x}{:02x}{:02x}",
        std::process::id(),
        nonce[0],
        nonce[1],
        nonce[2],
        nonce[3]
    ))
}

/// Atomically writes `payload` to `final_path` via a nonce-suffixed sibling temp file
/// and `fs::rename`, creating parent directories as needed and cleaning up on failure.
pub fn atomic_write_file(final_path: &Path, payload: &[u8]) -> Result<()> {
    let parent = final_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("{} has no parent directory", final_path.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create directory {}", parent.display()))?;
    let prefix = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path = temp_sibling_path(parent, &format!(".{prefix}"));
    std::fs::write(&tmp_path, payload)
        .with_context(|| format!("write temp file {}", tmp_path.display()))?;
    if let Err(err) = std::fs::rename(&tmp_path, final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err)
            .with_context(|| format!("atomically replace {}", final_path.display()));
    }
    Ok(())
}

/// Atomically writes `payload` into `final_path` with strict user-only permissions
/// (`0600` on Unix; protected user-only NTFS DACL on Windows), staging the temp file
/// inside `stage_dir` (which may differ from `final_path`'s parent when `final_path`
/// lives inside an isolated directory like `acp-cwd/`).
pub fn atomic_write_private_file(
    stage_dir: &Path,
    final_path: &Path,
    tmp_prefix: &str,
    payload: &[u8],
) -> Result<()> {
    ensure_private_dir(stage_dir)?;
    let tmp_path = temp_sibling_path(stage_dir, tmp_prefix);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .with_context(|| format!("create temp private file {}", tmp_path.display()))?;
        file.write_all(payload)?;
        file.sync_all()?;
        // Enforce 0600 explicitly regardless of process umask.
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
    }

    #[cfg(windows)]
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .with_context(|| format!("create temp private file {}", tmp_path.display()))?;
        file.write_all(payload)?;
        file.sync_all()?;
        drop(file);
        apply_windows_user_only_acl(&tmp_path)?;
    }

    #[cfg(not(any(unix, windows)))]
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(payload)?;
        file.sync_all()?;
    }

    if let Err(err) = std::fs::rename(&tmp_path, final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "atomically install private file at {}",
                final_path.display()
            )
        });
    }

    Ok(())
}

pub fn write_private_file(dir: &Path, filename: &str, payload: &[u8]) -> Result<()> {
    atomic_write_private_file(dir, &dir.join(filename), filename, payload)
}

pub fn write_runtime_private(coach_home: &Path, info: &RuntimeInfo) -> Result<()> {
    let payload = serde_json::to_vec_pretty(info)?;
    write_private_file(coach_home, "runtime.json", &payload)
}

pub fn read_runtime(coach_home: &Path) -> Option<RuntimeInfo> {
    let raw = std::fs::read_to_string(runtime_path(coach_home)).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn remove_runtime_if_pid(coach_home: &Path, expected_pid: u32) {
    if let Some(info) = read_runtime(coach_home) {
        if info.pid == expected_pid {
            let _ = std::fs::remove_file(runtime_path(coach_home));
        }
    }
}

#[cfg(windows)]
fn apply_windows_user_only_acl(path: &Path) -> Result<()> {
    use anyhow::anyhow;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SetNamedSecurityInfoW, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetSecurityDescriptorDacl, GetTokenInformation, TokenUser, ACL, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(anyhow!(
                "OpenProcessToken failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let mut needed: u32 = 0;
        GetTokenInformation(token, TokenUser, null_mut(), 0, &mut needed);
        if needed == 0 {
            CloseHandle(token);
            return Err(anyhow!(
                "GetTokenInformation size query failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast::<c_void>(),
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            return Err(anyhow!(
                "GetTokenInformation failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let token_user = std::ptr::read_unaligned(buf.as_ptr().cast::<TOKEN_USER>());
        let mut sid_wide: *mut u16 = null_mut();
        if ConvertSidToStringSidW(token_user.User.Sid, &mut sid_wide) == 0 {
            return Err(anyhow!(
                "ConvertSidToStringSidW failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let mut len = 0usize;
        while *sid_wide.add(len) != 0 {
            len += 1;
        }
        let sid_str = String::from_utf16_lossy(std::slice::from_raw_parts(sid_wide, len));
        LocalFree(sid_wide.cast::<c_void>());

        // Protected DACL granting Full Access strictly to the current user SID.
        let sddl = format!("D:P(A;;FA;;;{sid_str})");
        let sddl_wide: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(),
            1, // SDDL_REVISION_1
            &mut sd,
            null_mut(),
        ) == 0
        {
            return Err(anyhow!(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let mut dacl_present = 0i32;
        let mut dacl: *mut ACL = null_mut();
        let mut dacl_defaulted = 0i32;
        let got_dacl = GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted);
        if got_dacl == 0 || dacl_present == 0 || dacl.is_null() {
            LocalFree(sd);
            return Err(anyhow!(
                "GetSecurityDescriptorDacl failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        let path_wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let status = SetNamedSecurityInfoW(
            path_wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl.cast_const(),
            null(),
        );
        LocalFree(sd);

        if status != 0 {
            return Err(anyhow!("SetNamedSecurityInfoW failed with error {status}"));
        }
    }

    Ok(())
}
