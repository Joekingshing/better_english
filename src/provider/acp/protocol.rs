use crate::assets::DAEMON_VERSION;
use crate::config::coach_config::AntigravityAuthMode;
use crate::provider::ProviderError;
use serde_json::{json, Value};

pub const DEFAULT_QUOTA_COOLDOWN_MS: u64 = 5 * 60 * 1000;
pub const ACP_AUTH_ERROR_CODE: i64 = -32000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpSessionUpdate {
    MessageChunk(String),
    ToolCallViolation(String),
    Other,
}

pub fn build_initialize_request(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {
                "name": "herdr-coach",
                "version": DAEMON_VERSION,
            }
        }
    })
}

pub fn build_authenticate_request(id: u64, method_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "authenticate",
        "params": {
            "methodId": method_id,
        }
    })
}

pub fn build_session_new_request(id: u64, acp_cwd: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/new",
        "params": {
            "cwd": acp_cwd,
            "mcpServers": [],
        }
    })
}

pub fn build_set_config_option_request(
    id: u64,
    session_id: &str,
    config_id: &str,
    value: &str,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/set_config_option",
        "params": {
            "sessionId": session_id,
            "configId": config_id,
            "value": value,
        }
    })
}

pub fn build_session_prompt_request(id: u64, session_id: &str, user_prompt: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [
                {
                    "type": "text",
                    "text": user_prompt,
                }
            ]
        }
    })
}

pub fn build_session_cancel_notification(session_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {
            "sessionId": session_id,
        }
    })
}

pub fn build_session_close_request(id: u64, session_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/close",
        "params": {
            "sessionId": session_id,
        }
    })
}

pub fn build_permission_reject_response(id: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "outcome": {
                "outcome": "cancelled"
            }
        }
    })
}

pub fn build_method_not_found_response(id: &Value, reason: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32601,
            "message": reason,
        }
    })
}

pub fn parse_rpc_error(err: &Value) -> RpcError {
    let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| err.to_string());
    let data = err.get("data").cloned();
    RpcError {
        code,
        message,
        data,
    }
}

pub fn parse_session_update(params: &Value) -> Option<(String, AcpSessionUpdate)> {
    let session_id = params.get("sessionId")?.as_str()?.to_string();
    let update = params.get("update")?;
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");

    let parsed = match kind {
        "agent_message_chunk" => {
            let text = extract_chunk_text(update.get("content"));
            if text.is_empty() {
                AcpSessionUpdate::Other
            } else {
                AcpSessionUpdate::MessageChunk(text)
            }
        }
        "tool_call" | "tool_call_update" => {
            let title = update
                .get("title")
                .or_else(|| update.get("name"))
                .or_else(|| update.get("toolCallId"))
                .and_then(Value::as_str)
                .unwrap_or(kind);
            AcpSessionUpdate::ToolCallViolation(format!("{kind}: {title}"))
        }
        _ => AcpSessionUpdate::Other,
    };

    Some((session_id, parsed))
}

fn extract_chunk_text(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    if let Some(s) = content.get("text").and_then(Value::as_str) {
        return s.to_string();
    }
    if let Some(arr) = content.as_array() {
        let mut out = String::new();
        for item in arr {
            if let Some(t) = item.get("text").and_then(Value::as_str) {
                out.push_str(t);
            } else if let Some(t) = item.as_str() {
                out.push_str(t);
            }
        }
        return out;
    }
    String::new()
}

pub fn map_acp_rpc_error(err: &RpcError, auth: AntigravityAuthMode) -> ProviderError {
    let data_text = err
        .data
        .as_ref()
        .map(Value::to_string)
        .unwrap_or_default();
    let combined_upper = format!("{} {}", err.message, data_text).to_ascii_uppercase();

    if combined_upper.contains("RESOURCE_EXHAUSTED")
        || combined_upper.contains("QUOTA EXCEEDED")
        || combined_upper.contains("RATE_LIMIT")
        || combined_upper.contains("RATE LIMIT")
        || err.code == 429
    {
        return ProviderError::quota_limited(
            format!("Antigravity quota or rate limit reached: {}", err.message),
            "Wait briefly, retry, or switch Coach Backend (`herdr-coach use <name>`).",
            Some(DEFAULT_QUOTA_COOLDOWN_MS),
        );
    }

    if err.code == ACP_AUTH_ERROR_CODE
        || combined_upper.contains("UNAUTHENTICATED")
        || combined_upper.contains("AUTHENTICATION REQUIRED")
    {
        let hint = match auth {
            AntigravityAuthMode::AgyLogin => {
                "Run `agy login` in your terminal to sign in, then retry (or switch Coach Backend)."
            }
            AntigravityAuthMode::GeminiApiKey => {
                "Verify GEMINI_API_KEY (or run `agy login` / set auth = \"agy-login\"), then retry."
            }
        };
        return ProviderError::auth_failed(
            format!("Antigravity ACP authentication failed ({}): {}", err.code, err.message),
            hint,
        );
    }

    ProviderError::transient(
        format!("Antigravity ACP error ({}): {}", err.code, err.message),
        "Retry or use Send Raw.",
        true,
    )
}
