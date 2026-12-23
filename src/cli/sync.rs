use crate::config::{resolve_app_home, resolve_coach_home};
use crate::herdr::installer::{sync_transactional, InstallOptions};
use crate::herdr::SystemHerdrAppRunner;
use anyhow::{Context, Result};

pub fn cmd_sync() -> Result<()> {
    let app_home = resolve_app_home()?;
    let coach_home = resolve_coach_home()?;
    let binary_path = std::env::current_exe().context("resolve current executable path")?;

    let opts = InstallOptions {
        app_home,
        coach_home,
        binary_path,
        no_keys: true,
    };

    let runner = SystemHerdrAppRunner;
    let report = sync_transactional(&opts, &runner)?;

    println!(
        "Synced Herdr Coach mods and layout into {}",
        report.app_home.display()
    );
    if let Some(backup) = report.backed_up_layout {
        println!(
            "  Backed up user-edited layout to {}",
            backup.display()
        );
    }
    println!("  Layout: {}", report.main_coach_path.display());
    if let Some(ver) = report.synced_herdr_version {
        println!("  Synced Herdr version: {ver}");
    }
    println!("  Verified both mods via `herdr-app check`.");

    Ok(())
}
