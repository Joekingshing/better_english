use crate::config::{resolve_app_home, resolve_coach_home};
use crate::herdr::installer::{install_transactional, InstallOptions};
use crate::herdr::SystemHerdrAppRunner;
use anyhow::{Context, Result};

pub fn cmd_install(no_keys: bool) -> Result<()> {
    let app_home = resolve_app_home()?;
    let coach_home = resolve_coach_home()?;
    let binary_path = std::env::current_exe().context("resolve current executable path")?;

    let opts = InstallOptions {
        app_home,
        coach_home,
        binary_path,
        no_keys,
    };

    let runner = SystemHerdrAppRunner;
    let report = install_transactional(&opts, &runner)?;

    println!(
        "Installed Herdr Coach mods and layout into {}",
        report.app_home.display()
    );
    println!("  Layout: {}", report.main_coach_path.display());
    if report.switched_layout {
        println!("  Switched active Herdr window to layout \"main-coach\".");
    } else {
        println!(
            "  Next: switch Herdr to \"main-coach\" via `herdr-app do layout.switch '{{\"name\":\"main-coach\"}}'` or Cmd/Ctrl+Shift+L."
        );
    }
    if opts.no_keys {
        println!("  keys.json: left untouched (--no-keys).");
    } else {
        println!("  keys.json: left untouched (use Command Palette \"Toggle Prompt Coach\").");
    }

    Ok(())
}
