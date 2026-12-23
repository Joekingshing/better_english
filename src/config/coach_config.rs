use crate::provider::acp::discovery::{discover_agy_binary_with, AgyDiscoveryEnv};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_WARMUP_MS: u64 = 15_000;
pub const DEFAULT_TTFT_MS: u64 = 10_000;
pub const DEFAULT_LOCAL_TTFT_MS: u64 = 15_000;
pub const DEFAULT_CHUNK_IDLE_MS: u64 = 8_000;
pub const DEFAULT_TOTAL_MS: u64 = 25_000;
pub const DEFAULT_ANTIGRAVITY_MODEL: &str = "gemini-helium";
pub const DEFAULT_ANTIGRAVITY_THOUGHT_LEVEL: &str = "low";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AntigravityAuth {
    #[default]
    #[serde(rename = "agy-login")]
    AgyLogin,
    #[serde(rename = "gemini-api-key")]
    GeminiApiKey,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntigravityAcpConfig {
    pub name: String,
    pub binary_path: PathBuf,
    pub model: String,
    pub thought_level: String,
    pub auth: AntigravityAuth,
    /// Optional secret from `secrets.toml` (#21), consulted after `GEMINI_API_KEY` env
    /// when `auth == GeminiApiKey` (spec §6.2: env > secrets.toml).
    pub secrets_api_key: Option<String>,
    pub coach_home: PathBuf,
    pub timeouts: TimeoutConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructuredOutputMode {
    JsonSchema,
    JsonObject,
    PromptOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeoutConfig {
    pub warmup_ms: u64,
    pub ttft_ms: u64,
    pub chunk_idle_ms: u64,
    pub total_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OpenAiCompatConfig {
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub api_key_env: Option<String>,
    pub structured_output_mode: StructuredOutputMode,
    pub extra_body: Map<String, Value>,
    pub blank_whitespace_retry: bool,
    pub timeouts: TimeoutConfig,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedBackend {
    /// Host-native Antigravity CLI ACP stdio subprocess backend.
    AntigravityAcp(AntigravityAcpConfig),
    /// Configured OpenAI-compatible HTTP/SSE backend (preset or custom).
    OpenAiCompat(OpenAiCompatConfig),
    /// No usable Coach Backend configured or discovered (reports `setup_required`).
    Unconfigured {
        backend: String,
        model: String,
        reason: String,
        hint: String,
        /// Reserved for legacy walking-skeleton compatibility (false for missing `agy`).
        is_default_auto: bool,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RawConfigFile {
    coach: RawCoachSection,
    timeouts: RawTimeoutsSection,
    backends: BTreeMap<String, RawBackendOverride>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
struct RawCoachSection {
    backend: String,
}

impl Default for RawCoachSection {
    fn default() -> Self {
        Self {
            backend: "auto".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RawTimeoutsSection {
    warmup_ms: Option<u64>,
    ttft_ms: Option<u64>,
    chunk_idle_ms: Option<u64>,
    total_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RawBackendOverride {
    adapter: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    api_key_env: Option<String>,
    structured_output_mode: Option<StructuredOutputMode>,
    extra_body: Option<toml::Table>,
    thought_level: Option<String>,
    binary_path: Option<String>,
    auth: Option<AntigravityAuth>,
}

#[derive(Debug, Clone)]
pub struct LoadedCoachConfig {
    pub backend: ResolvedBackend,
    pub config_warning: Option<String>,
}

struct OpenAiPreset {
    base_url: &'static str,
    model: &'static str,
    api_key_env: Option<&'static str>,
    structured_output_mode: StructuredOutputMode,
    blank_whitespace_retry: bool,
    extra_body: fn() -> Map<String, Value>,
}

fn empty_map() -> Map<String, Value> {
    Map::new()
}

fn deepseek_extra_body() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(
        "thinking".to_string(),
        serde_json::json!({ "type": "disabled" }),
    );
    map
}

fn ollama_extra_body() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(
        "reasoning_effort".to_string(),
        Value::String("none".to_string()),
    );
    map
}

fn llama_server_extra_body() -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(
        "reasoning_effort".to_string(),
        Value::String("none".to_string()),
    );
    map.insert("cache_prompt".to_string(), Value::Bool(true));
    map
}

fn builtin_openai_preset(name: &str) -> Option<OpenAiPreset> {
    match name {
        "deepseek" => Some(OpenAiPreset {
            base_url: "https://api.deepseek.com/v1",
            model: "deepseek-flash",
            api_key_env: Some("DEEPSEEK_API_KEY"),
            structured_output_mode: StructuredOutputMode::JsonObject,
            blank_whitespace_retry: true,
            extra_body: deepseek_extra_body,
        }),
        "openai" => Some(OpenAiPreset {
            base_url: "https://api.openai.com/v1",
            model: "gpt-4.1-nano",
            api_key_env: Some("OPENAI_API_KEY"),
            structured_output_mode: StructuredOutputMode::JsonSchema,
            blank_whitespace_retry: false,
            extra_body: empty_map,
        }),
        "gemini" => Some(OpenAiPreset {
            base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
            model: "gemini-3.1-flash-lite",
            api_key_env: Some("GEMINI_API_KEY"),
            structured_output_mode: StructuredOutputMode::JsonSchema,
            blank_whitespace_retry: false,
            extra_body: empty_map,
        }),
        "ollama" => Some(OpenAiPreset {
            base_url: "http://127.0.0.1:11434/v1",
            model: "qwen3:4b",
            api_key_env: None,
            structured_output_mode: StructuredOutputMode::JsonSchema,
            blank_whitespace_retry: false,
            extra_body: ollama_extra_body,
        }),
        "llama-server" => Some(OpenAiPreset {
            base_url: "http://127.0.0.1:8080/v1",
            model: "coach",
            api_key_env: None,
            structured_output_mode: StructuredOutputMode::JsonSchema,
            blank_whitespace_retry: false,
            extra_body: llama_server_extra_body,
        }),
        _ => None,
    }
}

pub fn is_loopback_base_url(base_url: &str) -> bool {
    let lower = base_url.to_ascii_lowercase();
    lower.starts_with("http://127.0.0.1")
        || lower.starts_with("https://127.0.0.1")
        || lower.starts_with("http://localhost")
        || lower.starts_with("https://localhost")
        || lower.starts_with("http://[::1]")
        || lower.starts_with("https://[::1]")
}

fn toml_table_to_json_map(table: &toml::Table) -> Map<String, Value> {
    match serde_json::to_value(table) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// Loads minimal `config.toml` from `<coachHome>/config.toml` and resolves the active
/// Coach Backend configuration + built-in presets (`antigravity` + OpenAI-compatible presets).
pub fn load_coach_config(coach_home: &Path) -> LoadedCoachConfig {
    let discovery = AgyDiscoveryEnv::from_system();
    let path = coach_home.join("config.toml");
    let raw_text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return LoadedCoachConfig {
                backend: ResolvedBackend::Unconfigured {
                    backend: "auto".to_string(),
                    model: String::new(),
                    reason: format!("Failed to read config.toml: {err}"),
                    hint: "Check permissions on config.toml.".to_string(),
                    is_default_auto: false,
                },
                config_warning: Some(format!("Failed to read config.toml: {err}")),
            };
        }
    };

    load_coach_config_with_discovery(coach_home, &raw_text, &discovery)
}

pub fn load_coach_config_from_str(raw_text: &str) -> LoadedCoachConfig {
    let discovery = AgyDiscoveryEnv::from_system();
    let fallback_home = crate::config::resolve_coach_home().unwrap_or_default();
    load_coach_config_with_discovery(&fallback_home, raw_text, &discovery)
}

fn resolve_antigravity_backend(
    backend_label: &str,
    coach_home: &Path,
    override_cfg: Option<&RawBackendOverride>,
    timeouts_raw: &RawTimeoutsSection,
    discovery: &AgyDiscoveryEnv,
) -> ResolvedBackend {
    let model = override_cfg
        .and_then(|o| o.model.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_ANTIGRAVITY_MODEL.to_string());
    let thought_level = override_cfg
        .and_then(|o| o.thought_level.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_ANTIGRAVITY_THOUGHT_LEVEL.to_string());
    let auth = override_cfg.and_then(|o| o.auth).unwrap_or_default();
    let explicit_binary = override_cfg
        .and_then(|o| o.binary_path.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Path::new);

    match discover_agy_binary_with(explicit_binary, discovery) {
        Some(binary_path) => ResolvedBackend::AntigravityAcp(AntigravityAcpConfig {
            name: "antigravity".to_string(),
            binary_path,
            model,
            thought_level,
            auth,
            secrets_api_key: None,
            coach_home: coach_home.to_path_buf(),
            timeouts: TimeoutConfig {
                warmup_ms: timeouts_raw.warmup_ms.unwrap_or(DEFAULT_WARMUP_MS),
                ttft_ms: timeouts_raw.ttft_ms.unwrap_or(DEFAULT_TTFT_MS),
                chunk_idle_ms: timeouts_raw.chunk_idle_ms.unwrap_or(DEFAULT_CHUNK_IDLE_MS),
                total_ms: timeouts_raw.total_ms.unwrap_or(DEFAULT_TOTAL_MS),
            },
        }),
        None => {
            let reason = match explicit_binary {
                Some(p) => format!(
                    "Antigravity CLI (`agy`) not found at configured binary_path `{}`",
                    p.display()
                ),
                None => "Antigravity CLI (`agy`) not found in PATH or default install locations"
                    .to_string(),
            };
            ResolvedBackend::Unconfigured {
                backend: backend_label.to_string(),
                model: if backend_label == "antigravity" {
                    model
                } else {
                    String::new()
                },
                reason,
                hint: "Install Antigravity CLI (`agy`), set [backends.antigravity].binary_path, or run `herdr-coach use <name>` to pick another Coach Backend.".to_string(),
                is_default_auto: false,
            }
        }
    }
}

pub fn load_coach_config_with_discovery(
    coach_home: &Path,
    raw_text: &str,
    discovery: &AgyDiscoveryEnv,
) -> LoadedCoachConfig {
    let parsed: RawConfigFile = match toml::from_str(raw_text) {
        Ok(cfg) => cfg,
        Err(err) => {
            return LoadedCoachConfig {
                backend: ResolvedBackend::Unconfigured {
                    backend: "auto".to_string(),
                    model: String::new(),
                    reason: format!("Invalid config.toml: {err}"),
                    hint: "Fix syntax errors in config.toml.".to_string(),
                    is_default_auto: false,
                },
                config_warning: Some(format!("config.toml parse error: {err}")),
            };
        }
    };

    let backend_name = parsed.coach.backend.trim();
    if backend_name.is_empty() || backend_name == "auto" {
        return LoadedCoachConfig {
            backend: resolve_antigravity_backend(
                "auto",
                coach_home,
                parsed.backends.get("antigravity"),
                &parsed.timeouts,
                discovery,
            ),
            config_warning: None,
        };
    }

    if backend_name == "antigravity" {
        return LoadedCoachConfig {
            backend: resolve_antigravity_backend(
                "antigravity",
                coach_home,
                parsed.backends.get("antigravity"),
                &parsed.timeouts,
                discovery,
            ),
            config_warning: None,
        };
    }

    let override_cfg = parsed.backends.get(backend_name);

    if let Some(preset) = builtin_openai_preset(backend_name) {
        let base_url = override_cfg
            .and_then(|o| o.base_url.clone())
            .unwrap_or_else(|| preset.base_url.to_string());
        let model = override_cfg
            .and_then(|o| o.model.clone())
            .unwrap_or_else(|| preset.model.to_string());
        let api_key_env = match override_cfg.and_then(|o| o.api_key_env.as_deref()) {
            Some("") => None,
            Some(env) => Some(env.to_string()),
            None => preset.api_key_env.map(str::to_string),
        };
        let structured_output_mode = override_cfg
            .and_then(|o| o.structured_output_mode)
            .unwrap_or(preset.structured_output_mode);
        let mut extra_body = (preset.extra_body)();
        if let Some(extra_tbl) = override_cfg.and_then(|o| o.extra_body.as_ref()) {
            for (k, v) in toml_table_to_json_map(extra_tbl) {
                extra_body.insert(k, v);
            }
        }
        let default_ttft = if is_loopback_base_url(&base_url) {
            DEFAULT_LOCAL_TTFT_MS
        } else {
            DEFAULT_TTFT_MS
        };
        let timeouts = TimeoutConfig {
            warmup_ms: parsed.timeouts.warmup_ms.unwrap_or(DEFAULT_WARMUP_MS),
            ttft_ms: parsed.timeouts.ttft_ms.unwrap_or(default_ttft),
            chunk_idle_ms: parsed
                .timeouts
                .chunk_idle_ms
                .unwrap_or(DEFAULT_CHUNK_IDLE_MS),
            total_ms: parsed.timeouts.total_ms.unwrap_or(DEFAULT_TOTAL_MS),
        };

        return LoadedCoachConfig {
            backend: ResolvedBackend::OpenAiCompat(OpenAiCompatConfig {
                name: backend_name.to_string(),
                base_url,
                model,
                api_key_env,
                structured_output_mode,
                extra_body,
                blank_whitespace_retry: preset.blank_whitespace_retry
                    || structured_output_mode == StructuredOutputMode::JsonObject,
                timeouts,
            }),
            config_warning: None,
        };
    }

    // Custom [backends.<name>] entry
    if let Some(custom) = override_cfg {
        let adapter = custom.adapter.as_deref().unwrap_or("openai-compat");
        if adapter != "openai-compat" {
            return LoadedCoachConfig {
                backend: ResolvedBackend::Unconfigured {
                    backend: backend_name.to_string(),
                    model: custom.model.clone().unwrap_or_default(),
                    reason: format!("Unsupported adapter `{adapter}` for backend `{backend_name}`"),
                    hint: "Set adapter = \"openai-compat\" in config.toml.".to_string(),
                    is_default_auto: false,
                },
                config_warning: None,
            };
        }

        let Some(base_url) = custom.base_url.clone().filter(|s| !s.trim().is_empty()) else {
            return LoadedCoachConfig {
                backend: ResolvedBackend::Unconfigured {
                    backend: backend_name.to_string(),
                    model: custom.model.clone().unwrap_or_default(),
                    reason: format!("Backend `{backend_name}` is missing base_url"),
                    hint: format!("Add base_url under [backends.{backend_name}] in config.toml."),
                    is_default_auto: false,
                },
                config_warning: None,
            };
        };

        let Some(model) = custom.model.clone().filter(|s| !s.trim().is_empty()) else {
            return LoadedCoachConfig {
                backend: ResolvedBackend::Unconfigured {
                    backend: backend_name.to_string(),
                    model: String::new(),
                    reason: format!("Backend `{backend_name}` is missing model"),
                    hint: format!("Add model under [backends.{backend_name}] in config.toml."),
                    is_default_auto: false,
                },
                config_warning: None,
            };
        };

        let api_key_env = custom
            .api_key_env
            .clone()
            .filter(|s| !s.trim().is_empty());
        let structured_output_mode = custom
            .structured_output_mode
            .unwrap_or(StructuredOutputMode::JsonSchema);
        let extra_body = custom
            .extra_body
            .as_ref()
            .map(toml_table_to_json_map)
            .unwrap_or_default();
        let default_ttft = if is_loopback_base_url(&base_url) {
            DEFAULT_LOCAL_TTFT_MS
        } else {
            DEFAULT_TTFT_MS
        };
        let timeouts = TimeoutConfig {
            warmup_ms: parsed.timeouts.warmup_ms.unwrap_or(DEFAULT_WARMUP_MS),
            ttft_ms: parsed.timeouts.ttft_ms.unwrap_or(default_ttft),
            chunk_idle_ms: parsed
                .timeouts
                .chunk_idle_ms
                .unwrap_or(DEFAULT_CHUNK_IDLE_MS),
            total_ms: parsed.timeouts.total_ms.unwrap_or(DEFAULT_TOTAL_MS),
        };

        return LoadedCoachConfig {
            backend: ResolvedBackend::OpenAiCompat(OpenAiCompatConfig {
                name: backend_name.to_string(),
                base_url,
                model,
                api_key_env,
                structured_output_mode,
                extra_body,
                blank_whitespace_retry: structured_output_mode == StructuredOutputMode::JsonObject,
                timeouts,
            }),
            config_warning: None,
        };
    }

    LoadedCoachConfig {
        backend: ResolvedBackend::Unconfigured {
            backend: backend_name.to_string(),
            model: String::new(),
            reason: format!("Unknown Coach Backend `{backend_name}`"),
            hint: "Use a built-in preset (deepseek, openai, gemini, ollama, llama-server) or define [backends.<name>] in config.toml.".to_string(),
            is_default_auto: false,
        },
        config_warning: None,
    }
}
