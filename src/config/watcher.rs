use crate::daemon::runtime::ensure_private_dir;
use anyhow::{Context, Result};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

/// Canonical debounce window for `config.toml` hot-reload (Spec §6.1 / ADR-0004).
pub const DEFAULT_RELOAD_DEBOUNCE: Duration = Duration::from_millis(300);

fn is_watched_filename(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(OsStr::to_str),
        Some("config.toml" | "secrets.toml")
    )
}

fn is_relevant_event(event: &Event) -> bool {
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    event.paths.iter().any(|p| is_watched_filename(p))
}

/// Spawns a debounced (~300 ms) file watcher on `<coachHome>` that invokes `on_change`
/// whenever `config.toml` or `secrets.toml` is created, modified, replaced, or removed.
///
/// Watches the canonicalized parent directory non-recursively so atomic temp-file renames
/// (from editors or `toml_edit`) and macOS `/var` -> `/private/var` symlinks work reliably.
pub fn spawn_config_watcher<F>(
    coach_home: PathBuf,
    debounce: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
    on_change: F,
) -> Result<JoinHandle<()>>
where
    F: Fn() + Send + Sync + 'static,
{
    ensure_private_dir(&coach_home)?;
    let watch_dir = std::fs::canonicalize(&coach_home).unwrap_or(coach_home);

    let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<()>();
    let mut watcher: RecommendedWatcher =
        notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                if is_relevant_event(&event) {
                    let _ = raw_tx.send(());
                }
            }
        })
        .context("initialize filesystem watcher for config.toml")?;

    watcher
        .watch(&watch_dir, RecursiveMode::NonRecursive)
        .with_context(|| format!("watch directory {}", watch_dir.display()))?;

    let handle = tokio::spawn(async move {
        // Keep the OS watcher alive for the lifetime of this task.
        let _watcher = watcher;
        let mut pending_deadline: Option<tokio::time::Instant> = None;

        loop {
            let debounce_fut = async {
                match pending_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                ev = raw_rx.recv() => {
                    match ev {
                        Some(()) => {
                            pending_deadline = Some(tokio::time::Instant::now() + debounce);
                        }
                        None => break,
                    }
                }
                _ = debounce_fut => {
                    pending_deadline = None;
                    on_change();
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    });

    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, CreateKind, ModifyKind};

    #[test]
    fn filters_only_config_and_secrets_mutations_ignoring_state_and_access() {
        let cfg_mod = Event {
            kind: EventKind::Modify(ModifyKind::Any),
            paths: vec![PathBuf::from("/tmp/coach/config.toml")],
            attrs: Default::default(),
        };
        assert!(is_relevant_event(&cfg_mod));

        let secrets_create = Event {
            kind: EventKind::Create(CreateKind::File),
            paths: vec![PathBuf::from("/tmp/coach/secrets.toml")],
            attrs: Default::default(),
        };
        assert!(is_relevant_event(&secrets_create));

        let cfg_access = Event {
            kind: EventKind::Access(AccessKind::Read),
            paths: vec![PathBuf::from("/tmp/coach/config.toml")],
            attrs: Default::default(),
        };
        assert!(!is_relevant_event(&cfg_access));

        let state_mod = Event {
            kind: EventKind::Modify(ModifyKind::Any),
            paths: vec![PathBuf::from("/tmp/coach/state.json")],
            attrs: Default::default(),
        };
        assert!(!is_relevant_event(&state_mod));

        let tmp_mod = Event {
            kind: EventKind::Create(CreateKind::File),
            paths: vec![PathBuf::from("/tmp/coach/config.toml.tmp.1234")],
            attrs: Default::default(),
        };
        assert!(!is_relevant_event(&tmp_mod));
    }
}
