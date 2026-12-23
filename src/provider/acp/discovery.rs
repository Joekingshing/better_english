use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Injectable filesystem/environment snapshot for deterministic host-native `agy` discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyDiscoveryEnv {
    pub path_dirs: Vec<PathBuf>,
    pub home_dir: Option<PathBuf>,
    pub local_app_data: Option<PathBuf>,
    /// System-wide Unix fallback candidates checked after `~/.local/bin/agy`
    /// (macOS: `/opt/homebrew/bin/agy`, `/usr/local/bin/agy`; Linux: `/usr/local/bin/agy`).
    pub unix_system_candidates: Vec<PathBuf>,
}

impl AgyDiscoveryEnv {
    pub fn from_system() -> Self {
        let path_dirs = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();

        let home_dir = current_home_dir().map(PathBuf::from);
        let local_app_data = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);

        #[cfg(target_os = "macos")]
        let unix_system_candidates = vec![
            PathBuf::from("/opt/homebrew/bin/agy"),
            PathBuf::from("/usr/local/bin/agy"),
        ];

        #[cfg(all(unix, not(target_os = "macos")))]
        let unix_system_candidates = vec![PathBuf::from("/usr/local/bin/agy")];

        #[cfg(not(unix))]
        let unix_system_candidates = Vec::new();

        Self {
            path_dirs,
            home_dir,
            local_app_data,
            unix_system_candidates,
        }
    }
}

fn current_home_dir() -> Option<OsString> {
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

fn expand_tilde(path: &Path, home_dir: Option<&Path>) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(home) = home_dir {
        if raw == "~" {
            return home.to_path_buf();
        }
        if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
            return home.join(rest);
        }
    }
    path.to_path_buf()
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Discovers the host-native `agy` binary using the current process environment.
/// Strict order: `backends.antigravity.binary_path` > `PATH` > OS default install paths.
/// Never falls back to a `wsl.exe` bridge in v1.
pub fn discover_agy_binary(explicit_binary_path: Option<&Path>) -> Option<PathBuf> {
    let env = AgyDiscoveryEnv::from_system();
    discover_agy_binary_with(explicit_binary_path, &env)
}

/// Deterministic `agy` binary discovery against an injectable `AgyDiscoveryEnv`.
pub fn discover_agy_binary_with(
    explicit_binary_path: Option<&Path>,
    env: &AgyDiscoveryEnv,
) -> Option<PathBuf> {
    // 1. Explicit `backends.antigravity.binary_path` override (authoritative when non-empty).
    if let Some(explicit) = explicit_binary_path {
        let non_empty = !explicit.as_os_str().is_empty()
            && explicit.to_str().is_none_or(|s| !s.trim().is_empty());
        if non_empty {
            let expanded = expand_tilde(explicit, env.home_dir.as_deref());
            return is_executable_file(&expanded).then_some(expanded);
        }
    }

    // 2. Process `PATH` (host-native only; never invokes `wsl.exe`).
    let path_names: &[&str] = if cfg!(windows) {
        &["agy.exe", "agy.cmd", "agy"]
    } else {
        &["agy"]
    };
    for dir in &env.path_dirs {
        for name in path_names {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    // 3. OS default install paths.
    #[cfg(unix)]
    {
        if let Some(home) = env.home_dir.as_deref() {
            let local_bin = home.join(".local/bin/agy");
            if is_executable_file(&local_bin) {
                return Some(local_bin);
            }
        }
        for candidate in &env.unix_system_candidates {
            if is_executable_file(candidate) {
                return Some(candidate.clone());
            }
        }
    }

    #[cfg(windows)]
    {
        if let Some(local_app_data) = env.local_app_data.as_deref() {
            let candidate = local_app_data.join("agy").join("bin").join("agy.exe");
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}
