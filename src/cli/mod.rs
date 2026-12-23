pub mod auth;
pub mod config_cmd;
pub mod doctor;
pub mod ensure;
pub mod install;
pub mod sync;
pub mod uninstall;
pub mod update;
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
        /// Add global toggle shortcut to Herdr's keys.json (required for non-interactive key edits).
        #[arg(long, alias = "with-keys", conflicts_with = "no_keys")]
        keys: bool,
        /// Leave Herdr's keys.json untouched (recommended default for scripts/agents).
        #[arg(long, conflicts_with = "keys")]
        no_keys: bool,
        /// Auto-confirm interactive prompts (including overwriting conflicting keys.json bindings when combined with --keys).
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Refresh embedded mods, install.js, and regenerate `main-coach` (backing up user edits).
    Sync,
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
    /// Run zero-quota diagnostics (or a minimal live Coach Backend turn with --probe).
    Doctor {
        /// Execute a minimal live turn against the active Coach Backend and report auth status & TTFT.
        #[arg(long)]
        probe: bool,
    },
    /// Download and verify the latest GitHub Release, atomically replace binary, and run sync.
    Update {
        /// Re-download and reinstall even if the current version matches the latest release.
        #[arg(long)]
        force: bool,
    },
    /// Cleanly uninstall Herdr mods, unedited layout, optional keys.json bindings, and script binary.
    Uninstall {
        /// Also delete `~/.config/herdr-coach/` (config.toml, secrets.toml, state.json).
        #[arg(long)]
        purge: bool,
        /// Auto-confirm prompts (e.g. removing Herdr Coach bindings from keys.json).
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

pub fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::Install { keys, no_keys, yes } => install::cmd_install(keys, no_keys, yes),
        Commands::Sync => sync::cmd_sync(),
        Commands::Ensure { idle_grace_ms } => ensure::cmd_ensure(idle_grace_ms),
        Commands::Daemon {
            coach_home,
            idle_grace_ms,
        } => ensure::cmd_daemon(coach_home, idle_grace_ms),
        Commands::Use { name } => use_cmd::cmd_use(name),
        Commands::Auth(args) => auth::cmd_auth(args),
        Commands::Config(args) => config_cmd::cmd_config(args),
        Commands::Doctor { probe } => doctor::cmd_doctor(probe),
        Commands::Update { force } => update::cmd_update(force),
        Commands::Uninstall { purge, yes } => uninstall::cmd_uninstall(purge, yes),
    }
}
