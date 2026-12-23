use crate::daemon::runtime::write_private_file;
use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const SECRETS_FILENAME: &str = "secrets.toml";
const DPAPI_PREFIX: &str = "dpapi:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretSource {
    Env(String),
    SecretsFile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSecret {
    pub value: String,
    pub source: SecretSource,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct RawSecretsFile {
    keys: BTreeMap<String, String>,
}

/// Unsigned-v1 BYOK credential store (`<coachHome>/secrets.toml`).
///
/// - Unix (macOS & Linux): stored in user-private `0600` `secrets.toml` (intentionally
///   skips macOS Keychain for unsigned v1 binaries per ADR-0004).
/// - Windows: encrypted per-value via Windows DPAPI (`CryptProtectData`) and stored in
///   `secrets.toml` protected by a user-only NTFS DACL.
#[derive(Debug, Clone, Default)]
pub struct SecretsStore {
    raw_keys: BTreeMap<String, String>,
}

pub fn secrets_path(coach_home: &Path) -> PathBuf {
    coach_home.join(SECRETS_FILENAME)
}

pub fn validate_backend_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("Backend name must not be empty"));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(anyhow!(
            "Invalid backend name `{name}` (use letters, digits, `-`, `_`, or `.`)"
        ));
    }
    Ok(())
}

/// Masks a secret for safe terminal display while confirming non-empty presence.
pub fn mask_secret(secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return "(empty)".to_string();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() >= 10 {
        let prefix: String = chars.iter().take(2).collect();
        let suffix: String = chars.iter().skip(chars.len() - 3).collect();
        format!("{prefix}****{suffix}")
    } else {
        "****".to_string()
    }
}

pub fn encode_dpapi_envelope(ciphertext: &[u8]) -> String {
    format!("{DPAPI_PREFIX}{}", BASE64.encode(ciphertext))
}

pub fn decode_dpapi_envelope(encoded: &str) -> Result<Option<Vec<u8>>> {
    let Some(rest) = encoded.strip_prefix(DPAPI_PREFIX) else {
        return Ok(None);
    };
    let bytes = BASE64
        .decode(rest.trim())
        .context("decode base64 DPAPI ciphertext in secrets.toml")?;
    Ok(Some(bytes))
}

impl SecretsStore {
    pub fn load(coach_home: &Path) -> Result<Self> {
        let path = secrets_path(coach_home);
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(err) => {
                return Err(err).with_context(|| format!("read {}", path.display()));
            }
        };
        let parsed: RawSecretsFile =
            toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
        Ok(Self {
            raw_keys: parsed.keys,
        })
    }

    pub fn save(&self, coach_home: &Path) -> Result<()> {
        let file = RawSecretsFile {
            keys: self.raw_keys.clone(),
        };
        let header = "# Managed by `herdr-coach auth`. Do not share or commit this file.\n";
        let body = toml::to_string_pretty(&file).context("serialize secrets.toml")?;
        let full = format!("{header}{body}");
        write_private_file(coach_home, SECRETS_FILENAME, full.as_bytes())
    }

    pub fn get(&self, backend: &str) -> Result<Option<String>> {
        let Some(stored) = self.raw_keys.get(backend) else {
            return Ok(None);
        };
        let plain = unprotect_secret_value(stored)?;
        let trimmed = plain.trim();
        if trimmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(trimmed.to_string()))
        }
    }

    pub fn contains_key(&self, backend: &str) -> bool {
        self.raw_keys.contains_key(backend)
    }

    pub fn list_names(&self) -> Vec<String> {
        self.raw_keys.keys().cloned().collect()
    }

    pub fn set(&mut self, coach_home: &Path, backend: &str, secret: &str) -> Result<()> {
        validate_backend_name(backend)?;
        let trimmed = secret.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("API key must not be empty"));
        }
        let protected = protect_secret_value(trimmed)?;
        self.raw_keys.insert(backend.trim().to_string(), protected);
        self.save(coach_home)
    }

    pub fn unset(&mut self, coach_home: &Path, backend: &str) -> Result<bool> {
        let removed = self.raw_keys.remove(backend.trim()).is_some();
        if removed {
            self.save(coach_home)?;
        }
        Ok(removed)
    }
}

/// Resolves a backend's BYOK credential using strict unsigned-v1 precedence:
/// `environment variable (api_key_env)` > `<coachHome>/secrets.toml`.
pub fn resolve_backend_secret(
    coach_home: Option<&Path>,
    backend_name: &str,
    api_key_env: Option<&str>,
) -> Result<Option<ResolvedSecret>> {
    resolve_backend_secret_with_env(coach_home, backend_name, api_key_env, |var| {
        std::env::var(var).ok()
    })
}

pub fn resolve_backend_secret_with_env<F>(
    coach_home: Option<&Path>,
    backend_name: &str,
    api_key_env: Option<&str>,
    mut get_env: F,
) -> Result<Option<ResolvedSecret>>
where
    F: FnMut(&str) -> Option<String>,
{
    if let Some(env_name) = api_key_env.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(val) = get_env(env_name) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Ok(Some(ResolvedSecret {
                    value: trimmed.to_string(),
                    source: SecretSource::Env(env_name.to_string()),
                }));
            }
        }
    }

    if let Some(dir) = coach_home {
        let store = SecretsStore::load(dir)?;
        if let Some(val) = store.get(backend_name)? {
            return Ok(Some(ResolvedSecret {
                value: val,
                source: SecretSource::SecretsFile,
            }));
        }
    }

    Ok(None)
}

#[cfg(not(windows))]
fn protect_secret_value(plaintext: &str) -> Result<String> {
    Ok(plaintext.to_string())
}

#[cfg(not(windows))]
fn unprotect_secret_value(stored: &str) -> Result<String> {
    if decode_dpapi_envelope(stored)?.is_some() {
        return Err(anyhow!(
            "secrets.toml entry is Windows DPAPI-encrypted and cannot be decrypted on this OS"
        ));
    }
    Ok(stored.to_string())
}

#[cfg(windows)]
fn protect_secret_value(plaintext: &str) -> Result<String> {
    let cipher = dpapi_protect(plaintext.as_bytes())?;
    Ok(encode_dpapi_envelope(&cipher))
}

#[cfg(windows)]
fn unprotect_secret_value(stored: &str) -> Result<String> {
    if let Some(cipher) = decode_dpapi_envelope(stored)? {
        let plain_bytes = dpapi_unprotect(&cipher)?;
        let text = String::from_utf8(plain_bytes)
            .context("DPAPI-decrypted secret is not valid UTF-8")?;
        return Ok(text);
    }
    // Reject unencrypted fallback on Windows only? Accepting plain read if manually migrated
    // would weaken DPAPI expectations, so enforce DPAPI envelope on Windows.
    Err(anyhow!(
        "secrets.toml entry on Windows is not DPAPI-encrypted; re-save via `herdr-coach auth set`"
    ))
}

#[cfg(windows)]
fn dpapi_protect(plaintext: &[u8]) -> Result<Vec<u8>> {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let mut input_buf = plaintext.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(input_buf.len())
            .map_err(|_| anyhow!("secret exceeds Windows DPAPI buffer limit"))?,
        pbData: input_buf.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };

    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            null(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err(anyhow!(
            "Windows DPAPI CryptProtectData failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    let protected = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
        Vec::new()
    } else {
        let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
        let out = slice.to_vec();
        unsafe {
            LocalFree(out_blob.pbData.cast::<c_void>());
        }
        out
    };
    Ok(protected)
}

#[cfg(windows)]
fn dpapi_unprotect(ciphertext: &[u8]) -> Result<Vec<u8>> {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let mut input_buf = ciphertext.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(input_buf.len())
            .map_err(|_| anyhow!("ciphertext exceeds Windows DPAPI buffer limit"))?,
        pbData: input_buf.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };

    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            null_mut(),
            null(),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err(anyhow!(
            "Windows DPAPI CryptUnprotectData failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    let plain = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
        Vec::new()
    } else {
        let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
        let out = slice.to_vec();
        unsafe {
            LocalFree(out_blob.pbData.cast::<c_void>());
        }
        out
    };
    Ok(plain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn dpapi_envelope_round_trips_base64() {
        let encoded = encode_dpapi_envelope(b"cipher-bytes-123");
        assert!(encoded.starts_with("dpapi:"));
        let decoded = decode_dpapi_envelope(&encoded).unwrap();
        assert_eq!(decoded.as_deref(), Some(&b"cipher-bytes-123"[..]));
        assert_eq!(decode_dpapi_envelope("plain-value").unwrap(), None);
    }

    #[test]
    fn masks_short_and_long_secrets_without_leaking_body() {
        assert_eq!(mask_secret("short"), "****");
        let masked = mask_secret("sk-super-secret-value-9876");
        assert!(masked.contains("****"));
        assert!(!masked.contains("super-secret"));
    }

    #[test]
    fn resolves_env_before_secrets_toml() {
        let dir = TempDir::new().unwrap();
        let mut store = SecretsStore::load(dir.path()).unwrap();
        store.set(dir.path(), "deepseek", "file-secret-key").unwrap();

        let from_file = resolve_backend_secret_with_env(
            Some(dir.path()),
            "deepseek",
            Some("DEEPSEEK_API_KEY"),
            |_| None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(from_file.value, "file-secret-key");
        assert_eq!(from_file.source, SecretSource::SecretsFile);

        let from_env = resolve_backend_secret_with_env(
            Some(dir.path()),
            "deepseek",
            Some("DEEPSEEK_API_KEY"),
            |k| (k == "DEEPSEEK_API_KEY").then(|| "env-secret-key".to_string()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(from_env.value, "env-secret-key");
        assert_eq!(
            from_env.source,
            SecretSource::Env("DEEPSEEK_API_KEY".to_string())
        );
    }
}
