use crate::config::coach_config::{
    builtin_backend_names, load_coach_config, read_raw_config_backends_summary,
};
use crate::config::resolve_coach_home;
use crate::config::secrets::{
    mask_secret, resolve_backend_secret, secrets_path, validate_backend_name, SecretSource,
    SecretsStore,
};
use anyhow::{anyhow, Context, Result};
use clap::{Args, Subcommand};
use std::collections::BTreeSet;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::Path;

#[derive(Debug, Args)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub command: AuthCommand,
}

#[derive(Debug, Subcommand)]
pub enum AuthCommand {
    /// Store a BYOK API key for a Coach Backend (reads from hidden stdin or --stdin; never positional args).
    Set {
        /// Target Coach Backend name (e.g. deepseek, openai, gemini, antigravity, or custom name).
        name: String,
        /// Read the API key non-interactively from stdin.
        #[arg(long)]
        stdin: bool,
    },
    /// Remove a stored API key from secrets.toml.
    Unset {
        /// Target Coach Backend name.
        name: String,
    },
    /// Display masked credential presence and source (env / secrets.toml / agy-login).
    Status,
}

pub fn cmd_auth(args: AuthArgs) -> Result<()> {
    let coach_home = resolve_coach_home()?;
    match args.command {
        AuthCommand::Set { name, stdin } => cmd_auth_set(&coach_home, &name, stdin),
        AuthCommand::Unset { name } => cmd_auth_unset(&coach_home, &name),
        AuthCommand::Status => cmd_auth_status(&coach_home),
    }
}

fn cmd_auth_set(coach_home: &Path, name: &str, from_stdin: bool) -> Result<()> {
    validate_backend_name(name)?;
    let secret = read_secret_from_input(name, from_stdin)?;
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("API key must not be empty"));
    }

    let mut store = SecretsStore::load(coach_home)?;
    store.set(coach_home, name, trimmed)?;

    let path = secrets_path(coach_home);
    println!(
        "Stored API key for `{name}` in {} (masked: {})",
        path.display(),
        mask_secret(trimmed)
    );
    Ok(())
}

fn cmd_auth_unset(coach_home: &Path, name: &str) -> Result<()> {
    validate_backend_name(name)?;
    let mut store = SecretsStore::load(coach_home)?;
    if store.unset(coach_home, name)? {
        println!("Removed stored API key for `{name}` from secrets.toml");
    } else {
        println!("No stored API key found for `{name}` in secrets.toml");
    }
    Ok(())
}

fn cmd_auth_status(coach_home: &Path) -> Result<()> {
    let loaded = load_coach_config(coach_home);
    if let Some(warning) = loaded.config_warning.as_deref() {
        eprintln!("Warning: {warning}");
    }

    let store = SecretsStore::load(coach_home)?;
    let summary = read_raw_config_backends_summary(coach_home);

    let mut names = BTreeSet::new();
    for builtin in builtin_backend_names() {
        names.insert(builtin.to_string());
    }
    for custom in summary.backends.keys() {
        names.insert(custom.clone());
    }
    for stored in store.list_names() {
        names.insert(stored);
    }

    println!("Active backend: {}", summary.active_backend);
    println!("Secrets file:   {}", secrets_path(coach_home).display());
    println!();

    for name in names {
        let marker = if name == summary.active_backend {
            "*"
        } else {
            " "
        };

        if name == "antigravity" {
            let auth_mode = summary
                .antigravity_auth
                .as_deref()
                .unwrap_or("agy-login");
            if auth_mode == "gemini-api-key" {
                let resolved = resolve_backend_secret(
                    Some(coach_home),
                    "antigravity",
                    Some("GEMINI_API_KEY"),
                )?;
                let status = format_secret_status(resolved.as_ref(), Some("GEMINI_API_KEY"), &store, "antigravity");
                println!("{marker} {name:<14} {status} (auth=gemini-api-key)");
            } else {
                println!("{marker} {name:<14} configured via agy-login (strips ambient GEMINI_API_KEY)");
            }
            continue;
        }

        let api_key_env = summary
            .backends
            .get(&name)
            .and_then(|b| b.api_key_env.as_deref());
        let resolved = resolve_backend_secret(Some(coach_home), &name, api_key_env)?;
        let status = format_secret_status(resolved.as_ref(), api_key_env, &store, &name);
        println!("{marker} {name:<14} {status}");
    }

    Ok(())
}

fn format_secret_status(
    resolved: Option<&crate::config::secrets::ResolvedSecret>,
    api_key_env: Option<&str>,
    store: &SecretsStore,
    name: &str,
) -> String {
    match resolved {
        Some(secret) => match &secret.source {
            SecretSource::Env(var) => {
                let shadow = if store.contains_key(name) {
                    " [overrides secrets.toml]"
                } else {
                    ""
                };
                format!("present  source=env ({var})  masked={}{shadow}", mask_secret(&secret.value))
            }
            SecretSource::SecretsFile => {
                format!("present  source=secrets.toml  masked={}", mask_secret(&secret.value))
            }
        },
        None => match api_key_env {
            Some(env_name) => format!("missing  (set {env_name} or run `herdr-coach auth set {name} --stdin`)"),
            None => "keyless  (no API key required)".to_string(),
        },
    }
}

fn read_secret_from_input(name: &str, force_stdin: bool) -> Result<String> {
    let stdin = io::stdin();
    if force_stdin || !stdin.is_terminal() {
        let mut buf = String::new();
        stdin
            .lock()
            .read_to_string(&mut buf)
            .context("read API key from stdin")?;
        return Ok(buf);
    }

    // Interactive TTY prompt with echo disabled.
    eprint!("Enter API key for `{name}`: ");
    io::stderr().flush().ok();
    let line = read_line_hidden()?;
    eprintln!();
    Ok(line)
}

#[cfg(unix)]
fn read_line_hidden() -> Result<String> {
    use std::os::unix::io::AsRawFd;

    struct TermiosGuard {
        fd: libc::c_int,
        orig: libc::termios,
    }
    impl Drop for TermiosGuard {
        fn drop(&mut self) {
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSANOW, &self.orig);
            }
        }
    }

    let stdin = io::stdin();
    let fd = stdin.as_raw_fd();
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
        return Err(anyhow!(
            "failed to read terminal attributes: {}",
            io::Error::last_os_error()
        ));
    }
    let mut no_echo = orig;
    no_echo.c_lflag &= !libc::ECHO;
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &no_echo) } != 0 {
        return Err(anyhow!(
            "failed to disable terminal echo: {}",
            io::Error::last_os_error()
        ));
    }
    let _guard = TermiosGuard { fd, orig };

    let mut line = String::new();
    stdin
        .lock()
        .read_line(&mut line)
        .context("read hidden API key from terminal")?;
    Ok(line)
}

#[cfg(windows)]
fn read_line_hidden() -> Result<String> {
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleMode, CONSOLE_MODE, ENABLE_ECHO_INPUT,
        STD_INPUT_HANDLE,
    };

    struct ConsoleModeGuard {
        handle: HANDLE,
        orig_mode: CONSOLE_MODE,
    }
    impl Drop for ConsoleModeGuard {
        fn drop(&mut self) {
            unsafe {
                SetConsoleMode(self.handle, self.orig_mode);
            }
        }
    }

    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(anyhow!(
            "failed to get Windows console stdin handle: {}",
            io::Error::last_os_error()
        ));
    }

    let mut orig_mode: CONSOLE_MODE = 0;
    if unsafe { GetConsoleMode(handle, &mut orig_mode) } == 0 {
        return Err(anyhow!(
            "failed to read Windows console mode: {}",
            io::Error::last_os_error()
        ));
    }
    if unsafe { SetConsoleMode(handle, orig_mode & !ENABLE_ECHO_INPUT) } == 0 {
        return Err(anyhow!(
            "failed to disable Windows console echo: {}",
            io::Error::last_os_error()
        ));
    }
    let _guard = ConsoleModeGuard { handle, orig_mode };

    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .context("read hidden API key from console")?;
    Ok(line)
}

#[cfg(not(any(unix, windows)))]
fn read_line_hidden() -> Result<String> {
    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .context("read API key from stdin")?;
    Ok(line)
}
