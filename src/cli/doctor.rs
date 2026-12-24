use crate::assets::{
    COACH_COMPOSER_MAIN_JS, COACH_LOOKUP_MAIN_JS, DAEMON_VERSION, MIN_HERDR_VERSION,
};
use crate::config::coach_config::{
    config_path, discover_agy_binary, load_coach_config_strict, AntigravityAcpConfig,
    AntigravityAuthMode, LoadedCoachConfig, OpenAiCompatConfig, ResolvedBackend,
};
use crate::config::secrets::{mask_secret, resolve_backend_secret, SecretSource};
use crate::config::state::PersistedState;
use crate::config::{resolve_app_home, resolve_coach_home};
use crate::daemon::update_check::is_version_older;
use crate::daemon::{reset_daemon_circuit_breaker, DaemonCircuitReset};
use crate::engine::lookup::{build_selection_lookup_user_message, selection_lookup_schema};
use crate::engine::prompt::SYSTEM_PROMPT_V1;
use crate::herdr::layout::sha256_hex;
use crate::herdr::{HerdrAppRunner, SystemHerdrAppRunner};
use crate::provider::acp::AntigravityAcpAdapter;
use crate::provider::openai_compat::OpenAiCompatAdapter;
use crate::provider::{CoachProvider, CoachTask, CompletionRequest, ErrorClass};
use anyhow::{anyhow, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::process::Command as AsyncCommand;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
    Skip,
}

impl CheckStatus {
    fn tag(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DoctorCheck {
    pub name: &'static str,
    pub status: CheckStatus,
    pub summary: String,
    pub hint: Option<String>,
}

impl DoctorCheck {
    fn ok(name: &'static str, summary: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Ok,
            summary: summary.into(),
            hint: None,
        }
    }

    fn warn(name: &'static str, summary: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Warn,
            summary: summary.into(),
            hint: Some(hint.into()),
        }
    }

    fn fail(name: &'static str, summary: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Fail,
            summary: summary.into(),
            hint: Some(hint.into()),
        }
    }

    fn skip(name: &'static str, summary: impl Into<String>) -> Self {
        Self {
            name,
            status: CheckStatus::Skip,
            summary: summary.into(),
            hint: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedInstallJs {
    pub host_bin: Option<String>,
    pub wsl_bin: Option<String>,
}

/// Extracts `HOST_BIN` and `WSL_BIN` JSON string literals from generated `install.js`.
pub fn parse_install_js(content: &str) -> ParsedInstallJs {
    let mut host_bin = None;
    let mut wsl_bin = None;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("export const HOST_BIN =") {
            let expr = rest.trim().trim_end_matches(';').trim();
            if let Ok(s) = serde_json::from_str::<String>(expr) {
                host_bin = Some(s);
            }
        } else if let Some(rest) = trimmed.strip_prefix("export const WSL_BIN =") {
            let expr = rest.trim().trim_end_matches(';').trim();
            if let Ok(s) = serde_json::from_str::<Option<String>>(expr) {
                wsl_bin = s;
            }
        }
    }
    ParsedInstallJs { host_bin, wsl_bin }
}

/// Reads Herdr's `<appHome>/settings.json` `"wsl"` setting (either distro name string or bool).
pub fn read_herdr_wsl_setting(app_home: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(app_home.join("settings.json")).ok()?;
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    match val.get("wsl") {
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(serde_json::Value::Bool(true)) => Some(String::new()),
        _ => None,
    }
}

pub fn cmd_doctor(probe: bool) -> Result<()> {
    let app_home = resolve_app_home()?;
    let coach_home = resolve_coach_home()?;
    let current_exe = std::env::current_exe().ok();
    let runner = SystemHerdrAppRunner;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let checks = rt.block_on(run_doctor_checks(
        &app_home,
        &coach_home,
        current_exe.as_deref(),
        &runner,
        probe,
    ));

    println!("herdr-coach doctor (v{DAEMON_VERSION})");
    println!("  appHome:   {}", app_home.display());
    println!("  coachHome: {}", coach_home.display());
    println!();

    let mut failures = 0usize;
    let mut warnings = 0usize;

    for check in &checks {
        println!("[{:4}] {}: {}", check.status.tag(), check.name, check.summary);
        if let Some(ref hint) = check.hint {
            println!("       Hint: {hint}");
        }
        match check.status {
            CheckStatus::Fail => failures += 1,
            CheckStatus::Warn => warnings += 1,
            CheckStatus::Ok | CheckStatus::Skip => {}
        }
    }

    println!();
    if failures > 0 {
        println!("Doctor summary: {failures} failed, {warnings} warning(s).");
        return Err(anyhow!("herdr-coach doctor found {failures} failing check(s)"));
    }

    if warnings > 0 {
        println!("Doctor summary: all required checks passed with {warnings} warning(s).");
    } else {
        println!("Doctor summary: all checks passed.");
    }
    Ok(())
}

async fn run_doctor_checks(
    app_home: &Path,
    coach_home: &Path,
    current_exe: Option<&Path>,
    runner: &dyn HerdrAppRunner,
    probe: bool,
) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();
    let state = PersistedState::load(coach_home);

    // 1. Herdr binary & version (>= MIN_HERDR_VERSION, no upper bound)
    let (herdr_bin_ok, detected_herdr_ver) = check_herdr_binary(app_home, &state, runner, &mut checks);

    // 2. <appHome> & `brew uninstall --zap herdr-app` detection
    let app_home_ok = check_app_home(app_home, &state, herdr_bin_ok, &mut checks);

    // 3. Installed mods
    check_installed_mods(app_home, app_home_ok, &mut checks);

    // 4. main-coach layout & hash
    check_main_coach_layout(app_home, &state, detected_herdr_ver.as_deref(), &mut checks);

    // 5. install.js binary target
    let parsed_install_js = check_install_js(app_home, current_exe, &mut checks);

    // 6. Windows WSL interop reachability
    check_wsl_interop(app_home, parsed_install_js.as_ref(), &mut checks).await;

    // 7. Running Companion Daemon & ACP circuit breaker reset
    check_running_daemon(coach_home, &mut checks).await;

    // 8. config.toml schema
    let loaded_config = check_config_schema(coach_home, &mut checks);

    // 8. Credential presence & 9. Backend binary/endpoint reachability (zero-quota)
    if let Some(ref loaded) = loaded_config {
        check_credentials(coach_home, &loaded.backend, &mut checks);
        check_backend_reachability(coach_home, &loaded.backend, &mut checks).await;

        // 10. Live turn probe (ONLY when --probe is requested)
        if probe {
            run_live_probe(coach_home, loaded, &mut checks).await;
        }
    } else if probe {
        checks.push(DoctorCheck::fail(
            "Live probe",
            "Skipped because config.toml is invalid",
            "Fix config.toml errors above and re-run `herdr-coach doctor --probe`.",
        ));
    }

    checks
}

fn check_herdr_binary(
    app_home: &Path,
    state: &PersistedState,
    runner: &dyn HerdrAppRunner,
    checks: &mut Vec<DoctorCheck>,
) -> (bool, Option<String>) {
    let found_bin = SystemHerdrAppRunner::find_binary()
        .ok()
        .filter(|p| p.is_file());
    let has_stale_coach_files = app_home.join("mods/coach-composer").exists()
        || app_home.join("layouts/main-coach.json").exists()
        || state.main_coach_hash.is_some();

    let Some(bin) = found_bin else {
        let hint = if has_stale_coach_files {
            "Install Herdr from https://herdr.dev, or if you removed Herdr run `herdr-coach uninstall` to clean up non-destructively."
        } else {
            "Install Herdr (>= 0.1.21) from https://herdr.dev and ensure `herdr-app` is on PATH."
        };
        checks.push(DoctorCheck::fail(
            "Herdr binary",
            "Could not locate `herdr-app` binary on PATH or default install locations",
            hint,
        ));
        return (false, None);
    };

    let version = runner.herdr_version(app_home);
    match version {
        Some(ref ver) if is_version_older(ver, MIN_HERDR_VERSION) => {
            checks.push(DoctorCheck::fail(
                "Herdr version",
                format!(
                    "herdr-app {ver} at {} is older than minimum supported {MIN_HERDR_VERSION}",
                    bin.display()
                ),
                format!("Upgrade Herdr to >= {MIN_HERDR_VERSION}."),
            ));
            (true, version)
        }
        Some(ref ver) => {
            checks.push(DoctorCheck::ok(
                "Herdr version",
                format!("herdr-app {ver} (>= {MIN_HERDR_VERSION}) at {}", bin.display()),
            ));
            (true, version)
        }
        None => {
            checks.push(DoctorCheck::warn(
                "Herdr version",
                format!(
                    "Found herdr-app at {}, but could not parse `herdr-app --version`",
                    bin.display()
                ),
                "Verify `herdr-app --version` succeeds.",
            ));
            (true, None)
        }
    }
}

fn check_app_home(
    app_home: &Path,
    state: &PersistedState,
    herdr_bin_ok: bool,
    checks: &mut Vec<DoctorCheck>,
) -> bool {
    let main_layout = app_home.join("layouts").join("main.json");
    if app_home.is_dir() && main_layout.is_file() {
        checks.push(DoctorCheck::ok(
            "Herdr appHome",
            format!("{} (layouts/main.json present)", app_home.display()),
        ));
        return true;
    }

    let was_previously_installed =
        state.main_coach_hash.is_some() || state.synced_herdr_version.is_some();

    if was_previously_installed {
        checks.push(DoctorCheck::fail(
            "Herdr appHome",
            format!(
                "{} is missing despite a previous herdr-coach install (likely removed by `brew uninstall --zap herdr-app`)",
                app_home.display()
            ),
            if herdr_bin_ok {
                "Start Herdr once to recreate appHome, then rerun `herdr-coach install` (or run `herdr-coach uninstall` to remove herdr-coach)."
            } else {
                "Reinstall Herdr and rerun `herdr-coach install`, or run `herdr-coach uninstall` to clean up."
            },
        ));
    } else {
        checks.push(DoctorCheck::fail(
            "Herdr appHome",
            format!(
                "{} is not initialized (missing layouts/main.json)",
                app_home.display()
            ),
            "Start Herdr once and run `herdr-coach install`.",
        ));
    }
    false
}

fn check_installed_mods(app_home: &Path, app_home_ok: bool, checks: &mut Vec<DoctorCheck>) {
    if !app_home_ok {
        checks.push(DoctorCheck::fail(
            "Installed mods",
            "Mods missing because <appHome> is not initialized",
            "Run `herdr-coach install` after starting Herdr.",
        ));
        return;
    }

    let composer_dir = app_home.join("mods").join("coach-composer");
    let lookup_dir = app_home.join("mods").join("coach-lookup");

    let required_files = [
        composer_dir.join("mod.json"),
        composer_dir.join("main.js"),
        composer_dir.join("install.js"),
        lookup_dir.join("mod.json"),
        lookup_dir.join("main.js"),
    ];

    let missing: Vec<String> = required_files
        .iter()
        .filter(|p| !p.is_file())
        .map(|p| p.display().to_string())
        .collect();

    if !missing.is_empty() {
        checks.push(DoctorCheck::fail(
            "Installed mods",
            format!("Missing mod file(s): {}", missing.join(", ")),
            "Run `herdr-coach install` or `herdr-coach sync`.",
        ));
        return;
    }

    let composer_matches = std::fs::read(composer_dir.join("main.js"))
        .map(|b| b == COACH_COMPOSER_MAIN_JS)
        .unwrap_or(false);
    let lookup_matches = std::fs::read(lookup_dir.join("main.js"))
        .map(|b| b == COACH_LOOKUP_MAIN_JS)
        .unwrap_or(false);

    if composer_matches && lookup_matches {
        checks.push(DoctorCheck::ok(
            "Installed mods",
            "coach-composer and coach-lookup installed and in lockstep with binary",
        ));
    } else {
        checks.push(DoctorCheck::warn(
            "Installed mods",
            "Installed mod bundles differ from current herdr-coach binary",
            "Run `herdr-coach sync` to refresh embedded mods.",
        ));
    }
}

fn check_main_coach_layout(
    app_home: &Path,
    state: &PersistedState,
    detected_herdr_ver: Option<&str>,
    checks: &mut Vec<DoctorCheck>,
) {
    let layout_path = app_home.join("layouts").join("main-coach.json");
    let bytes = match std::fs::read(&layout_path) {
        Ok(b) => b,
        Err(_) => {
            checks.push(DoctorCheck::fail(
                "main-coach layout",
                format!("Missing {}", layout_path.display()),
                "Run `herdr-coach install` or `herdr-coach sync`.",
            ));
            return;
        }
    };

    let Ok(text) = std::str::from_utf8(&bytes) else {
        checks.push(DoctorCheck::fail(
            "main-coach layout",
            "layouts/main-coach.json is not valid UTF-8",
            "Run `herdr-coach sync` to regenerate it.",
        ));
        return;
    };
    if serde_json::from_str::<serde_json::Value>(text).is_err() || !text.contains("coach-composer")
    {
        checks.push(DoctorCheck::fail(
            "main-coach layout",
            "layouts/main-coach.json is invalid JSON or does not mount `coach-composer`",
            "Run `herdr-coach sync` (backs up existing file to main-coach.bak-<timestamp>).",
        ));
        return;
    }

    let actual_hash = sha256_hex(&bytes);
    let short_hash = &actual_hash[..12];
    let version_drifted = match (detected_herdr_ver, state.synced_herdr_version.as_deref()) {
        (Some(cur), Some(synced)) => cur != synced,
        _ => false,
    };

    match state.main_coach_hash.as_deref() {
        Some(recorded) if recorded == actual_hash => {
            if version_drifted {
                checks.push(DoctorCheck::warn(
                    "main-coach layout",
                    format!(
                        "main-coach.json matches hash {short_hash}, but Herdr updated ({} -> {})",
                        state.synced_herdr_version.as_deref().unwrap_or("?"),
                        detected_herdr_ver.unwrap_or("?")
                    ),
                    "Restart Herdr for automatic sync or run `herdr-coach sync`.",
                ));
            } else {
                checks.push(DoctorCheck::ok(
                    "main-coach layout",
                    format!(
                        "main-coach.json valid and matches recorded hash ({short_hash}, synced Herdr {})",
                        state.synced_herdr_version.as_deref().unwrap_or("unknown")
                    ),
                ));
            }
        }
        Some(_) => {
            let msg = if state.sync_needed || version_drifted {
                format!(
                    "main-coach.json has manual edits (hash {short_hash}) and Herdr updated"
                )
            } else {
                format!(
                    "main-coach.json has manual local edits (hash {short_hash} differs from generated hash)"
                )
            };
            checks.push(DoctorCheck::warn(
                "main-coach layout",
                msg,
                "Run `herdr-coach sync` to back up to main-coach.bak-<timestamp> and regenerate.",
            ));
        }
        None => {
            checks.push(DoctorCheck::warn(
                "main-coach layout",
                format!("main-coach.json present ({short_hash}), but no hash recorded in state.json"),
                "Run `herdr-coach sync` to record layout hash for auto-sync.",
            ));
        }
    }
}

fn check_install_js(
    app_home: &Path,
    current_exe: Option<&Path>,
    checks: &mut Vec<DoctorCheck>,
) -> Option<ParsedInstallJs> {
    let install_js_path = app_home
        .join("mods")
        .join("coach-composer")
        .join("install.js");
    let raw = match std::fs::read_to_string(&install_js_path) {
        Ok(s) => s,
        Err(_) => {
            checks.push(DoctorCheck::fail(
                "install.js",
                format!("Missing {}", install_js_path.display()),
                "Run `herdr-coach install` or `herdr-coach sync`.",
            ));
            return None;
        }
    };

    let parsed = parse_install_js(&raw);
    let Some(ref host_bin) = parsed.host_bin else {
        checks.push(DoctorCheck::fail(
            "install.js",
            "install.js is missing valid `HOST_BIN` export",
            "Run `herdr-coach sync` to regenerate install.js.",
        ));
        return Some(parsed);
    };

    let target = PathBuf::from(host_bin);
    if !target.is_file() {
        checks.push(DoctorCheck::fail(
            "install.js",
            format!("install.js HOST_BIN points to missing binary `{host_bin}`"),
            "Run `herdr-coach sync` to update install.js with the current binary path.",
        ));
        return Some(parsed);
    }

    if let Some(cur) = current_exe {
        let cur_canon = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
        let tgt_canon = std::fs::canonicalize(&target).unwrap_or_else(|_| target.clone());
        if cur_canon != tgt_canon {
            checks.push(DoctorCheck::warn(
                "install.js",
                format!(
                    "install.js points to `{host_bin}`, which differs from running binary `{}`",
                    cur.display()
                ),
                "Run `herdr-coach sync` if you want mods to launch this binary.",
            ));
            return Some(parsed);
        }
    }

    checks.push(DoctorCheck::ok(
        "install.js",
        format!("HOST_BIN = {host_bin}"),
    ));
    Some(parsed)
}

async fn check_wsl_interop(
    app_home: &Path,
    parsed_install_js: Option<&ParsedInstallJs>,
    checks: &mut Vec<DoctorCheck>,
) {
    let wsl_setting = read_herdr_wsl_setting(app_home);

    #[cfg(not(windows))]
    {
        let _ = (parsed_install_js, wsl_setting);
        checks.push(DoctorCheck::skip(
            "Windows WSL interop",
            "Not applicable on non-Windows host",
        ));
    }

    #[cfg(windows)]
    {
        let Some(distro) = wsl_setting else {
            checks.push(DoctorCheck::skip(
                "Windows WSL interop",
                "Herdr WSL mode not enabled in settings.json",
            ));
            return;
        };

        let Some(wsl_bin) = parsed_install_js.and_then(|p| p.wsl_bin.as_deref()) else {
            checks.push(DoctorCheck::fail(
                "Windows WSL interop",
                "Herdr WSL mode is enabled, but install.js has no `/mnt/<drive>/...` WSL_BIN",
                "Run `herdr-coach sync` from Windows so install.js records WSL_BIN.",
            ));
            return;
        };

        let mut cmd = AsyncCommand::new("wsl.exe");
        if !distro.is_empty() {
            cmd.args(["-d", &distro]);
        }
        cmd.args(["--", wsl_bin, "--version"]);
        cmd.kill_on_drop(true);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        match tokio::time::timeout(Duration::from_secs(5), cmd.output()).await {
            Ok(Ok(out)) if out.status.success() => {
                // Also verify host 127.0.0.1 loopback bind works for WS bridge.
                match std::net::TcpListener::bind(("127.0.0.1", 0)) {
                    Ok(_) => checks.push(DoctorCheck::ok(
                        "Windows WSL interop",
                        format!("WSL interop launched `{wsl_bin}` and 127.0.0.1 loopback is reachable"),
                    )),
                    Err(err) => checks.push(DoctorCheck::fail(
                        "Windows WSL interop",
                        format!("WSL launched binary, but 127.0.0.1 loopback bind failed: {err}"),
                        "Check Windows firewall / loopback networking configuration.",
                    )),
                }
            }
            Ok(Ok(out)) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                checks.push(DoctorCheck::fail(
                    "Windows WSL interop",
                    format!(
                        "WSL interop failed launching `{wsl_bin}` (exit {:?}): {}",
                        out.status.code(),
                        stderr.trim()
                    ),
                    "Ensure `/etc/wsl.conf` has `[interop] enabled=true` inside WSL and restart WSL (`wsl --shutdown`).",
                ));
            }
            Ok(Err(err)) => {
                checks.push(DoctorCheck::fail(
                    "Windows WSL interop",
                    format!("Could not invoke `wsl.exe`: {err}"),
                    "Ensure Windows Subsystem for Linux is installed and `wsl.exe` is on PATH.",
                ));
            }
            Err(_) => {
                checks.push(DoctorCheck::fail(
                    "Windows WSL interop",
                    format!("Timed out waiting for WSL interop to launch `{wsl_bin}`"),
                    "Ensure WSL is responsive (`wsl --status`) and `[interop] enabled=true` in `/etc/wsl.conf`.",
                ));
            }
        }
    }
}

async fn check_running_daemon(coach_home: &Path, checks: &mut Vec<DoctorCheck>) {
    match reset_daemon_circuit_breaker(coach_home).await {
        DaemonCircuitReset::Reset { was_open: true } => {
            checks.push(DoctorCheck::ok(
                "Companion Daemon",
                "Running daemon reachable; reset open ACP circuit breaker",
            ));
        }
        DaemonCircuitReset::Reset { was_open: false } => {
            checks.push(DoctorCheck::ok(
                "Companion Daemon",
                "Running daemon reachable (ACP circuit breaker healthy)",
            ));
        }
        DaemonCircuitReset::NotRunning => {
            checks.push(DoctorCheck::skip(
                "Companion Daemon",
                "Not currently running (started on demand by Herdr)",
            ));
        }
        DaemonCircuitReset::Unreachable(reason) => {
            checks.push(DoctorCheck::warn(
                "Companion Daemon",
                format!("Could not contact running daemon: {reason}"),
                "Run `herdr-coach sync` or restart Herdr if protocol mismatch persists.",
            ));
        }
    }
}

fn check_config_schema(
    coach_home: &Path,
    checks: &mut Vec<DoctorCheck>,
) -> Option<LoadedCoachConfig> {
    let cfg_path = config_path(coach_home);
    match load_coach_config_strict(coach_home) {
        Ok(loaded) => {
            let source_note = if cfg_path.is_file() {
                cfg_path.display().to_string()
            } else {
                "defaults (config.toml not yet created)".to_string()
            };
            let model = loaded.backend.model_name();
            let backend = loaded.backend.backend_name();
            let model_suffix = if model.is_empty() {
                String::new()
            } else {
                format!(", model `{model}`")
            };
            checks.push(DoctorCheck::ok(
                "config.toml schema",
                format!("Valid ({source_note}); active backend `{backend}`{model_suffix}"),
            ));
            Some(loaded)
        }
        Err(err_msg) => {
            checks.push(DoctorCheck::fail(
                "config.toml schema",
                err_msg,
                format!("Fix {} or run `herdr-coach config show`.", cfg_path.display()),
            ));
            None
        }
    }
}

fn check_credentials(
    coach_home: &Path,
    backend: &ResolvedBackend,
    checks: &mut Vec<DoctorCheck>,
) {
    match backend {
        ResolvedBackend::Antigravity(cfg) => match cfg.auth {
            AntigravityAuthMode::AgyLogin => {
                checks.push(DoctorCheck::ok(
                    "Credentials",
                    "antigravity uses `agy-login` (ambient GEMINI_API_KEY stripped)",
                ));
            }
            AntigravityAuthMode::GeminiApiKey => {
                match resolve_backend_secret(Some(coach_home), "antigravity", Some("GEMINI_API_KEY"))
                {
                    Ok(Some(secret)) => {
                        let src = match secret.source {
                            SecretSource::Env(v) => format!("env:{v}"),
                            SecretSource::SecretsFile => "secrets.toml".to_string(),
                        };
                        checks.push(DoctorCheck::ok(
                            "Credentials",
                            format!(
                                "antigravity (`gemini-api-key`) present via {src} ({})",
                                mask_secret(&secret.value)
                            ),
                        ));
                    }
                    Ok(None) => checks.push(DoctorCheck::fail(
                        "Credentials",
                        "Missing GEMINI_API_KEY for `antigravity` (auth = \"gemini-api-key\")",
                        "Export GEMINI_API_KEY or run `herdr-coach auth set antigravity --stdin`.",
                    )),
                    Err(err) => checks.push(DoctorCheck::fail(
                        "Credentials",
                        format!("Failed to read secrets.toml: {err}"),
                        "Check `herdr-coach auth status`.",
                    )),
                }
            }
        },
        ResolvedBackend::OpenAiCompat(cfg) => match cfg.api_key_env.as_deref() {
            None => {
                checks.push(DoctorCheck::ok(
                    "Credentials",
                    format!("`{}` requires no API key (keyless)", cfg.name),
                ));
            }
            Some(env_name) => {
                match resolve_backend_secret(Some(coach_home), &cfg.name, Some(env_name)) {
                    Ok(Some(secret)) => {
                        let src = match secret.source {
                            SecretSource::Env(v) => format!("env:{v}"),
                            SecretSource::SecretsFile => "secrets.toml".to_string(),
                        };
                        checks.push(DoctorCheck::ok(
                            "Credentials",
                            format!(
                                "`{}` API key present via {src} ({})",
                                cfg.name,
                                mask_secret(&secret.value)
                            ),
                        ));
                    }
                    Ok(None) => checks.push(DoctorCheck::fail(
                        "Credentials",
                        format!("Missing API key for `{}` ({env_name})", cfg.name),
                        format!(
                            "Export {env_name} or run `herdr-coach auth set {} --stdin`.",
                            cfg.name
                        ),
                    )),
                    Err(err) => checks.push(DoctorCheck::fail(
                        "Credentials",
                        format!("Failed to read secrets.toml: {err}"),
                        "Check `herdr-coach auth status`.",
                    )),
                }
            }
        },
        ResolvedBackend::Unconfigured { reason, hint, .. } => {
            checks.push(DoctorCheck::fail("Credentials", reason.clone(), hint.clone()));
        }
    }
}

async fn check_backend_reachability(
    coach_home: &Path,
    backend: &ResolvedBackend,
    checks: &mut Vec<DoctorCheck>,
) {
    match backend {
        ResolvedBackend::Antigravity(cfg) => {
            let discovered = cfg
                .resolved_binary
                .clone()
                .or_else(|| discover_agy_binary(cfg.binary_path.as_deref()));
            let Some(bin) = discovered else {
                checks.push(DoctorCheck::fail(
                    "Backend reachability",
                    "Antigravity CLI (`agy`) binary not found",
                    "Install `agy`, set [backends.antigravity].binary_path, or run `herdr-coach use <backend>`.",
                ));
                return;
            };
            let mut cmd = AsyncCommand::new(&bin);
            cmd.arg("--version").kill_on_drop(true);
            #[cfg(windows)]
            {
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            match tokio::time::timeout(Duration::from_secs(5), cmd.output()).await {
                Ok(Ok(out)) if out.status.success() => {
                    let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    let label = if ver.is_empty() {
                        bin.display().to_string()
                    } else {
                        format!("{ver} at {}", bin.display())
                    };
                    checks.push(DoctorCheck::ok(
                        "Backend reachability",
                        format!("Antigravity CLI reachable ({label})"),
                    ));
                }
                Ok(Ok(out)) => {
                    checks.push(DoctorCheck::warn(
                        "Backend reachability",
                        format!(
                            "Found `agy` at {}, but `agy --version` exited {:?}",
                            bin.display(),
                            out.status.code()
                        ),
                        "Run `herdr-coach doctor --probe` to verify live ACP turn.",
                    ));
                }
                Ok(Err(err)) => {
                    checks.push(DoctorCheck::fail(
                        "Backend reachability",
                        format!("Failed to execute `agy` at {}: {err}", bin.display()),
                        "Verify permissions on `agy` binary.",
                    ));
                }
                Err(_) => {
                    checks.push(DoctorCheck::warn(
                        "Backend reachability",
                        format!("`agy --version` timed out at {}", bin.display()),
                        "Run `herdr-coach doctor --probe` to test ACP startup.",
                    ));
                }
            }
        }
        ResolvedBackend::OpenAiCompat(cfg) => {
            check_openai_endpoint_reachability(coach_home, cfg, checks).await;
        }
        ResolvedBackend::Unconfigured { reason, hint, .. } => {
            checks.push(DoctorCheck::fail(
                "Backend reachability",
                reason.clone(),
                hint.clone(),
            ));
        }
    }
}

async fn check_openai_endpoint_reachability(
    coach_home: &Path,
    cfg: &OpenAiCompatConfig,
    checks: &mut Vec<DoctorCheck>,
) {
    let models_url = format!("{}/models", cfg.base_url.trim_end_matches('/'));
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .user_agent(format!("herdr-coach/{DAEMON_VERSION}"));
    if crate::config::coach_config::is_loopback_base_url(&cfg.base_url) {
        builder = builder.no_proxy();
    }
    let client = match builder.build() {
        Ok(c) => c,
        Err(err) => {
            checks.push(DoctorCheck::fail(
                "Backend reachability",
                format!("Failed to build HTTP client: {err}"),
                "Check TLS / system network setup.",
            ));
            return;
        }
    };

    let mut req = client.get(&models_url);
    if let Some(env_name) = cfg.api_key_env.as_deref() {
        if let Ok(Some(secret)) =
            resolve_backend_secret(Some(coach_home), &cfg.name, Some(env_name))
        {
            req = req.bearer_auth(secret.value);
        }
    }

    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            if status.is_success() || status.as_u16() == 404 || status.as_u16() == 405 {
                checks.push(DoctorCheck::ok(
                    "Backend reachability",
                    format!("Endpoint {} reachable (HTTP {})", cfg.base_url, status.as_u16()),
                ));
            } else if status.as_u16() == 401 || status.as_u16() == 403 {
                checks.push(DoctorCheck::fail(
                    "Backend reachability",
                    format!(
                        "Endpoint {} reachable, but auth rejected (HTTP {})",
                        cfg.base_url,
                        status.as_u16()
                    ),
                    format!(
                        "Check your API key via `herdr-coach auth status` or `herdr-coach auth set {} --stdin`.",
                        cfg.name
                    ),
                ));
            } else {
                checks.push(DoctorCheck::warn(
                    "Backend reachability",
                    format!(
                        "Endpoint {} returned HTTP {}",
                        cfg.base_url,
                        status.as_u16()
                    ),
                    "Run `herdr-coach doctor --probe` to test a live completion turn.",
                ));
            }
        }
        Err(err) => {
            checks.push(DoctorCheck::fail(
                "Backend reachability",
                format!("Endpoint {} unreachable: {err}", cfg.base_url),
                if crate::config::coach_config::is_loopback_base_url(&cfg.base_url) {
                    format!(
                        "Ensure your local server (`{}`) is running at {}.",
                        cfg.name, cfg.base_url
                    )
                } else {
                    format!(
                        "Verify network connectivity and base_url for `{}`.",
                        cfg.name
                    )
                },
            ));
        }
    }
}

async fn run_live_probe(
    coach_home: &Path,
    loaded: &LoadedCoachConfig,
    checks: &mut Vec<DoctorCheck>,
) {
    let provider: Box<dyn CoachProvider> = match &loaded.backend {
        ResolvedBackend::OpenAiCompat(oai_cfg) => {
            match OpenAiCompatAdapter::new_with_coach_home(
                oai_cfg.clone(),
                coach_home.to_path_buf(),
            ) {
                Ok(adapter) => Box::new(adapter),
                Err(err) => {
                    checks.push(DoctorCheck::fail(
                        "Live probe",
                        format!("auth: setup_required — {}", err.message),
                        err.hint,
                    ));
                    return;
                }
            }
        }
        ResolvedBackend::Antigravity(agy_cfg) => {
            let Some(binary_path) = agy_cfg
                .resolved_binary
                .clone()
                .or_else(|| discover_agy_binary(agy_cfg.binary_path.as_deref()))
            else {
                checks.push(DoctorCheck::fail(
                    "Live probe",
                    "auth: setup_required — Antigravity CLI (`agy`) not found",
                    "Install `agy` or switch backends with `herdr-coach use <name>`.",
                ));
                return;
            };
            Box::new(AntigravityAcpAdapter::new(AntigravityAcpConfig {
                name: "antigravity".to_string(),
                binary_path,
                model: agy_cfg.model.clone(),
                thought_level: agy_cfg.thought_level.clone(),
                auth: agy_cfg.auth,
                coach_home: coach_home.to_path_buf(),
                timeouts: agy_cfg.timeouts.clone(),
            }))
        }
        ResolvedBackend::Unconfigured { reason, hint, .. } => {
            checks.push(DoctorCheck::fail(
                "Live probe",
                format!("auth: setup_required — {reason}"),
                hint.clone(),
            ));
            return;
        }
    };

    let started = Instant::now();
    let req = CompletionRequest {
        task: CoachTask::SelectionLookup,
        system_prompt: SYSTEM_PROMPT_V1.to_string(),
        user_prompt: build_selection_lookup_user_message("hello", "", "", None),
        temperature: 0.1,
        max_tokens: 180,
        json_schema_name: "selection_lookup_v1",
        json_schema: selection_lookup_schema(),
        total_deadline: Some(started + Duration::from_millis(loaded.timeouts.total_ms)),
        retry_budget: None,
    };

    let (chunk_tx, mut chunk_rx) = mpsc::channel::<String>(32);
    let cancel = CancellationToken::new();

    let collector = tokio::spawn(async move {
        let mut ttft: Option<u64> = None;
        let mut total_bytes = 0usize;
        while let Some(chunk) = chunk_rx.recv().await {
            if !chunk.is_empty() {
                if ttft.is_none() {
                    ttft = Some(started.elapsed().as_millis() as u64);
                }
                total_bytes += chunk.len();
            }
        }
        (ttft, total_bytes)
    });

    let probe_res = provider.stream_completion(req, chunk_tx, cancel).await;
    let (ttft_ms, total_bytes) = collector.await.unwrap_or((None, 0));
    let total_ms = started.elapsed().as_millis() as u64;
    provider.shutdown().await;

    match probe_res {
        Ok(()) => {
            let ttft_display = ttft_ms.unwrap_or(total_ms);
            checks.push(DoctorCheck::ok(
                "Live probe",
                format!(
                    "backend `{}` ({}) — auth: ok, TTFT: {ttft_display}ms, total: {total_ms}ms ({total_bytes} bytes)",
                    provider.backend_name(),
                    provider.model_name()
                ),
            ));
        }
        Err(err) => {
            let auth_status = match err.class {
                ErrorClass::AuthFailed => "auth: failed",
                ErrorClass::SetupRequired => "auth: setup_required",
                ErrorClass::QuotaOrRateLimited => "auth: ok (quota/rate limited)",
                ErrorClass::TransientOrProcessError => "auth: unknown (transport/process error)",
            };
            checks.push(DoctorCheck::fail(
                "Live probe",
                format!(
                    "backend `{}` ({}) — {auth_status}, TTFT: n/a ({total_ms}ms) — {}",
                    provider.backend_name(),
                    provider.model_name(),
                    err.message
                ),
                err.hint,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn parses_install_js_host_and_wsl_bin_exports() {
        let js = r#"// Generated by herdr-coach — do not commit.
export const HOST_BIN = "C:\\Users\\dev\\herdr-coach.exe";
export const WSL_BIN = "/mnt/c/Users/dev/herdr-coach.exe";
"#;
        let parsed = parse_install_js(js);
        assert_eq!(
            parsed.host_bin.as_deref(),
            Some(r"C:\Users\dev\herdr-coach.exe")
        );
        assert_eq!(
            parsed.wsl_bin.as_deref(),
            Some("/mnt/c/Users/dev/herdr-coach.exe")
        );
    }

    #[test]
    fn reads_herdr_wsl_setting_from_settings_json() {
        let dir = TempDir::new().unwrap();
        assert_eq!(read_herdr_wsl_setting(dir.path()), None);

        std::fs::write(dir.path().join("settings.json"), r#"{"wsl":"Ubuntu-24.04"}"#).unwrap();
        assert_eq!(
            read_herdr_wsl_setting(dir.path()).as_deref(),
            Some("Ubuntu-24.04")
        );

        std::fs::write(
            dir.path().join("settings.json"),
            "\u{feff}{\"wsl\":\"Ubuntu-22.04\"}",
        )
        .unwrap();
        assert_eq!(
            read_herdr_wsl_setting(dir.path()).as_deref(),
            Some("Ubuntu-22.04")
        );

        std::fs::write(dir.path().join("settings.json"), r#"{"wsl":false}"#).unwrap();
        assert_eq!(read_herdr_wsl_setting(dir.path()), None);
    }
}
