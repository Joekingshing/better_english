use crate::config::state::UiState;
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
