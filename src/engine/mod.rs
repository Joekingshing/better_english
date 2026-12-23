pub mod diff;
pub mod parser;
pub mod prompt;

use crate::engine::diff::compute_rewrite_segments;
use crate::engine::parser::{CoachStreamEvent, FinalParseError, IncrementalCoachParser};
use crate::engine::prompt::{
    build_prompt_coaching_user_message, estimate_prompt_coaching_max_tokens,
    prompt_coaching_schema, SYSTEM_PROMPT_V1,
};
use crate::provider::{CoachProvider, CoachTask, CompletionRequest, ProviderError};
use crate::ws::protocol::{CoachStatus, RequestLane, ServerFrame, TimingMs};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const PROMPT_COACHING_TEMPERATURE: f32 = 0.2;

pub struct CoachEngine {
    provider: Option<Arc<dyn CoachProvider>>,
    unconfigured_error: Option<ProviderError>,
}

impl CoachEngine {
    pub fn with_provider(provider: Arc<dyn CoachProvider>) -> Self {
        Self {
            provider: Some(provider),
            unconfigured_error: None,
        }
    }

    pub fn unconfigured(reason: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            provider: None,
            unconfigured_error: Some(ProviderError::setup_required(reason, hint)),
        }
    }

    pub async fn warm_up(&self) {
        if let Some(provider) = self.provider.as_ref() {
            provider.warm_up().await;
        }
    }

    pub async fn shutdown(&self) {
        if let Some(provider) = self.provider.as_ref() {
            provider.shutdown().await;
        }
    }

    /// Runs Prompt Coaching for `draft`, streaming typed `coach.*` frames onto `event_tx`.
    /// Leaves clean seams for Ticket #18 (Tier-1/2/3 masking & verification) and Ticket #22 (LRU cache).
    pub async fn coach_prompt(
        &self,
        request_id: u64,
        draft: &str,
        _bypass_cache: bool,
        event_tx: mpsc::Sender<ServerFrame>,
        cancel: CancellationToken,
    ) {
        let Some(provider) = self.provider.as_ref() else {
            let err = self.unconfigured_error.clone().unwrap_or_else(|| {
                ProviderError::setup_required(
                    "No Coach Backend configured",
                    "Configure an OpenAI-compatible backend in config.toml.",
                )
            });
            let _ = event_tx.send(error_frame(request_id, err)).await;
            return;
        };

        if draft.trim().is_empty() {
            let _ = event_tx
                .send(ServerFrame::CoachDone {
                    request_id,
                    status: CoachStatus::Passthrough,
                    preview_rewrite: String::new(),
                    final_rewrite: String::new(),
                    rewrite_segments: Vec::new(),
                    chips: Vec::new(),
                    notes: Vec::new(),
                    token_warnings: Vec::new(),
                    cached: false,
                    timing_ms: TimingMs { ttft: 0, total: 0 },
                })
                .await;
            return;
        }

        let started = Instant::now();
        let max_attempts: usize = if provider.supports_blank_json_retry() {
            2
        } else {
            1
        };

        let mut last_error: Option<ProviderError> = None;

        for attempt in 0..max_attempts {
            if cancel.is_cancelled() {
                return;
            }

            let req = CompletionRequest {
                task: CoachTask::PromptCoaching,
                system_prompt: SYSTEM_PROMPT_V1.to_string(),
                user_prompt: build_prompt_coaching_user_message(draft),
                temperature: PROMPT_COACHING_TEMPERATURE,
                max_tokens: estimate_prompt_coaching_max_tokens(draft),
                json_schema_name: "prompt_coaching_v1",
                json_schema: prompt_coaching_schema(),
            };

            let (chunk_tx, mut chunk_rx) = mpsc::channel::<String>(64);
            let provider_ref = Arc::clone(provider);
            let provider_cancel = cancel.child_token();
            let provider_task = tokio::spawn(async move {
                provider_ref
                    .stream_completion(req, chunk_tx, provider_cancel)
                    .await
            });

            let mut parser = IncrementalCoachParser::new();
            let mut ttft_ms: Option<u64> = None;

            while let Some(chunk) = chunk_rx.recv().await {
                if cancel.is_cancelled() {
                    provider_task.abort();
                    return;
                }
                if ttft_ms.is_none() && !chunk.trim().is_empty() {
                    ttft_ms = Some(started.elapsed().as_millis() as u64);
                }
                let events = parser.push_chunk(&chunk);
                for ev in events {
                    if cancel.is_cancelled() {
                        provider_task.abort();
                        return;
                    }
                    let frame = match ev {
                        CoachStreamEvent::Status(status) => {
                            ServerFrame::CoachStatus { request_id, status }
                        }
                        CoachStreamEvent::RewriteDelta(delta) => {
                            ServerFrame::CoachRewriteDelta { request_id, delta }
                        }
                        CoachStreamEvent::Chip(chip) => ServerFrame::CoachChip {
                            request_id,
                            zh: chip.zh,
                            en: chip.en,
                        },
                        CoachStreamEvent::Note(text) => {
                            ServerFrame::CoachNote { request_id, text }
                        }
                    };
                    if event_tx.send(frame).await.is_err() {
                        provider_task.abort();
                        return;
                    }
                }
            }

            let stream_result = match provider_task.await {
                Ok(res) => res,
                Err(join_err) => Err(ProviderError::transient(
                    format!("Coach Backend task failed: {join_err}"),
                    "Retry or use Send Raw.",
                    false,
                )),
            };

            if cancel.is_cancelled() {
                return;
            }

            if let Err(err) = stream_result {
                if err.cancelled {
                    return;
                }
                last_error = Some(err);
                break;
            }

            match parser.finish() {
                Ok(parsed) => {
                    let total_ms = started.elapsed().as_millis() as u64;
                    let ttft = ttft_ms.unwrap_or(total_ms);

                    let (preview_rewrite, final_rewrite, rewrite_segments, chips, notes) =
                        if parsed.status == CoachStatus::Natural {
                            (
                                String::new(),
                                String::new(),
                                Vec::new(),
                                Vec::new(),
                                Vec::new(),
                            )
                        } else {
                            let preview = parsed.rewrite.clone();
                            let segments = compute_rewrite_segments(draft, &preview);
                            let notes = parsed
                                .notes
                                .into_iter()
                                .filter(|n| !n.trim().is_empty())
                                .collect();
                            (preview, parsed.rewrite, segments, parsed.chips, notes)
                        };

                    let _ = event_tx
                        .send(ServerFrame::CoachDone {
                            request_id,
                            status: parsed.status,
                            preview_rewrite,
                            final_rewrite,
                            rewrite_segments,
                            chips,
                            notes,
                            token_warnings: Vec::new(),
                            cached: false,
                            timing_ms: TimingMs {
                                ttft,
                                total: total_ms,
                            },
                        })
                        .await;
                    return;
                }
                Err(FinalParseError::BlankWhitespace) => {
                    if attempt + 1 < max_attempts {
                        continue;
                    }
                    last_error = Some(ProviderError::transient(
                        "Coach Backend returned blank whitespace instead of JSON",
                        "Retry or use Send Raw.",
                        true,
                    ));
                    break;
                }
                Err(FinalParseError::MalformedJson(detail)) => {
                    if attempt + 1 < max_attempts {
                        continue;
                    }
                    last_error = Some(ProviderError::transient(
                        format!("Coach Backend returned invalid JSON: {detail}"),
                        "Retry or use Send Raw.",
                        true,
                    ));
                    break;
                }
            }
        }

        if !cancel.is_cancelled() {
            if let Some(err) = last_error {
                let _ = event_tx.send(error_frame(request_id, err)).await;
            }
        }
    }
}

fn error_frame(request_id: u64, err: ProviderError) -> ServerFrame {
    ServerFrame::RequestError {
        lane: RequestLane::Coach,
        request_id,
        error_class: err.class,
        message: err.message,
        hint: err.hint,
        retryable: err.retryable,
        cooldown_ms: err.cooldown_ms,
    }
}
