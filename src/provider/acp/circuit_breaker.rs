use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_CRASHES: usize = 3;
pub const DEFAULT_CRASH_WINDOW: Duration = Duration::from_secs(60);

const RESTART_BACKOFFS_MS: &[u64] = &[100, 300, 1_000];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashOutcome {
    pub recent_crashes: usize,
    pub tripped: bool,
    pub restart_backoff: Option<Duration>,
}

/// Tracks unexpected `agy acp` subprocess exits within a sliding window and opens
/// the circuit breaker once `max_crashes` occur within `window`.
///
/// Once opened, the breaker remains open until explicitly reset via `reset()`
/// (manual retry, config reload, or `herdr-coach doctor`).
#[derive(Debug, Clone)]
pub struct CircuitBreaker {
    max_crashes: usize,
    window: Duration,
    crashes: VecDeque<Instant>,
    open: bool,
    last_reason: Option<String>,
}

impl Default for CircuitBreaker {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_CRASHES, DEFAULT_CRASH_WINDOW)
    }
}

impl CircuitBreaker {
    pub fn new(max_crashes: usize, window: Duration) -> Self {
        Self {
            max_crashes: max_crashes.max(1),
            window,
            crashes: VecDeque::new(),
            open: false,
            last_reason: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn last_reason(&self) -> Option<&str> {
        self.last_reason.as_deref()
    }

    pub fn recent_crash_count(&self, now: Instant) -> usize {
        self.crashes
            .iter()
            .filter(|&&ts| now.saturating_duration_since(ts) <= self.window)
            .count()
    }

    pub fn record_crash(&mut self, now: Instant, reason: impl Into<String>) -> CrashOutcome {
        while let Some(&oldest) = self.crashes.front() {
            if now.saturating_duration_since(oldest) > self.window {
                self.crashes.pop_front();
            } else {
                break;
            }
        }

        self.crashes.push_back(now);
        self.last_reason = Some(reason.into());
        let recent_crashes = self.crashes.len();

        if recent_crashes >= self.max_crashes {
            self.open = true;
            CrashOutcome {
                recent_crashes,
                tripped: true,
                restart_backoff: None,
            }
        } else {
            let idx = recent_crashes
                .saturating_sub(1)
                .min(RESTART_BACKOFFS_MS.len() - 1);
            CrashOutcome {
                recent_crashes,
                tripped: false,
                restart_backoff: Some(Duration::from_millis(RESTART_BACKOFFS_MS[idx])),
            }
        }
    }

    pub fn reset(&mut self) {
        self.crashes.clear();
        self.open = false;
        self.last_reason = None;
    }
}
