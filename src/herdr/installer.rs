use crate::assets::{
    COACH_COMPOSER_MAIN_JS, COACH_COMPOSER_MOD_JSON, COACH_LOOKUP_MAIN_JS, COACH_LOOKUP_MOD_JSON,
    DAEMON_VERSION,
};
use crate::config::state::PersistedState;
use crate::herdr::install_js::render_install_js;
use crate::herdr::layout::{clone_main_to_main_coach, sha256_hex};
use crate::herdr::{now_backup_timestamp, HerdrAppRunner};
use anyhow::{anyhow, Context, Result};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub app_home: PathBuf,
    pub coach_home: PathBuf,
    pub binary_path: PathBuf,
}

/// Resolves `binary_path` to an absolute path WITHOUT canonicalizing through stable
/// symlinks (such as Homebrew's `/opt/homebrew/bin/herdr-coach` or `/usr/local/bin/herdr-coach`).
/// If `binary_path` already points into a versioned Homebrew Cellar path
/// (`<prefix>/Cellar/herdr-coach/<ver>/bin/<exe>`), maps it back to the stable
/// `<prefix>/bin/<exe>` (or `<prefix>/opt/herdr-coach/bin/<exe>`) symlink when present.
pub fn resolve_stable_binary_path(binary_path: &Path) -> PathBuf {
    let abs = if binary_path.is_absolute() {
        binary_path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(binary_path))
            .unwrap_or_else(|_| binary_path.to_path_buf())
    };

    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }

    let raw = normalized.to_string_lossy().replace('\\', "/");
    let candidate = if let Some((prefix, _)) = raw.split_once("/Cellar/herdr-coach/") {
        if !prefix.is_empty() {
            let exe_name = normalized
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("herdr-coach");
            let prefix_path = PathBuf::from(prefix);
            let stable_bin = prefix_path.join("bin").join(exe_name);
            if stable_bin.symlink_metadata().is_ok() {
                stable_bin
            } else {
                let opt_bin = prefix_path
                    .join("opt")
                    .join("herdr-coach")
                    .join("bin")
                    .join(exe_name);
                if opt_bin.symlink_metadata().is_ok() {
                    opt_bin
                } else {
                    normalized
                }
            }
        } else {
            normalized
        }
    } else {
        normalized
    };

    // Canonicalize the parent directory only when doing so does not traverse into a versioned
    // Homebrew `/Cellar/` directory (e.g. normalizes `/var` -> `/private/var` on macOS while
    // preserving both `/opt/homebrew/bin/herdr-coach` and `/opt/homebrew/opt/herdr-coach/bin/...`).
    if let (Some(parent), Some(file_name)) = (candidate.parent(), candidate.file_name()) {
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let canon_str = canon_parent.to_string_lossy().replace('\\', "/");
            if !canon_str.contains("/Cellar/") {
                return canon_parent.join(file_name);
            }
        }
    }

    candidate
}

#[derive(Debug, Clone)]
pub struct InstallReport {
    pub app_home: PathBuf,
    pub main_coach_path: PathBuf,
    pub main_coach_hash: String,
    pub synced_herdr_version: Option<String>,
    pub backed_up_layout: Option<PathBuf>,
    pub switched_layout: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoSyncOutcome {
    Skipped,
    UpToDate,
    Regenerated {
        herdr_version: String,
        new_hash: String,
    },
    SyncNeededBadge {
        herdr_version: String,
    },
}

struct TxDir {
    root: PathBuf,
}

impl TxDir {
    /// Creates a staging + backup root strictly OUTSIDE `<appHome>` so Herdr's
    /// live hot-reload watcher never sees half-written mod files.
    /// Prefers `<appHome>`'s parent directory so `fs::rename` is atomic on the same mount.
    fn create_outside(app_home: &Path) -> Result<Self> {
        let mut nonce = [0u8; 6];
        let _ = getrandom::getrandom(&mut nonce);
        let dir_name = format!(
            ".herdr-coach-tx-{}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            std::process::id(),
            nonce[0],
            nonce[1],
            nonce[2],
            nonce[3],
            nonce[4],
            nonce[5]
        );

        let canonical_app = std::fs::canonicalize(app_home).unwrap_or_else(|_| app_home.to_path_buf());
        if let Some(parent) = canonical_app.parent() {
            let candidate = parent.join(&dir_name);
            if std::fs::create_dir(&candidate).is_ok() {
                return Ok(Self { root: candidate });
            }
        }

        let fallback = std::env::temp_dir().join(&dir_name);
        std::fs::create_dir_all(&fallback)
            .with_context(|| format!("create staging directory {}", fallback.display()))?;
        Ok(Self { root: fallback })
    }

    fn stage(&self) -> PathBuf {
        self.root.join("stage")
    }

    fn backup(&self) -> PathBuf {
        self.root.join("backup")
    }
}

impl Drop for TxDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct CommittedEntry {
    target: PathBuf,
    backup: Option<PathBuf>,
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let s = entry.path();
        let d = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&s, &d)?;
        } else {
            std::fs::copy(&s, &d)?;
        }
    }
    Ok(())
}

fn remove_path(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    if path.is_dir() {
        std::fs::remove_dir_all(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

fn move_path(src: &Path, dst: &Path) -> Result<()> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    // Cross-device fallback (EXDEV): copy completely then remove source.
    if src.is_dir() {
        copy_dir_recursive(src, dst)?;
        std::fs::remove_dir_all(src)?;
    } else {
        std::fs::copy(src, dst)?;
        std::fs::remove_file(src)?;
    }
    Ok(())
}

fn swap_entry(
    staged: &Path,
    target: &Path,
    backup: &Path,
    committed: &mut Vec<CommittedEntry>,
) -> Result<()> {
    let had_existing = target.exists();
    if had_existing {
        move_path(target, backup).with_context(|| {
            format!(
                "back up existing {} to {}",
                target.display(),
                backup.display()
            )
        })?;
    }

    if let Err(err) = move_path(staged, target) {
        // Restore immediately if moving the staged entry into place failed.
        if had_existing {
            let _ = move_path(backup, target);
        }
        return Err(err).with_context(|| {
            format!(
                "swap staged {} into {}",
                staged.display(),
                target.display()
            )
        });
    }

    committed.push(CommittedEntry {
        target: target.to_path_buf(),
        backup: had_existing.then(|| backup.to_path_buf()),
    });
    Ok(())
}

fn rollback(committed: &mut Vec<CommittedEntry>, created_mods_dir: Option<&Path>) {
    for entry in committed.drain(..).rev() {
        let _ = remove_path(&entry.target);
        if let Some(backup) = entry.backup {
            let _ = move_path(&backup, &entry.target);
        }
    }
    if let Some(mods_dir) = created_mods_dir {
        let _ = std::fs::remove_dir(mods_dir);
    }
}

pub fn install_transactional(
    opts: &InstallOptions,
    runner: &dyn HerdrAppRunner,
) -> Result<InstallReport> {
    install_transactional_with_hook(opts, runner, || Ok(()))
}

pub fn sync_transactional(
    opts: &InstallOptions,
    runner: &dyn HerdrAppRunner,
) -> Result<InstallReport> {
    run_transactional_apply(opts, runner, true, false, || Ok(()))
}

pub(crate) fn install_transactional_with_hook<F>(
    opts: &InstallOptions,
    runner: &dyn HerdrAppRunner,
    after_swap_hook: F,
) -> Result<InstallReport>
where
    F: FnOnce() -> Result<()>,
{
    run_transactional_apply(opts, runner, false, true, after_swap_hook)
}

fn unique_backup_path(dir: &Path, prefix: &str) -> PathBuf {
    let ts = now_backup_timestamp();
    let candidate = dir.join(format!("{prefix}{ts}"));
    if !candidate.exists() {
        return candidate;
    }
    let mut nonce = [0u8; 3];
    let _ = getrandom::getrandom(&mut nonce);
    dir.join(format!(
        "{prefix}{ts}-{:02x}{:02x}{:02x}",
        nonce[0], nonce[1], nonce[2]
    ))
}

fn run_transactional_apply<F>(
    opts: &InstallOptions,
    runner: &dyn HerdrAppRunner,
    backup_edited_layout: bool,
    switch_layout: bool,
    after_swap_hook: F,
) -> Result<InstallReport>
where
    F: FnOnce() -> Result<()>,
{
    let main_layout_path = opts.app_home.join("layouts").join("main.json");
    if !main_layout_path.is_file() {
        return Err(anyhow!(
            "Herdr home is not initialized (missing {}). Please start Herdr once and re-run `herdr-coach install`.",
            main_layout_path.display()
        ));
    }

    let main_json = std::fs::read_to_string(&main_layout_path)
        .with_context(|| format!("read {}", main_layout_path.display()))?;
    let (main_coach_json, main_coach_hash) = clone_main_to_main_coach(&main_json)?;

    let stable_bin = resolve_stable_binary_path(&opts.binary_path);
    let install_js_content = render_install_js(&stable_bin);

    let prior_state = PersistedState::load(&opts.coach_home);
    let main_coach_target = opts.app_home.join("layouts").join("main-coach.json");
    let mut edited_layout_bytes: Option<Vec<u8>> = None;
    if backup_edited_layout && main_coach_target.is_file() {
        if let Ok(existing_bytes) = std::fs::read(&main_coach_target) {
            let actual_hash = sha256_hex(&existing_bytes);
            let is_edited = match prior_state.main_coach_hash.as_deref() {
                Some(recorded) => actual_hash != recorded,
                None => actual_hash != main_coach_hash,
            };
            if is_edited {
                edited_layout_bytes = Some(existing_bytes);
            }
        }
    }

    // 1. Stage all writes strictly outside <appHome>.
    let tx = TxDir::create_outside(&opts.app_home)?;
    let stage = tx.stage();
    let backup = tx.backup();
    std::fs::create_dir_all(stage.join("coach-composer"))?;
    std::fs::create_dir_all(stage.join("coach-lookup"))?;
    std::fs::create_dir_all(&backup)?;

    std::fs::write(stage.join("coach-composer/mod.json"), COACH_COMPOSER_MOD_JSON)?;
    std::fs::write(stage.join("coach-composer/main.js"), COACH_COMPOSER_MAIN_JS)?;
    std::fs::write(stage.join("coach-composer/install.js"), install_js_content)?;

    std::fs::write(stage.join("coach-lookup/mod.json"), COACH_LOOKUP_MOD_JSON)?;
    std::fs::write(stage.join("coach-lookup/main.js"), COACH_LOOKUP_MAIN_JS)?;

    std::fs::write(stage.join("main-coach.json"), &main_coach_json)?;

    // 2. Atomically swap staged files into <appHome> with full rollback on any error.
    let mods_dir = opts.app_home.join("mods");
    let created_mods_dir = if !mods_dir.exists() {
        std::fs::create_dir_all(&mods_dir)?;
        Some(mods_dir.as_path())
    } else {
        None
    };

    let composer_target = mods_dir.join("coach-composer");
    let lookup_target = mods_dir.join("coach-lookup");

    let mut committed = Vec::new();
    let mut created_backup_path: Option<PathBuf> = None;

    let tx_result: Result<()> = (|| {
        if let Some(ref existing_bytes) = edited_layout_bytes {
            let bak_path =
                unique_backup_path(&opts.app_home.join("layouts"), "main-coach.bak-");
            std::fs::write(&bak_path, existing_bytes).with_context(|| {
                format!("back up edited main-coach.json to {}", bak_path.display())
            })?;
            created_backup_path = Some(bak_path);
        }

        swap_entry(
            &stage.join("coach-composer"),
            &composer_target,
            &backup.join("coach-composer"),
            &mut committed,
        )?;
        swap_entry(
            &stage.join("coach-lookup"),
            &lookup_target,
            &backup.join("coach-lookup"),
            &mut committed,
        )?;
        swap_entry(
            &stage.join("main-coach.json"),
            &main_coach_target,
            &backup.join("main-coach.json"),
            &mut committed,
        )?;

        after_swap_hook()?;

        runner.check_mod(&opts.app_home, &composer_target)?;
        runner.check_mod(&opts.app_home, &lookup_target)?;
        Ok(())
    })();

    if let Err(err) = tx_result {
        rollback(&mut committed, created_mods_dir);
        if let Some(bak) = created_backup_path {
            let _ = std::fs::remove_file(bak);
        }
        return Err(err);
    }

    // Record synced Herdr version, coach binary version & generated main-coach hash in state.json
    // (never touches keys.json or config.toml).
    let synced_herdr_version = runner.herdr_version(&opts.app_home);
    let mut state = PersistedState::load(&opts.coach_home);
    state.main_coach_hash = Some(main_coach_hash.clone());
    state.synced_coach_version = Some(DAEMON_VERSION.to_string());
    if synced_herdr_version.is_some() {
        state.synced_herdr_version = synced_herdr_version.clone();
    }
    state.sync_needed = false;
    let _ = state.save(&opts.coach_home);

    let switched_layout = if switch_layout {
        runner.switch_layout_if_running(&opts.app_home, "main-coach")
    } else {
        false
    };

    Ok(InstallReport {
        app_home: opts.app_home.clone(),
        main_coach_path: main_coach_target,
        main_coach_hash,
        synced_herdr_version,
        backed_up_layout: created_backup_path,
        switched_layout,
    })
}

/// Runs startup auto-sync check invoked on cold Companion Daemon startup:
/// - When `herdr-coach` itself upgraded (`synced_coach_version != DAEMON_VERSION`) and mods are
///   installed, silently refreshes both embedded mods and `install.js` (preserving stable Homebrew
///   symlinks) atomically outside `<appHome>`.
/// - When Herdr's version changed or `herdr-coach` upgraded and `main-coach.json` still matches
///   the recorded `main_coach_hash`, silently regenerates `main-coach.json` from `layouts/main.json`
///   and updates `state.json`.
/// - When the user manually edited `main-coach.json` (hash mismatch), leaves `main-coach.json`
///   untouched and sets `state.sync_needed = true` so the Companion Daemon emits the
///   `"Herdr updated — sync needed"` rail badge.
pub fn auto_sync_on_startup(
    app_home: &Path,
    coach_home: &Path,
    binary_path: &Path,
    runner: &dyn HerdrAppRunner,
) -> Result<AutoSyncOutcome> {
    let mut state = PersistedState::load(coach_home);
    let main_layout_path = app_home.join("layouts").join("main.json");
    let main_coach_path = app_home.join("layouts").join("main-coach.json");
    let mods_dir = app_home.join("mods");
    let composer_target = mods_dir.join("coach-composer");
    let lookup_target = mods_dir.join("coach-lookup");
    let mods_installed = composer_target.is_dir() && lookup_target.is_dir();

    if !main_layout_path.is_file() || (!mods_installed && state.main_coach_hash.is_none()) {
        return Ok(AutoSyncOutcome::Skipped);
    }

    let coach_upgraded =
        mods_installed && state.synced_coach_version.as_deref() != Some(DAEMON_VERSION);
    let current_herdr_version = runner.herdr_version(app_home);
    let herdr_upgraded = match (
        current_herdr_version.as_deref(),
        state.synced_herdr_version.as_deref(),
    ) {
        (Some(cur), Some(synced)) => cur != synced,
        (Some(_), None) => state.main_coach_hash.is_some(),
        _ => false,
    };

    let layout_unedited = match (
        state.main_coach_hash.as_deref(),
        std::fs::read(&main_coach_path).ok(),
    ) {
        (Some(recorded), Some(bytes)) => sha256_hex(&bytes) == recorded,
        _ => false,
    };

    if !coach_upgraded && !herdr_upgraded {
        if state.sync_needed && layout_unedited {
            state.sync_needed = false;
            let _ = state.save(coach_home);
        }
        return Ok(AutoSyncOutcome::UpToDate);
    }

    // Stage all replacements strictly outside <appHome> so Herdr's hot-reload watcher
    // never observes half-written mod or layout files.
    let tx = TxDir::create_outside(app_home)?;
    let stage = tx.stage();
    let backup = tx.backup();
    std::fs::create_dir_all(&stage)?;
    std::fs::create_dir_all(&backup)?;

    let mut new_hash: Option<String> = None;
    if coach_upgraded {
        let stable_bin = resolve_stable_binary_path(binary_path);
        let install_js_content = render_install_js(&stable_bin);
        std::fs::create_dir_all(stage.join("coach-composer"))?;
        std::fs::create_dir_all(stage.join("coach-lookup"))?;
        std::fs::write(stage.join("coach-composer/mod.json"), COACH_COMPOSER_MOD_JSON)?;
        std::fs::write(stage.join("coach-composer/main.js"), COACH_COMPOSER_MAIN_JS)?;
        std::fs::write(stage.join("coach-composer/install.js"), install_js_content)?;
        std::fs::write(stage.join("coach-lookup/mod.json"), COACH_LOOKUP_MOD_JSON)?;
        std::fs::write(stage.join("coach-lookup/main.js"), COACH_LOOKUP_MAIN_JS)?;
    }

    if layout_unedited && main_coach_path.is_file() {
        let main_json = std::fs::read_to_string(&main_layout_path)
            .with_context(|| format!("read {}", main_layout_path.display()))?;
        let (new_main_coach_json, computed_hash) = clone_main_to_main_coach(&main_json)?;
        std::fs::write(stage.join("main-coach.json"), &new_main_coach_json)?;
        new_hash = Some(computed_hash);
    }

    let mut committed = Vec::new();
    let swap_result: Result<()> = (|| {
        if coach_upgraded {
            swap_entry(
                &stage.join("coach-composer"),
                &composer_target,
                &backup.join("coach-composer"),
                &mut committed,
            )?;
            swap_entry(
                &stage.join("coach-lookup"),
                &lookup_target,
                &backup.join("coach-lookup"),
                &mut committed,
            )?;
        }
        if new_hash.is_some() {
            swap_entry(
                &stage.join("main-coach.json"),
                &main_coach_path,
                &backup.join("main-coach.json"),
                &mut committed,
            )?;
        }
        Ok(())
    })();

    if let Err(err) = swap_result {
        rollback(&mut committed, None);
        return Err(err);
    }

    if coach_upgraded {
        state.synced_coach_version = Some(DAEMON_VERSION.to_string());
    }

    if let Some(hash) = new_hash {
        if let Some(ref ver) = current_herdr_version {
            state.synced_herdr_version = Some(ver.clone());
        }
        state.main_coach_hash = Some(hash.clone());
        state.sync_needed = false;
        state.save(coach_home)?;
        return Ok(AutoSyncOutcome::Regenerated {
            herdr_version: current_herdr_version.unwrap_or_default(),
            new_hash: hash,
        });
    }

    // Manually edited main-coach.json -> preserve it untouched and flag rail badge.
    state.sync_needed = true;
    state.save(coach_home)?;
    Ok(AutoSyncOutcome::SyncNeededBadge {
        herdr_version: current_herdr_version.unwrap_or_default(),
    })
}

/// Convenience wrapper for startup auto-sync using the current executable path.
pub fn auto_sync_layout_on_ensure(
    app_home: &Path,
    coach_home: &Path,
    runner: &dyn HerdrAppRunner,
) -> Result<AutoSyncOutcome> {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("herdr-coach"));
    auto_sync_on_startup(app_home, coach_home, &exe, runner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tempfile::TempDir;

    struct StubRunner {
        checked: Mutex<Vec<PathBuf>>,
        fail_on_mod: Option<String>,
    }

    impl HerdrAppRunner for StubRunner {
        fn check_mod(&self, _app_home: &Path, mod_dir: &Path) -> Result<()> {
            self.checked.lock().unwrap().push(mod_dir.to_path_buf());
            if let Some(ref bad) = self.fail_on_mod {
                if mod_dir.file_name().and_then(|n| n.to_str()) == Some(bad.as_str()) {
                    return Err(anyhow!("simulated check failure for {bad}"));
                }
            }
            Ok(())
        }

        fn switch_layout_if_running(&self, _app_home: &Path, _layout_name: &str) -> bool {
            false
        }
    }

    fn seed_app_home(root: &Path) {
        std::fs::create_dir_all(root.join("layouts")).unwrap();
        std::fs::write(
            root.join("layouts/main.json"),
            r#"{"id":"root","type":"row","children":[{"id":"main","type":"block","content":{"tab":"active"}}]}"#,
        )
        .unwrap();
        std::fs::write(root.join("keys.json"), r#"{"keep":true}"#).unwrap();
    }

    #[test]
    fn rolls_back_completely_on_forced_failure_after_swap() {
        let dir = TempDir::new().unwrap();
        let app_home = dir.path().join("app");
        let coach_home = dir.path().join("coach");
        seed_app_home(&app_home);

        // Pre-existing installation that must survive a failed upgrade untouched.
        std::fs::create_dir_all(app_home.join("mods/coach-composer")).unwrap();
        std::fs::write(app_home.join("mods/coach-composer/main.js"), "OLD_COMPOSER").unwrap();
        std::fs::write(app_home.join("layouts/main-coach.json"), "OLD_MAIN_COACH").unwrap();

        let opts = InstallOptions {
            app_home: app_home.clone(),
            coach_home,
            binary_path: PathBuf::from("/usr/local/bin/herdr-coach"),
        };
        let runner = StubRunner {
            checked: Mutex::new(Vec::new()),
            fail_on_mod: None,
        };

        let err = install_transactional_with_hook(&opts, &runner, || {
            Err(anyhow!("forced failure after swap"))
        })
        .unwrap_err();
        assert!(err.to_string().contains("forced failure after swap"));

        assert_eq!(
            std::fs::read_to_string(app_home.join("mods/coach-composer/main.js")).unwrap(),
            "OLD_COMPOSER"
        );
        assert_eq!(
            std::fs::read_to_string(app_home.join("layouts/main-coach.json")).unwrap(),
            "OLD_MAIN_COACH"
        );
        assert!(!app_home.join("mods/coach-lookup").exists());
        assert_eq!(
            std::fs::read_to_string(app_home.join("keys.json")).unwrap(),
            r#"{"keep":true}"#
        );
    }

    #[test]
    fn rolls_back_cleanly_when_herdr_app_check_fails() {
        let dir = TempDir::new().unwrap();
        let app_home = dir.path().join("app");
        let coach_home = dir.path().join("coach");
        seed_app_home(&app_home);

        let opts = InstallOptions {
            app_home: app_home.clone(),
            coach_home,
            binary_path: PathBuf::from("/usr/local/bin/herdr-coach"),
        };
        let runner = StubRunner {
            checked: Mutex::new(Vec::new()),
            fail_on_mod: Some("coach-lookup".to_string()),
        };

        let err = install_transactional(&opts, &runner).unwrap_err();
        assert!(err.to_string().contains("coach-lookup"));
        assert!(!app_home.join("mods/coach-composer").exists());
        assert!(!app_home.join("mods/coach-lookup").exists());
        assert!(!app_home.join("layouts/main-coach.json").exists());
        assert_eq!(runner.checked.lock().unwrap().len(), 2);
    }
}
