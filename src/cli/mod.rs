pub mod auth;
pub mod config_cmd;
pub mod ensure;
pub mod install;
pub mod use_cmd;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "herdr-coach",
    version,
    about = "Herdr Coach Companion Daemon and CLI"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Transactionally install embedded Herdr mods and cloned `main-coach` layout.
    Install {
        /// Leave Herdr's keys.json untouched (recommended default).
        #[arg(long)]
        no_keys: bool,
    },
    /// Ensure the detached Companion Daemon is running and print connection JSON.
    Ensure {
        /// Override idle shutdown grace period in milliseconds (default: 45000).
        #[arg(long)]
        idle_grace_ms: Option<u64>,
    },
    /// Internal long-running Companion Daemon server entrypoint.
    Daemon {
        /// Override Companion Daemon home directory.
        #[arg(long)]
        coach_home: Option<PathBuf>,
        /// Override idle shutdown grace period in milliseconds (default: 45000).
        #[arg(long)]
        idle_grace_ms: Option<u64>,
    },
    /// Switch the active Coach Backend in config.toml (comment-preserving).
    Use {
        /// Target Coach Backend preset or custom name.
        name: String,
    },
    /// Manage unsigned-v1 BYOK credentials in secrets.toml.
    Auth(auth::AuthArgs),
    /// Inspect or initialize Companion Daemon configuration.
    Config(config_cmd::ConfigArgs),
}

pub fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::Install { no_keys } => install::cmd_install(no_keys),
        Commands::Ensure { idle_grace_ms } => ensure::cmd_ensure(idle_grace_ms),
        Commands::Daemon {
            coach_home,
            idle_grace_ms,
        } => ensure::cmd_daemon(coach_home, idle_grace_ms),
        Commands::Use { name } => use_cmd::cmd_use(name),
        Commands::Auth(args) => auth::cmd_auth(args),
        Commands::Config(args) => config_cmd::cmd_config(args),
    }
}
