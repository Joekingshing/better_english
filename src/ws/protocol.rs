use crate::config::coach_config::LookupConfig;
use crate::config::state::UiState;
use crate::engine::diff::RewriteSegment;
use crate::provider::ErrorClass;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonHealth {
    Ready,
    Warming,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub health: DaemonHealth,
    pub backend: String,
    pub model: String,
    pub lookup_paused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lookup_suppressed_until_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_warning: Option<String>,
    pub badges: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_backends: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookup_config: Option<LookupConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestLane {
    Coach,
    Lookup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoachStatus {
    Natural,
    Rewrite,
    Passthrough,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoachChip {
    pub zh: String,
    pub en: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LookupKind {
    Word,
    Phrase,
    Sentence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LookupTextField {
    Meaning,
    Note,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LookupGloss {
    pub en: String,
    pub zh: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimingMs {
    pub ttft: u64,
    pub total: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ClientFrame {
    #[serde(rename = "auth")]
    Auth {
        token: String,
        protocol_version: u32,
        client: String,
    },
    #[serde(rename = "state.update")]
    StateUpdate {
        #[serde(default)]
        lookup_paused: Option<bool>,
        #[serde(default)]
        expanded_height_px: Option<u32>,
    },
    #[serde(rename = "backend.switch")]
    BackendSwitch {
        backend: String,
    },
    #[serde(rename = "coach.request")]
    CoachRequest {
        request_id: u64,
        draft: String,
        #[serde(default)]
        bypass_cache: bool,
    },
    #[serde(rename = "lookup.request")]
    LookupRequest {
        request_id: u64,
        selection: String,
        #[serde(default)]
        context_before: String,
        #[serde(default)]
        context_after: String,
        #[serde(default)]
        bypass_cache: bool,
    },
    #[serde(rename = "request.cancel")]
    RequestCancel {
        lane: RequestLane,
        request_id: u64,
    },
    #[serde(rename = "provider.reset_circuit_breaker")]
    ProviderResetCircuitBreaker,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthErrorCode {
    InvalidToken,
    ProtocolMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ServerFrame {
    #[serde(rename = "auth.ok")]
    AuthOk {
        protocol_version: u32,
        daemon_version: String,
        min_herdr_version: String,
        state: UiState,
        status: DaemonStatus,
    },
    #[serde(rename = "auth.error")]
    AuthError {
        code: AuthErrorCode,
        message: String,
    },
    #[serde(rename = "status.update")]
    StatusUpdate {
        health: DaemonHealth,
        backend: String,
        model: String,
        lookup_paused: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        lookup_suppressed_until_ms: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        config_warning: Option<String>,
        badges: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        available_backends: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lookup_config: Option<LookupConfig>,
    },
    #[serde(rename = "coach.status")]
    CoachStatus {
        request_id: u64,
        status: CoachStatus,
    },
    #[serde(rename = "coach.rewrite_delta")]
    CoachRewriteDelta {
        request_id: u64,
        delta: String,
    },
    #[serde(rename = "coach.chip")]
    CoachChip {
        request_id: u64,
        zh: String,
        en: String,
    },
    #[serde(rename = "coach.note")]
    CoachNote {
        request_id: u64,
        text: String,
    },
    #[serde(rename = "coach.done")]
    CoachDone {
        request_id: u64,
        status: CoachStatus,
        preview_rewrite: String,
        final_rewrite: String,
        rewrite_segments: Vec<RewriteSegment>,
        chips: Vec<CoachChip>,
        notes: Vec<String>,
        token_warnings: Vec<String>,
        cached: bool,
        timing_ms: TimingMs,
    },
    #[serde(rename = "lookup.meta")]
    LookupMeta {
        request_id: u64,
        kind: LookupKind,
        headword: String,
        ipa: String,
        pos: String,
    },
    #[serde(rename = "lookup.text_delta")]
    LookupTextDelta {
        request_id: u64,
        field: LookupTextField,
        delta: String,
    },
    #[serde(rename = "lookup.gloss")]
    LookupGloss {
        request_id: u64,
        en: String,
        zh: String,
    },
    #[serde(rename = "lookup.done")]
    LookupDone {
        request_id: u64,
        kind: LookupKind,
        headword: String,
        ipa: String,
        pos: String,
        meaning: String,
        note: String,
        glosses: Vec<LookupGloss>,
        cached: bool,
        timing_ms: TimingMs,
    },
    #[serde(rename = "request.cancelled")]
    RequestCancelled {
        lane: RequestLane,
        request_id: u64,
    },
    #[serde(rename = "request.error")]
    RequestError {
        lane: RequestLane,
        request_id: u64,
        error_class: ErrorClass,
        message: String,
        hint: String,
        retryable: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cooldown_ms: Option<u64>,
    },
    #[serde(rename = "provider.circuit_breaker_reset")]
    ProviderCircuitBreakerReset {
        was_open: bool,
    },
}

impl ServerFrame {
    pub fn from_status(status: &DaemonStatus) -> Self {
        Self::StatusUpdate {
            health: status.health.clone(),
            backend: status.backend.clone(),
            model: status.model.clone(),
            lookup_paused: status.lookup_paused,
            lookup_suppressed_until_ms: status.lookup_suppressed_until_ms,
            config_warning: status.config_warning.clone(),
            badges: status.badges.clone(),
            detail: status.detail.clone(),
            available_backends: status.available_backends.clone(),
            lookup_config: status.lookup_config.clone(),
        }
    }
}

pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
