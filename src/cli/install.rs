use crate::config::{resolve_app_home, resolve_coach_home};
use crate::herdr::installer::{install_transactional, InstallOptions};
use crate::herdr::keys::{
    apply_keys_install, KeyPlatform, KeysInstallMode, KeysInstallOptions,
};
use crate::herdr::SystemHerdrAppRunner;
use anyhow::{Context, Result};
use std::io::{self, BufReader, IsTerminal};

pub fn is_interactive_stdin() -> bool {
    io::stdin().is_terminal()
        || std::env::var("HERDR_COACH_FORCE_INTERACTIVE").as_deref() == Ok("1")
}

pub fn cmd_install(keys: bool, no_keys: bool, yes: bool) -> Result<()> {
    let app_home = resolve_app_home()?;
    let coach_home = resolve_coach_home()?;
    let binary_path = std::env::current_exe().context("resolve current executable path")?;
    let interactive = is_interactive_stdin();

    let keys_mode = if no_keys {
        KeysInstallMode::Skip
    } else if keys {
        KeysInstallMode::ForceWithKeys
    } else if interactive {
        KeysInstallMode::InteractivePrompt
    } else {
        KeysInstallMode::Skip
    };

    let opts = InstallOptions {
        app_home: app_home.clone(),
        coach_home,
        binary_path,
        no_keys: keys_mode == KeysInstallMode::Skip,
    };

    let runner = SystemHerdrAppRunner;
    let report = install_transactional(&opts, &runner)?;

    println!(
        "Installed Herdr Coach mods and layout into {}",
        report.app_home.display()
    );
    println!("  Layout: {}", report.main_coach_path.display());
    if let Some(ver) = report.synced_herdr_version.as_deref() {
        println!("  Herdr version recorded: {ver}");
    }
    if report.switched_layout {
        println!("  Switched active Herdr window to layout \"main-coach\".");
    } else {
        println!(
            "  Next: switch Herdr to \"main-coach\" via `herdr-app do layout.switch '{{\"name\":\"main-coach\"}}'` or Cmd+Shift+L / Ctrl+Shift+L."
        );
    }

    let keys_opts = KeysInstallOptions {
        mode: keys_mode,
        assume_yes: yes,
        platform: KeyPlatform::current(),
    };
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    let keys_report = apply_keys_install(&app_home, &keys_opts, &mut reader, &mut writer)?;
    drop(writer);
    drop(reader);

    if keys_report.modified {
        if let Some(bak) = keys_report.backup_path {
            println!("  keys.json backup: {}", bak.display());
        }
        println!("  keys.json added: {}", keys_report.added_keys.join(", "));
    } else if no_keys {
        println!("  keys.json: left untouched (--no-keys).");
    } else if keys_report.declined {
        println!("  keys.json: left untouched (declined; use Command Palette \"Toggle Prompt Coach\").");
    } else if !keys_report.skipped_conflicts.is_empty() {
        println!(
            "  keys.json: left conflicting bindings untouched ({}).",
            keys_report.skipped_conflicts.join(", ")
        );
    } else if keys_mode == KeysInstallMode::Skip {
        println!("  keys.json: left untouched (non-interactive; pass --keys to add global toggle).");
    } else {
        println!("  keys.json: already up to date.");
    }

    Ok(())
}
