use crate::assets::DAEMON_VERSION;
use crate::config::state::PersistedState;
use crate::config::{resolve_app_home, resolve_coach_home};
use crate::daemon::runtime::now_unix_secs;
use crate::daemon::update_check::{is_version_newer, normalize_semver, releases_api_url};
use crate::herdr::layout::sha256_hex;
use crate::ws::protocol::constant_time_eq;
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Clone, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
struct LatestRelease {
    tag_name: String,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

/// Detects whether `herdr-coach` was installed via Homebrew (macOS arm64/Intel or Linuxbrew).
pub fn is_homebrew_install(exe: &Path) -> bool {
    let check_path = |p: &Path| -> bool {
        let normalized = p.to_string_lossy().replace('\\', "/");
        normalized.contains("/Cellar/herdr-coach/")
            || normalized.contains("/opt/homebrew/opt/herdr-coach/")
            || normalized.contains("/usr/local/opt/herdr-coach/")
            || normalized.contains("/.linuxbrew/opt/herdr-coach/")
    };

    if check_path(exe) {
        return true;
    }
    if let Ok(canonical) = std::fs::canonicalize(exe) {
        if check_path(&canonical) {
            return true;
        }
    }
    false
}

pub fn host_target_triple() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "x86_64-apple-darwin"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "x86_64-pc-windows-msvc"
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        "aarch64-pc-windows-msvc"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "x86_64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-gnu"
    } else {
        "unknown"
    }
}

/// Parses standard `SHA256SUMS` lines (`<64-hex>  <filename>` or `<64-hex> *<filename>`).
pub fn parse_sha256sums(content: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(rest) = parts.next() else {
            continue;
        };
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let filename = rest
            .trim()
            .trim_start_matches('*')
            .trim_start_matches("./");
        if !filename.is_empty() {
            map.insert(filename.to_string(), hash.to_ascii_lowercase());
        }
    }
    map
}

pub fn verify_sha256(asset_name: &str, artifact_bytes: &[u8], sha256sums: &str) -> Result<String> {
    let sums = parse_sha256sums(sha256sums);
    let expected = sums.get(asset_name).ok_or_else(|| {
        anyhow!("SHA256SUMS does not contain an entry for release asset `{asset_name}`")
    })?;
    let actual = sha256_hex(artifact_bytes);
    if !constant_time_eq(&actual, expected) {
        return Err(anyhow!(
            "SHA256 checksum mismatch for `{asset_name}` (expected {expected}, got {actual})"
        ));
    }
    Ok(actual)
}

pub fn select_release_asset<'a>(
    assets: &'a [ReleaseAsset],
    target: &str,
) -> Option<&'a ReleaseAsset> {
    let is_meta = |name: &str| {
        let lower = name.to_ascii_lowercase();
        lower == "sha256sums"
            || lower.ends_with(".sha256")
            || lower.ends_with(".sig")
            || lower.ends_with(".asc")
            || lower.ends_with(".txt")
            || lower.ends_with(".json")
    };

    let matching: Vec<&ReleaseAsset> = assets
        .iter()
        .filter(|a| !is_meta(&a.name) && a.name.contains(target))
        .collect();

    if matching.is_empty() {
        return None;
    }

    // Prefer direct executable binary if present, then .tar.gz / .zip archive.
    matching
        .iter()
        .copied()
        .find(|a| !a.name.ends_with(".tar.gz") && !a.name.ends_with(".tgz") && !a.name.ends_with(".zip"))
        .or_else(|| matching.first().copied())
}

fn find_extracted_binary(dir: &Path) -> Option<PathBuf> {
    let wanted: &[&str] = if cfg!(windows) {
        &["herdr-coach.exe"]
    } else {
        &["herdr-coach"]
    };
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if wanted.contains(&name) {
                    return Some(p);
                }
            }
        }
    }
    None
}

struct TempExtractDir(PathBuf);

impl TempExtractDir {
    fn create() -> Result<Self> {
        let mut nonce = [0u8; 6];
        let _ = getrandom::getrandom(&mut nonce);
        let dir = std::env::temp_dir().join(format!(
            "herdr-coach-extract-{}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            std::process::id(),
            nonce[0],
            nonce[1],
            nonce[2],
            nonce[3],
            nonce[4],
            nonce[5]
        ));
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("create temp extract dir {}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempExtractDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn extract_binary_from_asset(asset_name: &str, bytes: &[u8]) -> Result<Vec<u8>> {
    let lower = asset_name.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        let dir = TempExtractDir::create()?;
        let archive = dir.path().join("release.tar.gz");
        std::fs::write(&archive, bytes)?;
        let out_dir = dir.path().join("out");
        std::fs::create_dir_all(&out_dir)?;
        let status = Command::new("tar")
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(&out_dir)
            .status()
            .context("invoke `tar` to extract release archive")?;
        if !status.success() {
            return Err(anyhow!("`tar -xzf` failed while extracting {asset_name}"));
        }
        let bin = find_extracted_binary(&out_dir)
            .ok_or_else(|| anyhow!("extracted archive {asset_name} did not contain herdr-coach binary"))?;
        return std::fs::read(&bin).with_context(|| format!("read extracted {}", bin.display()));
    }

    if lower.ends_with(".zip") {
        let dir = TempExtractDir::create()?;
        let archive = dir.path().join("release.zip");
        std::fs::write(&archive, bytes)?;
        let out_dir = dir.path().join("out");
        std::fs::create_dir_all(&out_dir)?;

        #[cfg(windows)]
        let status = {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let script = format!(
                "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
                archive.display().to_string().replace('\'', "''"),
                out_dir.display().to_string().replace('\'', "''")
            );
            Command::new("powershell")
                .args(["-NoProfile", "-Command", &script])
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .context("invoke PowerShell Expand-Archive")?
        };
        #[cfg(not(windows))]
        let status = Command::new("unzip")
            .arg("-o")
            .arg(&archive)
            .arg("-d")
            .arg(&out_dir)
            .status()
            .context("invoke `unzip` to extract release archive")?;

        if !status.success() {
            return Err(anyhow!("failed to extract zip release archive {asset_name}"));
        }
        let bin = find_extracted_binary(&out_dir)
            .ok_or_else(|| anyhow!("extracted archive {asset_name} did not contain herdr-coach binary"))?;
        return std::fs::read(&bin).with_context(|| format!("read extracted {}", bin.display()));
    }

    Ok(bytes.to_vec())
}

pub fn atomic_replace_binary(target_exe: &Path, new_bytes: &[u8]) -> Result<()> {
    let parent = target_exe
        .parent()
        .ok_or_else(|| anyhow!("cannot determine parent directory of {}", target_exe.display()))?;
    let mut nonce = [0u8; 4];
    let _ = getrandom::getrandom(&mut nonce);
    let staged = parent.join(format!(
        ".herdr-coach-update-{}-{:02x}{:02x}{:02x}{:02x}{}",
        std::process::id(),
        nonce[0],
        nonce[1],
        nonce[2],
        nonce[3],
        if cfg!(windows) { ".exe" } else { "" }
    ));

    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
            .with_context(|| format!("stage updated binary at {}", staged.display()))?;
        f.write_all(new_bytes)?;
        f.sync_all()?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
        if let Err(err) = std::fs::rename(&staged, target_exe) {
            let _ = std::fs::remove_file(&staged);
            return Err(err).with_context(|| {
                format!(
                    "atomically replace {} with updated binary",
                    target_exe.display()
                )
            });
        }
    }

    #[cfg(windows)]
    {
        let old_backup = parent.join("herdr-coach.exe.old");
        let _ = std::fs::remove_file(&old_backup);
        if target_exe.exists() {
            if let Err(err) = std::fs::rename(target_exe, &old_backup) {
                let _ = std::fs::remove_file(&staged);
                return Err(err).with_context(|| {
                    format!(
                        "move current executable {} aside for replacement",
                        target_exe.display()
                    )
                });
            }
        }
        if let Err(err) = std::fs::rename(&staged, target_exe) {
            // Roll back original executable.
            let _ = std::fs::rename(&old_backup, target_exe);
            let _ = std::fs::remove_file(&staged);
            return Err(err).with_context(|| {
                format!(
                    "atomically install updated binary at {}",
                    target_exe.display()
                )
            });
        }
        // Best-effort removal (may remain until next launch if currently locked).
        let _ = std::fs::remove_file(&old_backup);
    }

    Ok(())
}

pub fn cmd_update(force: bool) -> Result<()> {
    let current_exe = std::env::current_exe().context("resolve current executable path")?;
    if is_homebrew_install(&current_exe) {
        println!(
            "herdr-coach is installed via Homebrew ({}).",
            current_exe.display()
        );
        println!(
            "Run `brew upgrade herdr-coach` to update (mods auto-sync on next Herdr start, or run `herdr-coach sync` immediately)."
        );
        return Ok(());
    }

    let coach_home = resolve_coach_home()?;
    let app_home = resolve_app_home().ok();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (latest_version, verified_bytes) = rt.block_on(download_and_verify_latest(force))?;

    let Some(new_binary) = verified_bytes else {
        let mut state = PersistedState::load(&coach_home);
        state.last_update_check_at = Some(now_unix_secs());
        state.available_update_version = None;
        let _ = state.save(&coach_home);
        println!(
            "herdr-coach is already up to date (current v{DAEMON_VERSION}, latest v{latest_version})."
        );
        return Ok(());
    };

    atomic_replace_binary(&current_exe, &new_binary)?;

    let mut state = PersistedState::load(&coach_home);
    state.last_update_check_at = Some(now_unix_secs());
    state.available_update_version = None;
    let _ = state.save(&coach_home);

    println!(
        "Updated {} from v{DAEMON_VERSION} to v{latest_version} (SHA256SUMS verified).",
        current_exe.display()
    );

    let should_sync = app_home
        .as_ref()
        .is_some_and(|h| h.join("layouts").join("main.json").is_file());
    if should_sync {
        println!("Running `herdr-coach sync` with updated binary...");
        let status = Command::new(&current_exe)
            .arg("sync")
            .status()
            .with_context(|| format!("execute `{} sync`", current_exe.display()))?;
        if !status.success() {
            return Err(anyhow!(
                "Updated binary replaced successfully, but `herdr-coach sync` exited with status {:?}",
                status.code()
            ));
        }
    } else {
        println!(
            "Skipped automatic `herdr-coach sync` (Herdr home not initialized yet; run `herdr-coach install` after starting Herdr)."
        );
    }

    Ok(())
}

async fn download_and_verify_latest(force: bool) -> Result<(String, Option<Vec<u8>>)> {
    let url = releases_api_url();
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent(format!("herdr-coach/{DAEMON_VERSION}"));
    if crate::config::coach_config::is_loopback_base_url(&url) {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .context("build HTTP client for self-update")?;

    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .with_context(|| format!("fetch latest release metadata from {url}"))?;
    if !resp.status().is_success() {
        return Err(anyhow!(
            "GitHub Releases API returned HTTP {} for {}",
            resp.status(),
            url
        ));
    }

    let release: LatestRelease = resp
        .json()
        .await
        .context("parse GitHub Releases JSON response")?;
    let latest_version = normalize_semver(&release.tag_name)
        .ok_or_else(|| anyhow!("invalid release tag `{}`", release.tag_name))?;

    if !force && !is_version_newer(&latest_version, DAEMON_VERSION) {
        return Ok((latest_version, None));
    }

    let target = host_target_triple();
    let asset = select_release_asset(&release.assets, target).ok_or_else(|| {
        anyhow!(
            "Release {} does not contain an artifact for host target `{target}`",
            release.tag_name
        )
    })?;
    let checksum_asset = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS")
        .ok_or_else(|| anyhow!("Release {} is missing required `SHA256SUMS` asset", release.tag_name))?;

    let sums_resp = client
        .get(&checksum_asset.browser_download_url)
        .send()
        .await
        .context("download SHA256SUMS")?;
    if !sums_resp.status().is_success() {
        return Err(anyhow!(
            "Failed to download SHA256SUMS (HTTP {})",
            sums_resp.status()
        ));
    }
    let sha256sums_text = sums_resp.text().await.context("read SHA256SUMS body")?;

    let bin_resp = client
        .get(&asset.browser_download_url)
        .send()
        .await
        .with_context(|| format!("download release artifact `{}`", asset.name))?;
    if !bin_resp.status().is_success() {
        return Err(anyhow!(
            "Failed to download `{}` (HTTP {})",
            asset.name,
            bin_resp.status()
        ));
    }
    let artifact_bytes = bin_resp
        .bytes()
        .await
        .with_context(|| format!("read release artifact `{}`", asset.name))?;

    verify_sha256(&asset.name, &artifact_bytes, &sha256sums_text)?;
    let binary_bytes = extract_binary_from_asset(&asset.name, &artifact_bytes)?;
    Ok((latest_version, Some(binary_bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_homebrew_install_paths() {
        assert!(is_homebrew_install(Path::new(
            "/opt/homebrew/Cellar/herdr-coach/0.1.0/bin/herdr-coach"
        )));
        assert!(is_homebrew_install(Path::new(
            "/usr/local/Cellar/herdr-coach/0.1.0/bin/herdr-coach"
        )));
        assert!(!is_homebrew_install(Path::new(
            "/Users/dev/.local/bin/herdr-coach"
        )));
    }

    #[test]
    fn verifies_sha256sums_strictly() {
        let payload = b"hello release binary";
        let good_hash = sha256_hex(payload);
        let sums = format!("{good_hash}  herdr-coach-v0.2.0-aarch64-apple-darwin\n");
        assert!(verify_sha256("herdr-coach-v0.2.0-aarch64-apple-darwin", payload, &sums).is_ok());

        let tampered = b"tampered binary";
        let err =
            verify_sha256("herdr-coach-v0.2.0-aarch64-apple-darwin", tampered, &sums).unwrap_err();
        assert!(err.to_string().contains("SHA256 checksum mismatch"));
    }
}
