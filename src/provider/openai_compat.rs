use crate::config::coach_config::{
    is_loopback_base_url, OpenAiCompatConfig, StructuredOutputMode, TimeoutConfig,
};
use crate::config::secrets::resolve_backend_secret;
use crate::engine::resilience::DEFAULT_RATE_LIMIT_COOLDOWN_MS;
use crate::provider::{CoachProvider, CompletionRequest, ProviderError};
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use reqwest::{Client, StatusCode};
use serde_json::{Map, Value};
use std::error::Error as StdError;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub struct OpenAiCompatAdapter {
    config: OpenAiCompatConfig,
    coach_home: Option<PathBuf>,
    client: Client,
}

impl OpenAiCompatAdapter {
    pub fn new(config: OpenAiCompatConfig) -> Result<Self, ProviderError> {
        Self::build(config, None)
    }

    pub fn new_with_coach_home(
        config: OpenAiCompatConfig,
        coach_home: PathBuf,
    ) -> Result<Self, ProviderError> {
        Self::build(config, Some(coach_home))
    }

    fn build(
        config: OpenAiCompatConfig,
        coach_home: Option<PathBuf>,
    ) -> Result<Self, ProviderError> {
        let mut builder = Client::builder()
            .pool_idle_timeout(Duration::from_secs(90))
            .http2_keep_alive_interval(Duration::from_secs(30))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true);

        if is_loopback_base_url(&config.base_url) {
            builder = builder.no_proxy();
        }

        let client = builder.build().map_err(|err| {
            ProviderError::transient(
                format!("Failed to initialize HTTP client: {err}"),
                "Restart Companion Daemon or check TLS configuration.",
                false,
            )
        })?;

        Ok(Self {
            config,
            coach_home,
            client,
        })
    }

    fn resolve_api_key(&self) -> Result<Option<String>, ProviderError> {
        match resolve_backend_secret(
            self.coach_home.as_deref(),
            &self.config.name,
            self.config.api_key_env.as_deref(),
        ) {
            Ok(Some(secret)) => Ok(Some(secret.value)),
            Ok(None) => {
                if let Some(env_name) = self.config.api_key_env.as_deref() {
                    Err(ProviderError::setup_required(
                        format!(
                            "Missing API key for `{}` (environment variable `{env_name}` or secrets.toml)",
                            self.config.name
                        ),
                        format!(
                            "Export {env_name} or run `herdr-coach auth set {} --stdin`.",
                            self.config.name
                        ),
                    ))
                } else {
                    Ok(None)
                }
            }
            Err(err) => Err(ProviderError::setup_required(
                format!(
                    "Failed to load credentials for `{}` from secrets.toml: {err}",
                    self.config.name
                ),
                format!(
                    "Run `herdr-coach auth status` or re-save with `herdr-coach auth set {} --stdin`.",
                    self.config.name
                ),
            )),
        }
    }

    fn completions_url(&self) -> String {
        format!("{}/chat/completions", self.config.base_url.trim_end_matches('/'))
    }

    fn build_request_body(&self, req: &CompletionRequest) -> Value {
        let mut body = Map::new();
        body.insert("model".to_string(), Value::String(self.config.model.clone()));
        body.insert("stream".to_string(), Value::Bool(true));
        body.insert(
            "temperature".to_string(),
            serde_json::json!(req.temperature),
        );
        body.insert(
            "max_tokens".to_string(),
            Value::Number(serde_json::Number::from(req.max_tokens)),
        );
        body.insert(
            "messages".to_string(),
            serde_json::json!([
                { "role": "system", "content": req.system_prompt },
                { "role": "user", "content": req.user_prompt },
            ]),
        );

        match self.config.structured_output_mode {
            StructuredOutputMode::JsonSchema => {
                body.insert(
                    "response_format".to_string(),
                    serde_json::json!({
                        "type": "json_schema",
                        "json_schema": {
                            "name": req.json_schema_name,
                            "strict": true,
                            "schema": req.json_schema,
                        }
                    }),
                );
            }
            StructuredOutputMode::JsonObject => {
                body.insert(
                    "response_format".to_string(),
                    serde_json::json!({ "type": "json_object" }),
                );
            }
            StructuredOutputMode::PromptOnly => {}
        }

        // Merge vendor extra_body keys without introducing `tools`.
        for (k, v) in &self.config.extra_body {
            if k != "tools" {
                body.insert(k.clone(), v.clone());
            }
        }

        Value::Object(body)
    }

    fn map_http_error(
        &self,
        status: StatusCode,
        retry_after_ms: Option<u64>,
        body_snippet: &str,
    ) -> ProviderError {
        let snippet = body_snippet.trim();
        let detail = if snippet.is_empty() {
            format!("HTTP {}", status.as_u16())
        } else {
            format!("HTTP {}: {}", status.as_u16(), truncate_chars(snippet, 160))
        };

        match status.as_u16() {
            401 | 403 => ProviderError::auth_failed(
                format!("Authentication failed for `{}` ({detail})", self.config.name),
                match self.config.api_key_env.as_deref() {
                    Some(env) => format!("Check {env} and verify your account credentials."),
                    None => "Check Coach Backend authentication settings.".to_string(),
                },
            ),
            404 => ProviderError::setup_required(
                format!(
                    "Model or endpoint not found for `{}` (`{}`): {detail}",
                    self.config.name, self.config.model
                ),
                format!(
                    "Verify model `{}` and base_url in config.toml.",
                    self.config.model
                ),
            ),
            429 => ProviderError::quota_limited(
                format!("Rate limit or quota exceeded for `{}` ({detail})", self.config.name),
                "Wait briefly, retry, or switch Coach Backend.",
                Some(retry_after_ms.unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN_MS)),
            ),
            500..=599 => ProviderError::transient_auto_retryable(
                format!("Upstream server error from `{}` ({detail})", self.config.name),
                "Retry or use Send Raw.",
            ),
            _ => ProviderError::transient(
                format!("Coach Backend request failed ({detail})"),
                "Check config.toml or use Send Raw.",
                false,
            ),
        }
    }

    fn map_transport_error(&self, err: &reqwest::Error) -> ProviderError {
        if (err.is_connect() || has_connection_refused(err))
            && is_loopback_base_url(&self.config.base_url)
        {
            return ProviderError::transient(
                format!(
                    "Local server not running for `{}` ({})",
                    self.config.name, self.config.base_url
                ),
                format!("Start `{}` locally or switch Coach Backend.", self.config.name),
                false,
            );
        }
        if err.is_timeout() {
            return ProviderError::transient(
                format!("Coach Backend `{}` timed out", self.config.name),
                "Retry or use Send Raw.",
                false,
            );
        }
        ProviderError::transient_auto_retryable(
            format!("Network error talking to `{}`: {err}", self.config.name),
            "Check connectivity, retry, or use Send Raw.",
        )
    }
}

fn has_connection_refused(err: &reqwest::Error) -> bool {
    let mut source: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(cur) = source {
        if let Some(io_err) = cur.downcast_ref::<std::io::Error>() {
            if io_err.kind() == ErrorKind::ConnectionRefused {
                return true;
            }
        }
        source = cur.source();
    }
    false
}

fn parse_retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let val = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    val.parse::<u64>()
        .ok()
        .filter(|&secs| secs > 0)
        .map(|secs| secs.saturating_mul(1000))
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn extract_sse_content_delta(data: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(data).ok()?;
    let content = parsed
        .get("choices")?
        .as_array()?
        .first()?
        .get("delta")?
        .get("content")?
        .as_str()?;
    if content.is_empty() {
        None
    } else {
        Some(content.to_string())
    }
}

#[async_trait]
impl CoachProvider for OpenAiCompatAdapter {
    fn backend_name(&self) -> &str {
        &self.config.name
    }

    fn model_name(&self) -> &str {
        &self.config.model
    }

    fn timeouts(&self) -> TimeoutConfig {
        self.config.timeouts.clone()
    }

    fn supports_blank_json_retry(&self) -> bool {
        self.config.blank_whitespace_retry
    }

    async fn stream_completion(
        &self,
        req: CompletionRequest,
        chunk_tx: mpsc::Sender<String>,
        cancel: CancellationToken,
    ) -> Result<(), ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::cancelled());
        }

        let api_key = self.resolve_api_key()?;
        let body = self.build_request_body(&req);
        let url = self.completions_url();

        let attempt_started = Instant::now();
        let total_budget = Duration::from_millis(self.config.timeouts.total_ms);
        let ttft_budget = Duration::from_millis(self.config.timeouts.ttft_ms);
        let chunk_idle_budget = Duration::from_millis(self.config.timeouts.chunk_idle_ms);
        let total_deadline = req.total_deadline.unwrap_or(attempt_started + total_budget);
        let ttft_deadline = (attempt_started + ttft_budget).min(total_deadline);

        let mut request_builder = self
            .client
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .json(&body);

        if let Some(key) = api_key {
            request_builder = request_builder.header(AUTHORIZATION, format!("Bearer {key}"));
        }

        let send_wait = ttft_deadline.saturating_duration_since(Instant::now());
        if send_wait.is_zero() {
            return Err(ProviderError::transient(
                format!("Coach Backend `{}` timed out before sending request", self.config.name),
                "Retry or use Send Raw.",
                false,
            ));
        }
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProviderError::cancelled()),
            res = tokio::time::timeout(send_wait, request_builder.send()) => {
                match res {
                    Ok(Ok(resp)) => resp,
                    Ok(Err(err)) => return Err(self.map_transport_error(&err)),
                    Err(_) => {
                        return Err(ProviderError::transient(
                            format!("Timed out waiting for `{}` first token", self.config.name),
                            "Retry or use Send Raw.",
                            false,
                        ));
                    }
                }
            }
        };

        let status = response.status();
        if !status.is_success() {
            let retry_after = parse_retry_after_ms(response.headers());
            let body_text = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::cancelled()),
                text = tokio::time::timeout(Duration::from_secs(2), response.text()) => {
                    text.ok().and_then(|r| r.ok()).unwrap_or_default()
                }
            };
            return Err(self.map_http_error(status, retry_after, &body_text));
        }

        let mut stream = response.bytes_stream();
        let mut line_buf: Vec<u8> = Vec::with_capacity(4096);
        let mut saw_first_content = false;

        loop {
            let now = Instant::now();
            let remaining_total = total_deadline.saturating_duration_since(now);
            if remaining_total.is_zero() {
                return Err(ProviderError::transient(
                    format!("Coach Backend `{}` exceeded total timeout", self.config.name),
                    "Retry or use Send Raw.",
                    false,
                ));
            }
            let step_timeout = if saw_first_content {
                chunk_idle_budget.min(remaining_total)
            } else {
                let remaining_ttft = ttft_deadline.saturating_duration_since(now);
                if remaining_ttft.is_zero() {
                    return Err(ProviderError::transient(
                        format!("Timed out waiting for `{}` first token", self.config.name),
                        "Retry or use Send Raw.",
                        false,
                    ));
                }
                remaining_ttft.min(remaining_total)
            };

            let next_item = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::cancelled()),
                item = tokio::time::timeout(step_timeout, stream.next()) => {
                    match item {
                        Ok(Some(Ok(bytes))) => Some(bytes),
                        Ok(Some(Err(err))) => return Err(self.map_transport_error(&err)),
                        Ok(None) => None,
                        Err(_) => {
                            let msg = if saw_first_content {
                                format!("Stream stalled from `{}` between chunks", self.config.name)
                            } else {
                                format!("Timed out waiting for `{}` first token", self.config.name)
                            };
                            return Err(ProviderError::transient(
                                msg,
                                "Retry or use Send Raw.",
                                false,
                            ));
                        }
                    }
                }
            };

            let Some(bytes) = next_item else {
                // Flush any trailing line without newline at EOF.
                if !line_buf.is_empty() {
                    let line = String::from_utf8_lossy(&line_buf);
                    if let Some(delta) = parse_sse_line(&line) {
                        if !delta.is_empty() {
                            let _ = chunk_tx.send(delta).await;
                        }
                    }
                }
                break;
            };

            line_buf.extend_from_slice(&bytes);

            while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
                let raw_line: Vec<u8> = line_buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&raw_line);
                let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                if let Some(rest) = strip_sse_data_prefix(trimmed) {
                    if rest == "[DONE]" {
                        return Ok(());
                    }
                    if let Some(delta) = extract_sse_content_delta(rest) {
                        saw_first_content = true;
                        if chunk_tx.send(delta).await.is_err() {
                            return Err(ProviderError::cancelled());
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

fn strip_sse_data_prefix(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("data:")?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

fn parse_sse_line(line: &str) -> Option<String> {
    let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
    let rest = strip_sse_data_prefix(trimmed)?;
    if rest == "[DONE]" {
        return None;
    }
    extract_sse_content_delta(rest)
}
