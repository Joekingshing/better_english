use crate::herdr::now_backup_timestamp;
use anyhow::{anyhow, Context, Result};
use serde_json::{Map, Value};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

pub const TOGGLE_COMMAND: &str = "coach-composer.toggle";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyPlatform {
    MacOs,
    WindowsOrLinux,
}

impl KeyPlatform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::WindowsOrLinux
        }
    }

    pub fn toggle_key(self) -> &'static str {
        match self {
            Self::MacOs => "cmd-j",
            Self::WindowsOrLinux => "ctrl-shift-j",
        }
    }

    pub fn toggle_display(self) -> &'static str {
        match self {
            Self::MacOs => "Cmd+J",
            Self::WindowsOrLinux => "Ctrl+Shift+J",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyBindingSpec {
    pub section: &'static str,
    pub key: &'static str,
    pub display_key: &'static str,
    pub command: &'static str,
    pub description: &'static str,
}

pub fn managed_key_bindings(platform: KeyPlatform) -> Vec<KeyBindingSpec> {
    vec![KeyBindingSpec {
        section: "global",
        key: platform.toggle_key(),
        display_key: platform.toggle_display(),
        command: TOGGLE_COMMAND,
        description: "Toggle Prompt Coach",
    }]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeysInstallMode {
    Skip,
    ForceWithKeys,
    InteractivePrompt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeysInstallOptions {
    pub mode: KeysInstallMode,
    pub assume_yes: bool,
    pub platform: KeyPlatform,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeysInstallReport {
    pub modified: bool,
    pub backup_path: Option<PathBuf>,
    pub added_keys: Vec<String>,
    pub skipped_conflicts: Vec<String>,
    pub declined: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeysUninstallReport {
    pub found_bindings: Vec<String>,
    pub removed: bool,
    pub backup_path: Option<PathBuf>,
}

pub fn is_coach_binding_value(val: &Value) -> bool {
    match val {
        Value::String(s) => {
            s.starts_with("coach-composer.") || s.starts_with("coach-lookup.")
        }
        Value::Object(obj) => obj
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("coach-composer.") || s.starts_with("coach-lookup.")),
        _ => false,
    }
}

fn prompt_yes_no<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    question: &str,
    default_yes: bool,
) -> Result<bool> {
    let suffix = if default_yes { "[Y/n]" } else { "[y/N]" };
    write!(writer, "{question} {suffix}: ")?;
    writer.flush()?;
    let mut line = String::new();
    let bytes = reader.read_line(&mut line)?;
    if bytes == 0 {
        return Ok(default_yes);
    }
    let trimmed = line.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Ok(default_yes);
    }
    Ok(matches!(trimmed.as_str(), "y" | "yes"))
}

fn unique_keys_backup_path(app_home: &Path) -> PathBuf {
    let ts = now_backup_timestamp();
    let candidate = app_home.join(format!("keys.json.bak-{ts}"));
    if !candidate.exists() {
        return candidate;
    }
    let mut nonce = [0u8; 3];
    let _ = getrandom::getrandom(&mut nonce);
    app_home.join(format!(
        "keys.json.bak-{ts}-{:02x}{:02x}{:02x}",
        nonce[0], nonce[1], nonce[2]
    ))
}

fn atomic_write_json(path: &Path, val: &Value) -> Result<()> {
    let mut rendered = serde_json::to_string_pretty(val)?;
    rendered.push('\n');
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("keys.json path has no parent"))?;
    let mut nonce = [0u8; 4];
    let _ = getrandom::getrandom(&mut nonce);
    let tmp = parent.join(format!(
        ".keys.json.tmp.{}.{:02x}{:02x}{:02x}{:02x}",
        std::process::id(),
        nonce[0],
        nonce[1],
        nonce[2],
        nonce[3]
    ));
    std::fs::write(&tmp, rendered.as_bytes())
        .with_context(|| format!("write temp keys file {}", tmp.display()))?;
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("atomically replace {}", path.display()));
    }
    Ok(())
}

/// Applies consent-gated global shortcut installation into `<appHome>/keys.json`.
///
/// - `Skip`: leaves `keys.json` completely untouched.
/// - `InteractivePrompt`: explains that editing `keys.json` freezes future Herdr default
///   shortcuts, prompts before adding the global toggle (default yes), prompts per conflicting
///   binding (default no unless `assume_yes`), and backs up `keys.json` before writing.
/// - `ForceWithKeys`: non-interactive opt-in (`--keys`); backs up `keys.json` before writing,
///   and skips conflicting bindings unless `assume_yes` (`--yes`) is also passed.
pub fn apply_keys_install<R: BufRead, W: Write>(
    app_home: &Path,
    opts: &KeysInstallOptions,
    reader: &mut R,
    writer: &mut W,
) -> Result<KeysInstallReport> {
    if opts.mode == KeysInstallMode::Skip {
        return Ok(KeysInstallReport {
            modified: false,
            backup_path: None,
            added_keys: Vec::new(),
            skipped_conflicts: Vec::new(),
            declined: false,
        });
    }

    let bindings = managed_key_bindings(opts.platform);
    let primary = bindings[0];

    if opts.mode == KeysInstallMode::InteractivePrompt {
        writeln!(
            writer,
            "\nNote: Editing Herdr's keys.json freezes future Herdr default shortcut updates."
        )?;
        writeln!(
            writer,
            "Command Palette entries (\"Toggle Prompt Coach\", \"Pause / Resume Selection Lookup\", \"Switch Coach Backend\") are always registered without modifying keys.json."
        )?;
        if !opts.assume_yes {
            let consent = prompt_yes_no(
                reader,
                writer,
                &format!(
                    "Add global toggle shortcut ({} -> {}) to keys.json?",
                    primary.display_key, primary.command
                ),
                true,
            )?;
            if !consent {
                return Ok(KeysInstallReport {
                    modified: false,
                    backup_path: None,
                    added_keys: Vec::new(),
                    skipped_conflicts: Vec::new(),
                    declined: true,
                });
            }
        }
    }

    let keys_path = app_home.join("keys.json");
    let existing_raw = match std::fs::read(&keys_path) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err).with_context(|| format!("read {}", keys_path.display()));
        }
    };

    let mut root: Map<String, Value> = match existing_raw.as_ref() {
        Some(bytes) => {
            let parsed: Value = serde_json::from_slice(bytes)
                .with_context(|| format!("parse {}", keys_path.display()))?;
            parsed
                .as_object()
                .cloned()
                .ok_or_else(|| anyhow!("{} root must be a JSON object", keys_path.display()))?
        }
        None => Map::new(),
    };

    let mut modified = false;
    let mut added_keys = Vec::new();
    let mut skipped_conflicts = Vec::new();

    for spec in &bindings {
        let section_val = root
            .entry(spec.section.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(section_map) = section_val.as_object_mut() else {
            return Err(anyhow!(
                "Section `{}` in {} is not a JSON object",
                spec.section,
                keys_path.display()
            ));
        };

        if let Some(existing) = section_map.get(spec.key) {
            if existing.as_str() == Some(spec.command) {
                // Already bound to our exact command.
                continue;
            }
            let existing_display = existing.to_string();
            let allow_overwrite = if opts.assume_yes {
                true
            } else if opts.mode == KeysInstallMode::InteractivePrompt {
                prompt_yes_no(
                    reader,
                    writer,
                    &format!(
                        "Conflict: `{}` ({}) in [{}] is currently bound to {}. Overwrite with \"{}\"?",
                        spec.key, spec.display_key, spec.section, existing_display, spec.command
                    ),
                    false,
                )?
            } else {
                writeln!(
                    writer,
                    "Skipped conflicting binding `{}` in [{}] (currently bound to {}; pass --yes to overwrite).",
                    spec.key, spec.section, existing_display
                )?;
                false
            };

            if !allow_overwrite {
                skipped_conflicts.push(format!("{}:{}", spec.section, spec.key));
                continue;
            }
        }

        section_map.insert(
            spec.key.to_string(),
            Value::String(spec.command.to_string()),
        );
        added_keys.push(format!(
            "{} ({} -> {})",
            spec.display_key, spec.key, spec.command
        ));
        modified = true;
    }

    if !modified {
        return Ok(KeysInstallReport {
            modified: false,
            backup_path: None,
            added_keys,
            skipped_conflicts,
            declined: false,
        });
    }

    let backup_path = if let Some(ref raw) = existing_raw {
        let bak = unique_keys_backup_path(app_home);
        std::fs::write(&bak, raw)
            .with_context(|| format!("back up keys.json to {}", bak.display()))?;
        Some(bak)
    } else {
        None
    };

    atomic_write_json(&keys_path, &Value::Object(root))?;

    Ok(KeysInstallReport {
        modified: true,
        backup_path,
        added_keys,
        skipped_conflicts,
        declined: false,
    })
}

/// Removes Herdr Coach bindings (`coach-composer.*` / `coach-lookup.*`) from `<appHome>/keys.json`
/// after user confirmation (or immediately when `assume_yes` is true). Backs up `keys.json`
/// before modifying it, leaving all unrelated user bindings untouched.
pub fn remove_keys_uninstall<R: BufRead, W: Write>(
    app_home: &Path,
    interactive: bool,
    assume_yes: bool,
    reader: &mut R,
    writer: &mut W,
) -> Result<KeysUninstallReport> {
    let keys_path = app_home.join("keys.json");
    let raw = match std::fs::read(&keys_path) {
        Ok(b) => b,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(KeysUninstallReport {
                found_bindings: Vec::new(),
                removed: false,
                backup_path: None,
            });
        }
        Err(err) => return Err(err).with_context(|| format!("read {}", keys_path.display())),
    };

    let Ok(Value::Object(mut root)) = serde_json::from_slice::<Value>(&raw) else {
        return Ok(KeysUninstallReport {
            found_bindings: Vec::new(),
            removed: false,
            backup_path: None,
        });
    };

    let mut found_bindings = Vec::new();
    for (section, val) in &root {
        if let Some(map) = val.as_object() {
            for (key, binding) in map {
                if is_coach_binding_value(binding) {
                    found_bindings.push(format!("{section}.{key} -> {binding}"));
                }
            }
        }
    }

    if found_bindings.is_empty() {
        return Ok(KeysUninstallReport {
            found_bindings,
            removed: false,
            backup_path: None,
        });
    }

    let should_remove = if assume_yes {
        true
    } else if interactive {
        writeln!(
            writer,
            "Found Herdr Coach bindings in {}:",
            keys_path.display()
        )?;
        for b in &found_bindings {
            writeln!(writer, "  - {b}")?;
        }
        writeln!(
            writer,
            "Bindings pointing to removed mods are silently ignored by Herdr."
        )?;
        prompt_yes_no(
            reader,
            writer,
            "Remove Herdr Coach bindings from keys.json?",
            false,
        )?
    } else {
        false
    };

    if !should_remove {
        return Ok(KeysUninstallReport {
            found_bindings,
            removed: false,
            backup_path: None,
        });
    }

    for val in root.values_mut() {
        if let Some(map) = val.as_object_mut() {
            map.retain(|_, v| !is_coach_binding_value(v));
        }
    }

    let bak = unique_keys_backup_path(app_home);
    std::fs::write(&bak, &raw)
        .with_context(|| format!("back up keys.json to {}", bak.display()))?;
    atomic_write_json(&keys_path, &Value::Object(root))?;

    Ok(KeysUninstallReport {
        found_bindings,
        removed: true,
        backup_path: Some(bak),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tempfile::TempDir;

    #[test]
    fn maps_platform_global_toggle_keys_and_backs_up_on_write() {
        let dir = TempDir::new().unwrap();
        let orig = r#"{"global":{"ctrl-t":"tab.new"}}"#;
        std::fs::write(dir.path().join("keys.json"), orig).unwrap();

        let opts = KeysInstallOptions {
            mode: KeysInstallMode::ForceWithKeys,
            assume_yes: false,
            platform: KeyPlatform::WindowsOrLinux,
        };
        let mut reader = Cursor::new(Vec::<u8>::new());
        let mut writer = Vec::<u8>::new();
        let report = apply_keys_install(dir.path(), &opts, &mut reader, &mut writer).unwrap();

        assert!(report.modified);
        assert!(report.backup_path.as_ref().is_some_and(|p| p.is_file()));
        let updated: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("keys.json")).unwrap())
                .unwrap();
        assert_eq!(
            updated["global"]["ctrl-shift-j"].as_str(),
            Some(TOGGLE_COMMAND)
        );
        assert_eq!(updated["global"]["ctrl-t"].as_str(), Some("tab.new"));
    }

    #[test]
    fn uninstall_removes_only_coach_bindings_after_consent() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("keys.json"),
            r#"{"global":{"cmd-j":"coach-composer.toggle","cmd-t":"tab.new"}}"#,
        )
        .unwrap();

        // Declining interactive prompt keeps bindings
        let mut no_reader = Cursor::new(b"n\n".to_vec());
        let mut out = Vec::new();
        let declined =
            remove_keys_uninstall(dir.path(), true, false, &mut no_reader, &mut out).unwrap();
        assert!(!declined.removed);
        assert_eq!(declined.found_bindings.len(), 1);

        // Accepting removes ONLY coach-composer.toggle and preserves cmd-t
        let mut yes_reader = Cursor::new(b"y\n".to_vec());
        out.clear();
        let accepted =
            remove_keys_uninstall(dir.path(), true, false, &mut yes_reader, &mut out).unwrap();
        assert!(accepted.removed);
        assert!(accepted.backup_path.is_some());
        let updated: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("keys.json")).unwrap())
                .unwrap();
        assert!(updated["global"].get("cmd-j").is_none());
        assert_eq!(updated["global"]["cmd-t"].as_str(), Some("tab.new"));
    }
}
