use crate::config::secrets::{mask_secret, resolve_backend_secret, SecretSource};
use crate::provider::acp::discovery::{discover_agy_binary_with, AgyDiscoveryEnv};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const DEFAULT_WARMUP_MS: u64 = 15_000;
pub const DEFAULT_TTFT_MS: u64 = 10_000;
pub const DEFAULT_LOCAL_TTFT_MS: u64 = 15_000;
pub const DEFAULT_CHUNK_IDLE_MS: u64 = 8_000;
pub const DEFAULT_TOTAL_MS: u64 = 25_000;

pub const DEFAULT_LOOKUP_SETTLE_MS: u64 = 250;
pub const DEFAULT_LOOKUP_MAX_CHARS: usize = 500;
pub const DEFAULT_LOOKUP_MAX_LINES: usize = 4;
pub const DEFAULT_LOOKUP_ENABLE_NON_AGENT_PANES: bool = true;

pub const DEFAULT_ANTIGRAVITY_MODEL: &str = "gemini-helium";
pub const DEFAULT_ANTIGRAVITY_THOUGHT_LEVEL: &str = "low";

pub const STARTER_CONFIG_TOML: &str = r#"# Herdr Coach configuration (`~/.config/herdr-coach/config.toml`)
# Edited by you; hot-reloaded automatically (~300 ms debounce).
# Never put plaintext `api_key` here — use environment variables (`api_key_env`)
# or `herdr-coach auth set <backend> --stdin` (stored in user-private `secrets.toml`).

[coach]
backend = "auto"                # "auto" (uses antigravity if agy found, else setup_required) or preset/custom name

[timeouts]
warmup_ms = 15000               # Non-blocking background agy acp startup warm-up budget
ttft_ms = 10000                 # 15000 default for 127.0.0.1 local presets unless explicitly set
chunk_idle_ms = 8000            # Abort stalled streams between chunks
total_ms = 25000                # End-to-end turn budget

[lookup]
settle_ms = 250                 # Delay after left mouse-up before opening Selection Lookup
max_chars = 500                 # Silent skip threshold
max_lines = 4                   # Silent skip threshold
enable_non_agent_panes = true   # Set false to limit Selection Lookup to Coding Agent panes

# Optional per-backend overrides or custom OpenAI-compatible entries:
# [backends.antigravity]
# model = "gemini-helium"
# thought_level = "low"
# binary_path = "/opt/homebrew/bin/agy"
# auth = "agy-login"            # "agy-login" (default, strips ambient GEMINI_API_KEY) | "gemini-api-key"
#
# [backends.my-gateway]
# adapter = "openai-compat"
# base_url = "https://gateway.example.com/v1"
# model = "gpt-4.1-nano"
# api_key_env = "MY_GATEWAY_KEY"
# structured_output_mode = "json_schema"   # "json_schema" | "json_object" | "prompt_only"
# extra_body = {}
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StructuredOutputMode {
    JsonSchema,
    JsonObject,
    PromptOnly,
}

impl StructuredOutputMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::JsonSchema => "json_schema",
            Self::JsonObject => "json_object",
            Self::PromptOnly => "prompt_only",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AntigravityAuthMode {
    #[default]
    AgyLogin,
    GeminiApiKey,
}

impl AntigravityAuthMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AgyLogin => "agy-login",
            Self::GeminiApiKey => "gemini-api-key",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeoutConfig {
    pub warmup_ms: u64,
    pub ttft_ms: u64,
    pub chunk_idle_ms: u64,
    pub total_ms: u64,
}

impl Default for TimeoutConfig {
    fn default() -> Self {
        Self {
            warmup_ms: DEFAULT_WARMUP_MS,
            ttft_ms: DEFAULT_TTFT_MS,
            chunk_idle_ms: DEFAULT_CHUNK_IDLE_MS,
            total_ms: DEFAULT_TOTAL_MS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LookupConfig {
    pub settle_ms: u64,
    pub max_chars: usize,
    pub max_lines: usize,
    pub enable_non_agent_panes: bool,
}

impl Default for LookupConfig {
    fn default() -> Self {
        Self {
            settle_ms: DEFAULT_LOOKUP_SETTLE_MS,
            max_chars: DEFAULT_LOOKUP_MAX_CHARS,
            max_lines: DEFAULT_LOOKUP_MAX_LINES,
            enable_non_agent_panes: DEFAULT_LOOKUP_ENABLE_NON_AGENT_PANES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntigravityConfig {
    pub model: String,
    pub thought_level: String,
    /// Raw user-configured `[backends.antigravity].binary_path`, if any.
    pub binary_path: Option<String>,
    /// Host-native `agy` binary discovered at config resolution time.
    pub resolved_binary: Option<PathBuf>,
    pub auth: AntigravityAuthMode,
    pub timeouts: TimeoutConfig,
    /// True when resolved via `[coach].backend = "auto"` rather than explicit `"antigravity"`.
    pub from_auto: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntigravityAcpConfig {
    pub name: String,
    pub binary_path: PathBuf,
    pub model: String,
    pub thought_level: String,
    pub auth: AntigravityAuthMode,
    pub coach_home: PathBuf,
    pub timeouts: TimeoutConfig,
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
    /// Antigravity ACP backend (`agy acp`), either explicit or resolved via `"auto"`.
    Antigravity(AntigravityConfig),
    /// Configured OpenAI-compatible HTTP/SSE backend (preset or custom).
    OpenAiCompat(OpenAiCompatConfig),
    /// No usable backend configured or discovered (reports `setup_required`).
    Unconfigured {
        backend: String,
        model: String,
        reason: String,
        hint: String,
        /// Reserved for legacy compatibility (false for missing `agy`).
        is_default_auto: bool,
    },
}

impl ResolvedBackend {
    pub fn backend_name(&self) -> &str {
        match self {
            Self::Antigravity(_) => "antigravity",
            Self::OpenAiCompat(cfg) => &cfg.name,
            Self::Unconfigured { backend, .. } => backend,
        }
    }

    pub fn model_name(&self) -> &str {
        match self {
            Self::Antigravity(cfg) => &cfg.model,
            Self::OpenAiCompat(cfg) => &cfg.model,
            Self::Unconfigured { model, .. } => model,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendReadiness {
    Ready,
    MissingPrereq { message: String, hint: String },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawConfigFile {
    coach: RawCoachSection,
    timeouts: RawTimeoutsSection,
    lookup: RawLookupSection,
    backends: BTreeMap<String, RawBackendOverride>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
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
#[serde(default, deny_unknown_fields)]
struct RawTimeoutsSection {
    warmup_ms: Option<u64>,
    ttft_ms: Option<u64>,
    chunk_idle_ms: Option<u64>,
    total_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawLookupSection {
    settle_ms: Option<u64>,
    max_chars: Option<usize>,
    max_lines: Option<usize>,
    enable_non_agent_panes: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawBackendOverride {
    adapter: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    api_key_env: Option<String>,
    structured_output_mode: Option<StructuredOutputMode>,
    extra_body: Option<toml::Table>,
    thought_level: Option<String>,
    binary_path: Option<String>,
    auth: Option<AntigravityAuthMode>,
}

#[derive(Debug, Clone, Default)]
pub struct BackendAuthSummaryItem {
    pub api_key_env: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ConfigBackendsSummary {
    pub active_backend: String,
    pub antigravity_auth: Option<String>,
    pub backends: BTreeMap<String, BackendAuthSummaryItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoadedCoachConfig {
    pub backend: ResolvedBackend,
    pub lookup: LookupConfig,
    pub timeouts: TimeoutConfig,
    pub available_backends: Vec<String>,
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

pub fn builtin_backend_names() -> &'static [&'static str] {
    &[
        "antigravity",
        "deepseek",
        "openai",
        "gemini",
        "ollama",
        "llama-server",
    ]
}

fn default_available_backends() -> Vec<String> {
    let mut out = vec!["auto".to_string()];
    out.extend(builtin_backend_names().iter().map(|s| (*s).to_string()));
    out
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

/// Discovers host-native `agy` binary in spec order:
/// `backends.antigravity.binary_path` > process `PATH` > OS default install paths.
/// When an explicit `binary_path` is provided and does not exist, returns `None`.
pub fn discover_agy_binary(explicit_path: Option<&str>) -> Option<PathBuf> {
    crate::provider::acp::discovery::discover_agy_binary(explicit_path.map(Path::new))
}

/// Checks for forbidden plaintext `api_key` keys anywhere in `config.toml`.
/// Never includes secret values in the returned diagnostic message.
pub fn detect_plaintext_api_key(raw_text: &str) -> std::result::Result<(), String> {
    let table: toml::Table = raw_text
        .parse()
        .map_err(|err| format!("config.toml parse error: {err}"))?;

    if table.contains_key("api_key") {
        return Err(
            "Plaintext `api_key` is not allowed in config.toml. Remove it and use `api_key_env` or `herdr-coach auth set <name> --stdin`.".to_string(),
        );
    }
    if let Some(coach) = table.get("coach").and_then(|v| v.as_table()) {
        if coach.contains_key("api_key") {
            return Err(
                "Plaintext `api_key` is not allowed under [coach] in config.toml. Use `api_key_env` or `herdr-coach auth set <name> --stdin`.".to_string(),
            );
        }
    }
    if let Some(backends) = table.get("backends").and_then(|v| v.as_table()) {
        for (name, val) in backends {
            if let Some(sub) = val.as_table() {
                if sub.contains_key("api_key") {
                    return Err(format!(
                        "Plaintext `api_key` is not allowed under [backends.{name}] in config.toml. Remove it and use `api_key_env` or `herdr-coach auth set {name} --stdin`."
                    ));
                }
            }
        }
    }
    Ok(())
}

pub fn config_path(coach_home: &Path) -> PathBuf {
    coach_home.join("config.toml")
}

/// Strictly parses and validates `config.toml` content.
/// Used by hot-reload (to retain last known-good on invalid edits), `config show`, and `use`.
pub fn parse_coach_config_strict(raw_text: &str) -> std::result::Result<LoadedCoachConfig, String> {
    let discovery = AgyDiscoveryEnv::from_system();
    parse_coach_config_strict_with_discovery(raw_text, &discovery)
}

pub fn parse_coach_config_strict_with_discovery(
    raw_text: &str,
    discovery: &AgyDiscoveryEnv,
) -> std::result::Result<LoadedCoachConfig, String> {
    detect_plaintext_api_key(raw_text)?;

    let parsed: RawConfigFile =
        toml::from_str(raw_text).map_err(|err| format!("config.toml schema error: {err}"))?;

    validate_raw_config(&parsed)?;
    resolve_parsed_config(&parsed, discovery)
}

fn validate_raw_config(parsed: &RawConfigFile) -> std::result::Result<(), String> {
    if let Some(0) = parsed.timeouts.warmup_ms {
        return Err("[timeouts].warmup_ms must be > 0".to_string());
    }
    if let Some(0) = parsed.timeouts.ttft_ms {
        return Err("[timeouts].ttft_ms must be > 0".to_string());
    }
    if let Some(0) = parsed.timeouts.chunk_idle_ms {
        return Err("[timeouts].chunk_idle_ms must be > 0".to_string());
    }
    if let Some(0) = parsed.timeouts.total_ms {
        return Err("[timeouts].total_ms must be > 0".to_string());
    }
    if let Some(0) = parsed.lookup.max_chars {
        return Err("[lookup].max_chars must be > 0".to_string());
    }
    if let Some(0) = parsed.lookup.max_lines {
        return Err("[lookup].max_lines must be > 0".to_string());
    }

    for (name, ov) in &parsed.backends {
        if let Some(adapter) = ov.adapter.as_deref() {
            if adapter != "openai-compat" && adapter != "antigravity-acp" {
                return Err(format!(
                    "Unsupported adapter `{adapter}` under [backends.{name}] (expected `openai-compat` or `antigravity-acp`)"
                ));
            }
        }
        if let Some(thought) = ov.thought_level.as_deref() {
            if thought.trim().is_empty() {
                return Err(format!(
                    "[backends.{name}].thought_level must not be empty"
                ));
            }
        }
    }

    Ok(())
}

fn build_lookup_config(raw: &RawLookupSection) -> LookupConfig {
    LookupConfig {
        settle_ms: raw.settle_ms.unwrap_or(DEFAULT_LOOKUP_SETTLE_MS),
        max_chars: raw.max_chars.unwrap_or(DEFAULT_LOOKUP_MAX_CHARS),
        max_lines: raw.max_lines.unwrap_or(DEFAULT_LOOKUP_MAX_LINES),
        enable_non_agent_panes: raw
            .enable_non_agent_panes
            .unwrap_or(DEFAULT_LOOKUP_ENABLE_NON_AGENT_PANES),
    }
}

fn build_timeouts(raw: &RawTimeoutsSection, default_ttft: u64) -> TimeoutConfig {
    TimeoutConfig {
        warmup_ms: raw.warmup_ms.unwrap_or(DEFAULT_WARMUP_MS),
        ttft_ms: raw.ttft_ms.unwrap_or(default_ttft),
        chunk_idle_ms: raw.chunk_idle_ms.unwrap_or(DEFAULT_CHUNK_IDLE_MS),
        total_ms: raw.total_ms.unwrap_or(DEFAULT_TOTAL_MS),
    }
}

fn collect_available_backends(parsed: &RawConfigFile) -> Vec<String> {
    let mut out = default_available_backends();
    for name in parsed.backends.keys() {
        if !out.iter().any(|existing| existing == name) {
            out.push(name.clone());
        }
    }
    out
}

fn build_antigravity_config(
    ov: Option<&RawBackendOverride>,
    timeouts: TimeoutConfig,
    discovery: &AgyDiscoveryEnv,
    from_auto: bool,
) -> AntigravityConfig {
    let binary_path = ov
        .and_then(|o| o.binary_path.clone())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let resolved_binary = discover_agy_binary_with(binary_path.as_deref().map(Path::new), discovery);
    AntigravityConfig {
        model: ov
            .and_then(|o| o.model.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_ANTIGRAVITY_MODEL.to_string()),
        thought_level: ov
            .and_then(|o| o.thought_level.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_ANTIGRAVITY_THOUGHT_LEVEL.to_string()),
        binary_path,
        resolved_binary,
        auth: ov.and_then(|o| o.auth).unwrap_or_default(),
        timeouts,
        from_auto,
    }
}

fn resolve_parsed_config(
    parsed: &RawConfigFile,
    discovery: &AgyDiscoveryEnv,
) -> std::result::Result<LoadedCoachConfig, String> {
    let lookup = build_lookup_config(&parsed.lookup);
    let available_backends = collect_available_backends(parsed);
    let backend_name = parsed.coach.backend.trim();

    if backend_name.is_empty() || backend_name == "auto" {
        let timeouts = build_timeouts(&parsed.timeouts, DEFAULT_TTFT_MS);
        let agy_cfg = build_antigravity_config(
            parsed.backends.get("antigravity"),
            timeouts.clone(),
            discovery,
            true,
        );
        if agy_cfg.resolved_binary.is_some() {
            return Ok(LoadedCoachConfig {
                backend: ResolvedBackend::Antigravity(agy_cfg),
                lookup,
                timeouts,
                available_backends,
                config_warning: None,
            });
        }
        let reason = match agy_cfg.binary_path.as_deref() {
            Some(p) => format!("Antigravity CLI (`agy`) not found at configured binary_path `{p}`"),
            None => "Antigravity CLI (`agy`) not found in PATH or default install locations"
                .to_string(),
        };
        return Ok(LoadedCoachConfig {
            backend: ResolvedBackend::Unconfigured {
                backend: "auto".to_string(),
                model: String::new(),
                reason,
                hint: "Install Antigravity CLI (`agy`), set [backends.antigravity].binary_path, or run `herdr-coach use <backend>`.".to_string(),
                is_default_auto: false,
            },
            lookup,
            timeouts,
            available_backends,
            config_warning: None,
        });
    }

    if backend_name == "antigravity" {
        let timeouts = build_timeouts(&parsed.timeouts, DEFAULT_TTFT_MS);
        let cfg = build_antigravity_config(
            parsed.backends.get("antigravity"),
            timeouts.clone(),
            discovery,
            false,
        );
        return Ok(LoadedCoachConfig {
            backend: ResolvedBackend::Antigravity(cfg),
            lookup,
            timeouts,
            available_backends,
            config_warning: None,
        });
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
        let timeouts = build_timeouts(&parsed.timeouts, default_ttft);

        return Ok(LoadedCoachConfig {
            backend: ResolvedBackend::OpenAiCompat(OpenAiCompatConfig {
                name: backend_name.to_string(),
                base_url,
                model,
                api_key_env,
                structured_output_mode,
                extra_body,
                blank_whitespace_retry: preset.blank_whitespace_retry
                    || structured_output_mode == StructuredOutputMode::JsonObject,
                timeouts: timeouts.clone(),
            }),
            lookup,
            timeouts,
            available_backends,
            config_warning: None,
        });
    }

    // Custom [backends.<name>] entry
    if let Some(custom) = override_cfg {
        let adapter = custom.adapter.as_deref().unwrap_or("openai-compat");
        if adapter != "openai-compat" {
            return Err(format!(
                "Unsupported adapter `{adapter}` for custom backend `{backend_name}` (expected `openai-compat`)"
            ));
        }

        let Some(base_url) = custom.base_url.clone().filter(|s| !s.trim().is_empty()) else {
            return Err(format!(
                "Backend `{backend_name}` is missing required `base_url` under [backends.{backend_name}]"
            ));
        };

        let Some(model) = custom.model.clone().filter(|s| !s.trim().is_empty()) else {
            return Err(format!(
                "Backend `{backend_name}` is missing required `model` under [backends.{backend_name}]"
            ));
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
        let timeouts = build_timeouts(&parsed.timeouts, default_ttft);

        return Ok(LoadedCoachConfig {
            backend: ResolvedBackend::OpenAiCompat(OpenAiCompatConfig {
                name: backend_name.to_string(),
                base_url,
                model,
                api_key_env,
                structured_output_mode,
                extra_body,
                blank_whitespace_retry: structured_output_mode == StructuredOutputMode::JsonObject,
                timeouts: timeouts.clone(),
            }),
            lookup,
            timeouts,
            available_backends,
            config_warning: None,
        });
    }

    Err(format!(
        "Unknown Coach Backend `{backend_name}` (valid presets: auto, antigravity, deepseek, openai, gemini, ollama, llama-server, or define [backends.{backend_name}] in config.toml)"
    ))
}

/// Loads `config.toml` from `<coachHome>/config.toml` and resolves the active
/// Coach Backend configuration, `[lookup]`, `[timeouts]`, and built-in presets.
pub fn load_coach_config(coach_home: &Path) -> LoadedCoachConfig {
    let discovery = AgyDiscoveryEnv::from_system();
    let path = config_path(coach_home);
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
                lookup: LookupConfig::default(),
                timeouts: TimeoutConfig::default(),
                available_backends: default_available_backends(),
                config_warning: Some(format!("Failed to read config.toml: {err}")),
            };
        }
    };

    load_coach_config_with_discovery(&raw_text, &discovery)
}

pub fn load_coach_config_from_str(raw_text: &str) -> LoadedCoachConfig {
    let discovery = AgyDiscoveryEnv::from_system();
    load_coach_config_with_discovery(raw_text, &discovery)
}

pub fn load_coach_config_with_discovery(
    raw_text: &str,
    discovery: &AgyDiscoveryEnv,
) -> LoadedCoachConfig {
    match parse_coach_config_strict_with_discovery(raw_text, discovery) {
        Ok(loaded) => loaded,
        Err(err_msg) => LoadedCoachConfig {
            backend: ResolvedBackend::Unconfigured {
                backend: "auto".to_string(),
                model: String::new(),
                reason: err_msg.clone(),
                hint: "Fix syntax or schema errors in config.toml.".to_string(),
                is_default_auto: false,
            },
            lookup: LookupConfig::default(),
            timeouts: TimeoutConfig::default(),
            available_backends: default_available_backends(),
            config_warning: Some(err_msg),
        },
    }
}

/// Loads and validates `config.toml` strictly for hot-reload and CLI commands.
/// A missing `config.toml` is treated as the valid default configuration.
pub fn load_coach_config_strict(coach_home: &Path) -> std::result::Result<LoadedCoachConfig, String> {
    let discovery = AgyDiscoveryEnv::from_system();
    let path = config_path(coach_home);
    let raw_text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return resolve_parsed_config(&RawConfigFile::default(), &discovery);
        }
        Err(err) => return Err(format!("Failed to read config.toml: {err}")),
    };
    parse_coach_config_strict_with_discovery(&raw_text, &discovery)
}

/// Checks whether the resolved backend has its required binary or credentials available.
pub fn check_backend_readiness(coach_home: &Path, backend: &ResolvedBackend) -> BackendReadiness {
    match backend {
        ResolvedBackend::Antigravity(cfg) => {
            let discovered = cfg
                .resolved_binary
                .clone()
                .or_else(|| discover_agy_binary(cfg.binary_path.as_deref()));
            if discovered.is_none() {
                let location_msg = match cfg.binary_path.as_deref() {
                    Some(p) => format!("Antigravity CLI `agy` not found at `{p}`"),
                    None => "Antigravity CLI `agy` not found on PATH or default install locations"
                        .to_string(),
                };
                return BackendReadiness::MissingPrereq {
                    message: location_msg,
                    hint: "Install Antigravity CLI (`agy`), set [backends.antigravity].binary_path, or switch with `herdr-coach use <backend>`.".to_string(),
                };
            }
            if cfg.auth == AntigravityAuthMode::GeminiApiKey {
                match resolve_backend_secret(Some(coach_home), "antigravity", Some("GEMINI_API_KEY"))
                {
                    Ok(Some(_)) => BackendReadiness::Ready,
                    Ok(None) => BackendReadiness::MissingPrereq {
                        message: "Missing GEMINI_API_KEY for `antigravity` (auth = \"gemini-api-key\")".to_string(),
                        hint: "Export GEMINI_API_KEY or run `herdr-coach auth set antigravity --stdin`.".to_string(),
                    },
                    Err(err) => BackendReadiness::MissingPrereq {
                        message: format!("Failed to read secrets.toml: {err}"),
                        hint: "Check `herdr-coach auth status`.".to_string(),
                    },
                }
            } else {
                BackendReadiness::Ready
            }
        }
        ResolvedBackend::OpenAiCompat(cfg) => {
            let Some(env_name) = cfg.api_key_env.as_deref() else {
                return BackendReadiness::Ready;
            };
            match resolve_backend_secret(Some(coach_home), &cfg.name, Some(env_name)) {
                Ok(Some(_)) => BackendReadiness::Ready,
                Ok(None) => BackendReadiness::MissingPrereq {
                    message: format!("Missing API key for `{}` ({env_name})", cfg.name),
                    hint: format!(
                        "Export {env_name} or run `herdr-coach auth set {} --stdin`.",
                        cfg.name
                    ),
                },
                Err(err) => BackendReadiness::MissingPrereq {
                    message: format!("Failed to read secrets.toml: {err}"),
                    hint: "Check `herdr-coach auth status`.".to_string(),
                },
            }
        }
        ResolvedBackend::Unconfigured {
            is_default_auto,
            reason,
            hint,
            ..
        } => {
            if *is_default_auto {
                BackendReadiness::Ready
            } else {
                BackendReadiness::MissingPrereq {
                    message: reason.clone(),
                    hint: hint.clone(),
                }
            }
        }
    }
}

/// Validates `target_backend`, updates ONLY `[coach].backend` in `<coachHome>/config.toml`
/// via comment-preserving `toml_edit`, writes atomically, and returns the resulting config.
pub fn update_backend_in_config_toml(
    coach_home: &Path,
    target_backend: &str,
) -> Result<LoadedCoachConfig> {
    let target = target_backend.trim();
    if target.is_empty() {
        return Err(anyhow!("Target backend name must not be empty"));
    }

    let path = config_path(coach_home);
    let existing_raw = match std::fs::read_to_string(&path) {
        Ok(s) => Some(s),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };

    let base_text = existing_raw.as_deref().unwrap_or(STARTER_CONFIG_TOML);

    // Reject plaintext api_key or broken TOML before mutating.
    detect_plaintext_api_key(base_text).map_err(|e| anyhow!(e))?;

    let mut doc: toml_edit::DocumentMut = base_text
        .parse()
        .with_context(|| format!("parse {} with toml_edit", path.display()))?;

    // Preserve any existing inline trailing comment / formatting on `[coach].backend`.
    if !doc.contains_key("coach") {
        let mut coach_tbl = toml_edit::Table::new();
        coach_tbl.insert("backend", toml_edit::value(target));
        doc.insert("coach", toml_edit::Item::Table(coach_tbl));
    } else if let Some(coach_tbl) = doc["coach"].as_table_mut() {
        if let Some(existing_val) = coach_tbl.get_mut("backend").and_then(|i| i.as_value_mut()) {
            let decor = existing_val.decor().clone();
            let mut new_val = toml_edit::Value::from(target);
            *new_val.decor_mut() = decor;
            *existing_val = new_val;
        } else {
            coach_tbl.insert("backend", toml_edit::value(target));
        }
    } else {
        return Err(anyhow!("[coach] in config.toml is not a table"));
    }

    let updated_text = doc.to_string();

    // Strictly validate the resulting config BEFORE writing to disk.
    let validated = parse_coach_config_strict(&updated_text).map_err(|e| anyhow!(e))?;

    std::fs::create_dir_all(coach_home)
        .with_context(|| format!("create directory {}", coach_home.display()))?;
    let mut nonce = [0u8; 4];
    let _ = getrandom::getrandom(&mut nonce);
    let tmp = coach_home.join(format!(
        "config.toml.tmp.{}.{:02x}{:02x}{:02x}{:02x}",
        std::process::id(),
        nonce[0],
        nonce[1],
        nonce[2],
        nonce[3]
    ));
    std::fs::write(&tmp, updated_text.as_bytes())
        .with_context(|| format!("write temp config {}", tmp.display()))?;
    if let Err(err) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("atomically replace {}", path.display()));
    }

    Ok(validated)
}

/// Builds a readable TOML rendering of the effective merged configuration
/// (presets + user overrides + custom backends) with all secrets masked.
pub fn render_effective_config_show(coach_home: &Path) -> Result<String> {
    let discovery = AgyDiscoveryEnv::from_system();
    let path = config_path(coach_home);
    let raw_text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };

    // Enforce strict validation + plaintext api_key rejection before printing anything.
    let loaded = if raw_text.is_empty() {
        resolve_parsed_config(&RawConfigFile::default(), &discovery).map_err(|e| anyhow!(e))?
    } else {
        parse_coach_config_strict_with_discovery(&raw_text, &discovery).map_err(|e| anyhow!(e))?
    };

    let parsed: RawConfigFile = if raw_text.is_empty() {
        RawConfigFile::default()
    } else {
        toml::from_str(&raw_text)?
    };

    let mut out = String::new();
    out.push_str(&format!("# Config directory: {}\n", coach_home.display()));
    out.push_str(&format!("# Config file:      {}\n\n", path.display()));

    out.push_str("[coach]\n");
    let configured_backend = if parsed.coach.backend.trim().is_empty() {
        "auto"
    } else {
        parsed.coach.backend.trim()
    };
    out.push_str(&format!("backend = {:?}\n", configured_backend));
    out.push_str(&format!(
        "resolved_backend = {:?}\n",
        loaded.backend.backend_name()
    ));
    if !loaded.backend.model_name().is_empty() {
        out.push_str(&format!("resolved_model = {:?}\n", loaded.backend.model_name()));
    }
    out.push('\n');

    out.push_str("[timeouts]\n");
    out.push_str(&format!("warmup_ms = {}\n", loaded.timeouts.warmup_ms));
    out.push_str(&format!("ttft_ms = {}\n", loaded.timeouts.ttft_ms));
    out.push_str(&format!("chunk_idle_ms = {}\n", loaded.timeouts.chunk_idle_ms));
    out.push_str(&format!("total_ms = {}\n\n", loaded.timeouts.total_ms));

    out.push_str("[lookup]\n");
    out.push_str(&format!("settle_ms = {}\n", loaded.lookup.settle_ms));
    out.push_str(&format!("max_chars = {}\n", loaded.lookup.max_chars));
    out.push_str(&format!("max_lines = {}\n", loaded.lookup.max_lines));
    out.push_str(&format!(
        "enable_non_agent_panes = {}\n",
        loaded.lookup.enable_non_agent_panes
    ));

    let mut all_names = BTreeSet::new();
    for &b in builtin_backend_names() {
        all_names.insert(b.to_string());
    }
    for custom in parsed.backends.keys() {
        all_names.insert(custom.clone());
    }

    for name in all_names {
        out.push_str(&format!("\n[backends.{name}]\n"));
        if name == "antigravity" {
            let ov = parsed.backends.get("antigravity");
            let model = ov
                .and_then(|o| o.model.as_deref())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(DEFAULT_ANTIGRAVITY_MODEL);
            let thought_level = ov
                .and_then(|o| o.thought_level.as_deref())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(DEFAULT_ANTIGRAVITY_THOUGHT_LEVEL);
            let auth = ov
                .and_then(|o| o.auth)
                .unwrap_or(AntigravityAuthMode::AgyLogin);
            let binary_path = ov.and_then(|o| o.binary_path.as_deref());
            let discovered = discover_agy_binary(binary_path);

            out.push_str("adapter = \"antigravity-acp\"\n");
            out.push_str(&format!("model = {:?}\n", model));
            out.push_str(&format!("thought_level = {:?}\n", thought_level));
            out.push_str(&format!("auth = {:?}\n", auth.as_str()));
            if let Some(bp) = binary_path {
                out.push_str(&format!("binary_path = {:?}\n", bp));
            }
            if let Some(found) = discovered {
                out.push_str(&format!("discovered_binary = {:?}\n", found.display().to_string()));
            } else {
                out.push_str("discovered_binary = \"not found\"\n");
            }
            if auth == AntigravityAuthMode::GeminiApiKey {
                let cred = describe_masked_credential(coach_home, "antigravity", Some("GEMINI_API_KEY"));
                out.push_str(&format!("credential = {:?}\n", cred));
            } else {
                out.push_str("credential = \"agy-login\"\n");
            }
            continue;
        }

        let ov = parsed.backends.get(&name);
        if let Some(preset) = builtin_openai_preset(&name) {
            let base_url = ov
                .and_then(|o| o.base_url.as_deref())
                .unwrap_or(preset.base_url);
            let model = ov.and_then(|o| o.model.as_deref()).unwrap_or(preset.model);
            let api_key_env = match ov.and_then(|o| o.api_key_env.as_deref()) {
                Some("") => None,
                Some(env) => Some(env),
                None => preset.api_key_env,
            };
            let mode = ov
                .and_then(|o| o.structured_output_mode)
                .unwrap_or(preset.structured_output_mode);
            let cred = describe_masked_credential(coach_home, &name, api_key_env);

            out.push_str("adapter = \"openai-compat\"\n");
            out.push_str(&format!("base_url = {:?}\n", base_url));
            out.push_str(&format!("model = {:?}\n", model));
            if let Some(env) = api_key_env {
                out.push_str(&format!("api_key_env = {:?}\n", env));
            }
            out.push_str(&format!("structured_output_mode = {:?}\n", mode.as_str()));
            out.push_str(&format!("credential = {:?}\n", cred));
        } else if let Some(custom) = ov {
            let adapter = custom.adapter.as_deref().unwrap_or("openai-compat");
            let base_url = custom.base_url.as_deref().unwrap_or("");
            let model = custom.model.as_deref().unwrap_or("");
            let api_key_env = custom
                .api_key_env
                .as_deref()
                .filter(|s| !s.trim().is_empty());
            let mode = custom
                .structured_output_mode
                .unwrap_or(StructuredOutputMode::JsonSchema);
            let cred = describe_masked_credential(coach_home, &name, api_key_env);

            out.push_str(&format!("adapter = {:?}\n", adapter));
            out.push_str(&format!("base_url = {:?}\n", base_url));
            out.push_str(&format!("model = {:?}\n", model));
            if let Some(env) = api_key_env {
                out.push_str(&format!("api_key_env = {:?}\n", env));
            }
            out.push_str(&format!("structured_output_mode = {:?}\n", mode.as_str()));
            out.push_str(&format!("credential = {:?}\n", cred));
        }
    }

    Ok(out)
}

fn describe_masked_credential(
    coach_home: &Path,
    backend_name: &str,
    api_key_env: Option<&str>,
) -> String {
    match resolve_backend_secret(Some(coach_home), backend_name, api_key_env) {
        Ok(Some(secret)) => match secret.source {
            SecretSource::Env(var) => format!("env:{var} ({})", mask_secret(&secret.value)),
            SecretSource::SecretsFile => {
                format!("secrets.toml ({})", mask_secret(&secret.value))
            }
        },
        Ok(None) => {
            if api_key_env.is_some() {
                "missing".to_string()
            } else {
                "keyless".to_string()
            }
        }
        Err(_) => "error reading secrets.toml".to_string(),
    }
}

pub fn read_raw_config_backends_summary(coach_home: &Path) -> ConfigBackendsSummary {
    let mut backends = BTreeMap::new();
    for &name in builtin_backend_names() {
        if let Some(preset) = builtin_openai_preset(name) {
            backends.insert(
                name.to_string(),
                BackendAuthSummaryItem {
                    api_key_env: preset.api_key_env.map(str::to_string),
                },
            );
        }
    }

    let path = config_path(coach_home);
    let raw = std::fs::read_to_string(&path).unwrap_or_default();
    let parsed: RawConfigFile = toml::from_str(&raw).unwrap_or_default();

    let mut antigravity_auth = None;
    for (name, ov) in &parsed.backends {
        if name == "antigravity" {
            antigravity_auth = ov.auth.map(|a| a.as_str().to_string());
            continue;
        }
        let default_env =
            builtin_openai_preset(name).and_then(|p| p.api_key_env.map(str::to_string));
        let api_key_env = match ov.api_key_env.as_deref() {
            Some("") => None,
            Some(env) => Some(env.to_string()),
            None => default_env,
        };
        backends.insert(name.clone(), BackendAuthSummaryItem { api_key_env });
    }

    let active_backend = if parsed.coach.backend.trim().is_empty() {
        "auto".to_string()
    } else {
        parsed.coach.backend.trim().to_string()
    };

    ConfigBackendsSummary {
        active_backend,
        antigravity_auth,
        backends,
    }
}
