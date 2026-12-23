pub mod acp;
pub mod openai_compat;

use crate::config::coach_config::{
    check_backend_readiness, discover_agy_binary, AntigravityAcpConfig, BackendReadiness,
    ResolvedBackend, TimeoutConfig,
};
use crate::engine::CoachEngine;
use crate::provider::acp::{AcpHealth, AntigravityAcpAdapter};
use crate::provider::openai_compat::OpenAiCompatAdapter;
use crate::ws::protocol::DaemonHealth;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoachTask {
    PromptCoaching,
    SelectionLookup,
}

#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub task: CoachTask,
    pub system_prompt: String,
    pub user_prompt: String,
    pub temperature: f32,
    pub max_tokens: u32,
    pub json_schema_name: &'static str,
    pub json_schema: Value,
    pub total_deadline: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    SetupRequired,
    AuthFailed,
    QuotaOrRateLimited,
    TransientOrProcessError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderError {
    pub class: ErrorClass,
    pub message: String,
    pub hint: String,
    pub retryable: bool,
    pub cooldown_ms: Option<u64>,
    pub cancelled: bool,
    /// True ONLY for pre-first-token transient network or HTTP `5xx` errors eligible for
    /// the bounded 1 silent retry (`300-500 ms` backoff). Never set for auth, quota, 404,
    /// timeouts, loopback connection refused, or circuit-breaker-open errors.
    pub auto_retry_transient: bool,
}

impl ProviderError {
    pub fn cancelled() -> Self {
        Self {
            class: ErrorClass::TransientOrProcessError,
            message: "Request cancelled".to_string(),
            hint: String::new(),
            retryable: false,
            cooldown_ms: None,
            cancelled: true,
            auto_retry_transient: false,
        }
    }

    pub fn setup_required(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            class: ErrorClass::SetupRequired,
            message: message.into(),
            hint: hint.into(),
            retryable: false,
            cooldown_ms: None,
            cancelled: false,
            auto_retry_transient: false,
        }
    }

    pub fn auth_failed(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            class: ErrorClass::AuthFailed,
            message: message.into(),
            hint: hint.into(),
            retryable: false,
            cooldown_ms: None,
            cancelled: false,
            auto_retry_transient: false,
        }
    }

    pub fn quota_limited(
        message: impl Into<String>,
        hint: impl Into<String>,
        cooldown_ms: Option<u64>,
    ) -> Self {
        Self {
            class: ErrorClass::QuotaOrRateLimited,
            message: message.into(),
            hint: hint.into(),
            retryable: false,
            cooldown_ms,
            cancelled: false,
            auto_retry_transient: false,
        }
    }

    pub fn transient(
        message: impl Into<String>,
        hint: impl Into<String>,
        retryable: bool,
    ) -> Self {
        Self {
            class: ErrorClass::TransientOrProcessError,
            message: message.into(),
            hint: hint.into(),
            retryable,
            cooldown_ms: None,
            cancelled: false,
            auto_retry_transient: false,
        }
    }

    pub fn transient_auto_retryable(
        message: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            class: ErrorClass::TransientOrProcessError,
            message: message.into(),
            hint: hint.into(),
            retryable: true,
            cooldown_ms: None,
            cancelled: false,
            auto_retry_transient: true,
        }
    }
}

/// Thin transport-level Coach Backend streaming interface sitting beneath `CoachEngine`.
#[async_trait]
pub trait CoachProvider: Send + Sync {
    fn backend_name(&self) -> &str;
    fn model_name(&self) -> &str;

    /// Effective timeout budgets (`warmup_ms`, `ttft_ms`, `chunk_idle_ms`, `total_ms`).
    fn timeouts(&self) -> TimeoutConfig {
        TimeoutConfig::default()
    }

    /// Whether blank-whitespace / malformed JSON responses should trigger the bounded
    /// 1 silent retry (e.g. DeepSeek `json_object` blank-whitespace failure mode).
    fn supports_blank_json_retry(&self) -> bool {
        false
    }

    /// Resets any open process circuit breaker (e.g. on manual retry, config reload, or doctor).
    fn reset_circuit_breaker(&self) {}

    /// Returns true if the provider's circuit breaker is currently open.
    fn is_circuit_breaker_open(&self) -> bool {
        false
    }

    /// Optional non-blocking startup warm-up hook (e.g. spawning persistent `agy acp`
    /// and pre-initializing 1 standby session).
    async fn warm_up(&self) {}

    /// Optional graceful shutdown hook invoked when swapping or reloading providers
    /// (e.g. terminating a persistent `agy acp` subprocess).
    async fn shutdown(&self) {}

    /// Streams raw assistant text chunks to `chunk_tx` until completion, cancellation,
    /// or transport error.
    async fn stream_completion(
        &self,
        req: CompletionRequest,
        chunk_tx: mpsc::Sender<String>,
        cancel: CancellationToken,
    ) -> Result<(), ProviderError>;
}

pub struct BuiltProvider {
    pub engine: Arc<CoachEngine>,
    pub health: DaemonHealth,
    pub detail: Option<String>,
    pub acp_health_rx: Option<watch::Receiver<AcpHealth>>,
}

/// Clean provider-factory seam used on daemon startup, `config.toml` hot-reload, and
/// explicit `backend.switch` swaps.
pub fn build_provider_for_backend(coach_home: &Path, backend: &ResolvedBackend) -> BuiltProvider {
    match backend {
        ResolvedBackend::OpenAiCompat(oai_cfg) => {
            let readiness = check_backend_readiness(coach_home, backend);
            match OpenAiCompatAdapter::new_with_coach_home(
                oai_cfg.clone(),
                coach_home.to_path_buf(),
            ) {
                Ok(adapter) => {
                    let provider: Arc<dyn CoachProvider> = Arc::new(adapter);
                    let (health, detail) = match readiness {
                        BackendReadiness::Ready => (DaemonHealth::Ready, None),
                        BackendReadiness::MissingPrereq { message, hint } => {
                            (DaemonHealth::Error, Some(format!("{message} — {hint}")))
                        }
                    };
                    BuiltProvider {
                        engine: Arc::new(CoachEngine::with_provider(provider)),
                        health,
                        detail,
                        acp_health_rx: None,
                    }
                }
                Err(err) => BuiltProvider {
                    engine: Arc::new(CoachEngine::unconfigured(err.message.clone(), err.hint)),
                    health: DaemonHealth::Error,
                    detail: Some(err.message),
                    acp_health_rx: None,
                },
            }
        }
        ResolvedBackend::Antigravity(agy_cfg) => {
            match check_backend_readiness(coach_home, backend) {
                BackendReadiness::MissingPrereq { message, hint } => BuiltProvider {
                    engine: Arc::new(CoachEngine::unconfigured(message.clone(), hint.clone())),
                    health: DaemonHealth::Error,
                    detail: Some(format!("{message} — {hint}")),
                    acp_health_rx: None,
                },
                BackendReadiness::Ready => {
                    let Some(binary_path) = agy_cfg
                        .resolved_binary
                        .clone()
                        .or_else(|| discover_agy_binary(agy_cfg.binary_path.as_deref()))
                    else {
                        let reason = "Antigravity CLI (`agy`) not found".to_string();
                        let hint = "Install Antigravity CLI (`agy`) or switch Coach Backend."
                            .to_string();
                        return BuiltProvider {
                            engine: Arc::new(CoachEngine::unconfigured(reason.clone(), hint)),
                            health: DaemonHealth::Error,
                            detail: Some(reason),
                            acp_health_rx: None,
                        };
                    };
                    let adapter = Arc::new(AntigravityAcpAdapter::new(AntigravityAcpConfig {
                        name: "antigravity".to_string(),
                        binary_path,
                        model: agy_cfg.model.clone(),
                        thought_level: agy_cfg.thought_level.clone(),
                        auth: agy_cfg.auth,
                        coach_home: coach_home.to_path_buf(),
                        timeouts: agy_cfg.timeouts.clone(),
                    }));
                    let health_rx = adapter.subscribe_health();
                    let provider: Arc<dyn CoachProvider> = adapter;
                    BuiltProvider {
                        engine: Arc::new(CoachEngine::with_provider(provider)),
                        health: DaemonHealth::Warming,
                        detail: Some("Warming up Coach Backend...".to_string()),
                        acp_health_rx: Some(health_rx),
                    }
                }
            }
        }
        ResolvedBackend::Unconfigured {
            reason,
            hint,
            is_default_auto,
            ..
        } => {
            let (health, detail) = if *is_default_auto {
                (
                    DaemonHealth::Ready,
                    Some("Companion Daemon connected".to_string()),
                )
            } else {
                (DaemonHealth::Error, Some(reason.clone()))
            };
            BuiltProvider {
                engine: Arc::new(CoachEngine::unconfigured(reason.clone(), hint.clone())),
                health,
                detail,
                acp_health_rx: None,
            }
        }
    }
}
