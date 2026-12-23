pub mod diff;
pub mod lookup;
pub mod parser;
pub mod prompt;
pub mod protection;

use crate::engine::diff::compute_rewrite_segments;
use crate::engine::parser::{
    CoachStreamEvent, FinalParseError, IncrementalCoachParser, ParsedCoachResponse,
};
use crate::engine::prompt::{
    build_prompt_coaching_user_message, build_prompt_coaching_user_message_with_repair_hint,
    estimate_prompt_coaching_max_tokens, prompt_coaching_schema, SYSTEM_PROMPT_V1,
};
use crate::engine::protection::{
    check_tier2_placeholders, is_tier1_short_circuit, mask_tier2, replace_placeholders_for_preview,
    restore_tier2_blocks, verify_tier3_tokens,
};
use crate::provider::{CoachProvider, CoachTask, CompletionRequest, ProviderError};
use crate::ws::protocol::{CoachStatus, RequestLane, ServerFrame, TimingMs};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const PROMPT_COACHING_TEMPERATURE: f32 = 0.2;
const MAX_SILENT_RETRIES: usize = 1;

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

    pub fn is_circuit_breaker_open(&self) -> bool {
        self.provider
            .as_ref()
            .is_some_and(|p| p.is_circuit_breaker_open())
    }

    /// Runs Prompt Coaching for `draft`, streaming typed `coach.*` frames onto `event_tx`.
    /// Leaves clean seams for Ticket #18 (Tier-1/2/3 masking & verification) and Ticket #22 (LRU cache).
    pub async fn coach_prompt(
        &self,
        request_id: u64,
        draft: &str,
        bypass_cache: bool,
        event_tx: mpsc::Sender<ServerFrame>,
        cancel: CancellationToken,
    ) {
        if is_tier1_short_circuit(draft) {
            let final_rewrite = if draft.trim().is_empty() {
                String::new()
            } else {
                draft.to_string()
            };
            let _ = event_tx
                .send(ServerFrame::CoachStatus {
                    request_id,
                    status: CoachStatus::Passthrough,
                })
                .await;
            let _ = event_tx
                .send(ServerFrame::CoachDone {
                    request_id,
                    status: CoachStatus::Passthrough,
                    preview_rewrite: String::new(),
                    final_rewrite,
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

        if bypass_cache {
            provider.reset_circuit_breaker();
        }

        let started = Instant::now();
        let mask_result = mask_tier2(draft);

        let mut retries_used: usize = 0;
        let mut repair_hint: Option<String> = None;
        let mut emitted_any_stream_frame = false;
        let mut fallback_parsed: Option<ParsedCoachResponse> = None;
        let mut first_ttft_ms: Option<u64> = None;

        let last_error: Option<ProviderError> = loop {
            if cancel.is_cancelled() {
                return;
            }

            let user_prompt = match repair_hint.as_deref() {
                Some(hint) => build_prompt_coaching_user_message_with_repair_hint(
                    &mask_result.masked_draft,
                    hint,
                ),
                None => build_prompt_coaching_user_message(&mask_result.masked_draft),
            };

            let req = CompletionRequest {
                task: CoachTask::PromptCoaching,
                system_prompt: SYSTEM_PROMPT_V1.to_string(),
                user_prompt,
                temperature: PROMPT_COACHING_TEMPERATURE,
                max_tokens: estimate_prompt_coaching_max_tokens(&mask_result.masked_draft),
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

            let mut parser = IncrementalCoachParser::with_blocks(mask_result.blocks.clone());
            let suppress_stream_events = emitted_any_stream_frame;

            while let Some(chunk) = chunk_rx.recv().await {
                if cancel.is_cancelled() {
                    provider_task.abort();
                    return;
                }
                if first_ttft_ms.is_none() && !chunk.trim().is_empty() {
                    first_ttft_ms = Some(started.elapsed().as_millis() as u64);
                }
                let events = parser.push_chunk(&chunk);
                if suppress_stream_events {
                    continue;
                }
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
                    emitted_any_stream_frame = true;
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
                if let Some(prev_parsed) = fallback_parsed.take() {
                    emit_coach_done(
                        &event_tx,
                        request_id,
                        prev_parsed,
                        &mask_result,
                        started,
                        first_ttft_ms,
                    )
                    .await;
                    return;
                }
                break Some(err);
            }

            match parser.finish() {
                Ok(parsed) => {
                    if parsed.status == CoachStatus::Rewrite && retries_used < MAX_SILENT_RETRIES {
                        if let Some(hint) =
                            check_tier2_placeholders(&parsed.rewrite, &mask_result.blocks)
                        {
                            retries_used += 1;
                            fallback_parsed = Some(parsed);
                            repair_hint = Some(hint);
                            continue;
                        }
                    }

                    emit_coach_done(
                        &event_tx,
                        request_id,
                        parsed,
                        &mask_result,
                        started,
                        first_ttft_ms,
                    )
                    .await;
                    return;
                }
                Err(FinalParseError::BlankWhitespace) => {
                    if let Some(prev_parsed) = fallback_parsed.take() {
                        emit_coach_done(
                            &event_tx,
                            request_id,
                            prev_parsed,
                            &mask_result,
                            started,
                            first_ttft_ms,
                        )
                        .await;
                        return;
                    }
                    if provider.supports_blank_json_retry() && retries_used < MAX_SILENT_RETRIES {
                        retries_used += 1;
                        continue;
                    }
                    break Some(ProviderError::transient(
                        "Coach Backend returned blank whitespace instead of JSON",
                        "Retry or use Send Raw.",
                        true,
                    ));
                }
                Err(FinalParseError::MalformedJson(detail)) => {
                    if let Some(prev_parsed) = fallback_parsed.take() {
                        emit_coach_done(
                            &event_tx,
                            request_id,
                            prev_parsed,
                            &mask_result,
                            started,
                            first_ttft_ms,
                        )
                        .await;
                        return;
                    }
                    if provider.supports_blank_json_retry() && retries_used < MAX_SILENT_RETRIES {
                        retries_used += 1;
                        continue;
                    }
                    break Some(ProviderError::transient(
                        format!("Coach Backend returned invalid JSON: {detail}"),
                        "Retry or use Send Raw.",
                        true,
                    ));
                }
            }
        };

        if !cancel.is_cancelled() {
            if let Some(err) = last_error {
                let _ = event_tx.send(error_frame(request_id, err)).await;
            }
        }
    }
}

async fn emit_coach_done(
    event_tx: &mpsc::Sender<ServerFrame>,
    request_id: u64,
    parsed: ParsedCoachResponse,
    mask_result: &crate::engine::protection::Tier2MaskResult,
    started: Instant,
    first_ttft_ms: Option<u64>,
) {
    let total_ms = started.elapsed().as_millis() as u64;
    let ttft = first_ttft_ms.unwrap_or(total_ms);

    let (preview_rewrite, final_rewrite, rewrite_segments, chips, notes, token_warnings) =
        if parsed.status == CoachStatus::Natural {
            (
                String::new(),
                String::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
        } else {
            let restored = restore_tier2_blocks(&parsed.rewrite, &mask_result.blocks);
            let mut warnings = restored.warnings;
            warnings.extend(verify_tier3_tokens(
                &mask_result.masked_draft,
                &restored.final_rewrite,
            ));
            let preview_original = replace_placeholders_for_preview(
                &mask_result.masked_draft,
                &mask_result.blocks,
            );
            let segments = compute_rewrite_segments(&preview_original, &restored.preview_rewrite);
            let notes = parsed
                .notes
                .into_iter()
                .filter(|n| !n.trim().is_empty())
                .collect();
            (
                restored.preview_rewrite,
                restored.final_rewrite,
                segments,
                parsed.chips,
                notes,
                warnings,
            )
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
            token_warnings,
            cached: false,
            timing_ms: TimingMs {
                ttft,
                total: total_ms,
            },
        })
        .await;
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
