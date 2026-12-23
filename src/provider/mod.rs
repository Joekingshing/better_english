pub mod acp;
pub mod openai_compat;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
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
        }
    }
}

/// Thin transport-level Coach Backend streaming interface sitting beneath `CoachEngine`.
#[async_trait]
pub trait CoachProvider: Send + Sync {
    fn backend_name(&self) -> &str;
    fn model_name(&self) -> &str;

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

    /// Gracefully terminates any long-lived backend subprocesses owned by this provider.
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
