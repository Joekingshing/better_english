use crate::config::coach_config::{
    config_path, render_effective_config_show, STARTER_CONFIG_TOML,
};
use crate::config::resolve_coach_home;
use anyhow::{anyhow, Context, Result};
use clap::{Args, Subcommand};

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Print the resolved Coach configuration directory (`<coachHome>`).
    Path,
    /// Print the effective merged configuration (presets + overrides) with secrets masked.
    Show,
    /// Write a commented starter config.toml into `<coachHome>`.
    Init {
        /// Overwrite an existing config.toml.
        #[arg(long)]
        force: bool,
    },
}

pub fn cmd_config(args: ConfigArgs) -> Result<()> {
    let coach_home = resolve_coach_home()?;
    match args.command {
        ConfigCommand::Path => {
            println!("{}", coach_home.display());
            Ok(())
        }
        ConfigCommand::Show => {
            let rendered = render_effective_config_show(&coach_home)?;
            print!("{rendered}");
            Ok(())
        }
        ConfigCommand::Init { force } => {
            let path = config_path(&coach_home);
            if path.exists() && !force {
                return Err(anyhow!(
                    "{} already exists (pass `--force` to overwrite)",
                    path.display()
                ));
            }
            std::fs::create_dir_all(&coach_home)
                .with_context(|| format!("create directory {}", coach_home.display()))?;
            std::fs::write(&path, STARTER_CONFIG_TOML)
                .with_context(|| format!("write starter config at {}", path.display()))?;
            println!("Initialized starter config at {}", path.display());
            Ok(())
        }
    }
}
