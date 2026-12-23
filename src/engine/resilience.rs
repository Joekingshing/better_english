use crate::provider::{ErrorClass, ProviderError};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

pub const MAX_SILENT_RETRIES: usize = 1;
pub const RETRY_BACKOFF_MIN_MS: u64 = 300;
pub const RETRY_BACKOFF_MAX_MS: u64 = 500;
pub const DEFAULT_RATE_LIMIT_COOLDOWN_MS: u64 = 5 * 60 * 1000;

/// Enforces the bounded silent-retry cap (max 1 retry) and shared end-to-end `total_ms`
/// deadline across all attempts of a single Prompt Coaching or Selection Lookup request,
/// shared via `Arc<RetryBudget>` between `CoachEngine` and `CoachProvider` adapters.
#[derive(Debug)]
pub struct RetryBudget {
    started: Instant,
    total_deadline: Instant,
    retries_used: AtomicUsize,
    max_retries: usize,
}

impl RetryBudget {
    pub fn new(total_ms: u64) -> Self {
        let started = Instant::now();
        let total_deadline = started + Duration::from_millis(total_ms.max(1));
        Self {
            started,
            total_deadline,
            retries_used: AtomicUsize::new(0),
            max_retries: MAX_SILENT_RETRIES,
        }
    }

    pub fn started(&self) -> Instant {
        self.started
    }

    pub fn total_deadline(&self) -> Instant {
        self.total_deadline
    }

    pub fn remaining_total(&self) -> Duration {
        self.total_deadline.saturating_duration_since(Instant::now())
    }

    pub fn retries_used(&self) -> usize {
        self.retries_used.load(Ordering::SeqCst)
    }

    pub fn can_retry(&self) -> bool {
        self.retries_used.load(Ordering::SeqCst) < self.max_retries
            && !self.remaining_total().is_zero()
    }

    pub fn consume_retry(&self) -> bool {
        if self.remaining_total().is_zero() {
            return false;
        }
        let mut cur = self.retries_used.load(Ordering::SeqCst);
        while cur < self.max_retries {
            match self.retries_used.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(next) => cur = next,
            }
        }
        false
    }

    /// Computes a jittered backoff strictly within `300..=500 ms` for pre-first-token
    /// transient network / `5xx` retries. Returns `None` if sleeping would exceed the
    /// remaining `total_ms` budget.
    pub fn next_transient_backoff(&self) -> Option<Duration> {
        let backoff = jittered_transient_backoff();
        if backoff >= self.remaining_total() {
            None
        } else {
            Some(backoff)
        }
    }
}

fn jittered_transient_backoff() -> Duration {
    let span = RETRY_BACKOFF_MAX_MS - RETRY_BACKOFF_MIN_MS + 1;
    let mut bytes = [0u8; 2];
    let offset = if getrandom::getrandom(&mut bytes).is_ok() {
        u64::from(u16::from_le_bytes(bytes)) % span
    } else {
        span / 2
    };
    Duration::from_millis(RETRY_BACKOFF_MIN_MS + offset)
}

/// Returns `true` ONLY when a provider failure is eligible for the single bounded
/// silent retry: pre-first-token transient network or HTTP `5xx` errors.
///
/// Explicitly returns `false` for:
/// - Auth errors (`-32000`, `401`/`403`)
/// - Quota / rate limits (`429`, `RESOURCE_EXHAUSTED`)
/// - Invalid model / setup errors (`404`, missing binary/key)
/// - Timeouts (`warmup_ms`, `ttft_ms`, `chunk_idle_ms`, `total_ms`)
/// - Loopback `127.0.0.1` connection refused ("local server not running")
/// - Circuit breaker open
/// - Any mid-stream error after the first token has arrived
pub fn should_auto_retry_provider_error(err: &ProviderError, saw_first_token: bool) -> bool {
    !err.cancelled
        && !saw_first_token
        && err.class == ErrorClass::TransientOrProcessError
        && err.auto_retry_transient
}

/// Sleeps for `backoff` unless `cancel` fires first. Returns `true` if the backoff
/// completed normally, or `false` if cancelled.
pub async fn sleep_backoff_cancellable(backoff: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(backoff) => true,
    }
}

/// Formats a concise 1-line fix detail for the collapsed rail status dot.
pub fn format_rail_fix_detail(message: &str, hint: &str) -> String {
    let clean_hint = hint.trim();
    let clean_msg = message.trim();
    if !clean_hint.is_empty() {
        clean_hint.lines().next().unwrap_or(clean_hint).trim().to_string()
    } else {
        clean_msg.lines().next().unwrap_or(clean_msg).trim().to_string()
    }
}

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
