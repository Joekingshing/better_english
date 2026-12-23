pub mod circuit_breaker;
pub mod discovery;
pub mod protocol;

use crate::config::coach_config::{AntigravityAcpConfig, AntigravityAuthMode, TimeoutConfig};
use crate::config::secrets::resolve_backend_secret;
use crate::engine::prompt::SYSTEM_PROMPT_V1;
use crate::provider::acp::circuit_breaker::CircuitBreaker;
use crate::provider::acp::protocol::{
    build_authenticate_request, build_initialize_request, build_method_not_found_response,
    build_permission_reject_response, build_session_cancel_notification, build_session_close_request,
    build_session_new_request, build_session_prompt_request, build_set_config_option_request,
    map_acp_rpc_error, parse_rpc_error, parse_session_update, AcpSessionUpdate, RpcError,
    ACP_AUTH_ERROR_CODE,
};
use crate::provider::{CoachProvider, CompletionRequest, ProviderError};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;

const STDERR_RING_LIMIT: usize = 20;
const SESSION_CLOSE_WAIT_MS: u64 = 1_000;
const CONFIG_OPTION_TIMEOUT_MS: u64 = 8_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpHealth {
    Warming,
    Ready,
    Error(String),
}

#[derive(Debug)]
enum RpcFailure {
    Rpc(RpcError),
    ProcessExited(String),
    Timeout(String),
}

#[derive(Debug)]
enum SessionEvent {
    TextChunk(String),
    ToolCallViolation(String),
    ProcessExited(String),
}

enum AttemptError {
    Fatal(ProviderError),
    ProcessCrashed {
        reason: String,
        saw_first_chunk: bool,
    },
}

struct StandbySession {
    session_id: String,
    generation: u64,
}

struct AcpProcess {
    generation: u64,
    acp_cwd: String,
    stdin_tx: mpsc::UnboundedSender<String>,
    next_id: AtomicU64,
    pending_rpcs: Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcFailure>>>>,
    session_handlers: Mutex<HashMap<String, mpsc::UnboundedSender<SessionEvent>>>,
    exited: AtomicBool,
    intentional_shutdown: AtomicBool,
    exit_reason: Mutex<Option<String>>,
    child: AsyncMutex<Option<Child>>,
    advertises_gemini_api_key_auth: AtomicBool,
}

impl AcpProcess {
    fn is_exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }

    fn send_json(&self, msg: &Value) -> Result<(), String> {
        let line = serde_json::to_string(msg).expect("ACP JSON-RPC message always serializes");
        self.stdin_tx
            .send(line)
            .map_err(|_| self.current_exit_reason())
    }

    fn current_exit_reason(&self) -> String {
        self.exit_reason
            .lock()
            .expect("exit_reason lock poisoned")
            .clone()
            .unwrap_or_else(|| "agy acp stdin closed".to_string())
    }

    fn start_rpc(&self, method_builder: impl FnOnce(u64) -> Value) -> Result<(u64, oneshot::Receiver<Result<Value, RpcFailure>>), String> {
        if self.is_exited() {
            return Err(self.current_exit_reason());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self
                .pending_rpcs
                .lock()
                .expect("pending_rpcs lock poisoned");
            if self.is_exited() {
                return Err(self.current_exit_reason());
            }
            pending.insert(id, tx);
        }
        let msg = method_builder(id);
        if let Err(err) = self.send_json(&msg) {
            self.pending_rpcs
                .lock()
                .expect("pending_rpcs lock poisoned")
                .remove(&id);
            return Err(err);
        }
        Ok((id, rx))
    }

    async fn call_rpc(
        &self,
        method_name: &str,
        method_builder: impl FnOnce(u64) -> Value,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, RpcFailure> {
        let (id, rx) = self
            .start_rpc(method_builder)
            .map_err(RpcFailure::ProcessExited)?;

        let fut = async {
            match cancel {
                Some(tok) => {
                    tokio::select! {
                        biased;
                        _ = tok.cancelled() => Err(RpcFailure::Timeout("cancelled".to_string())),
                        res = tokio::time::timeout(timeout, rx) => {
                            match res {
                                Ok(Ok(inner)) => inner,
                                Ok(Err(_)) => Err(RpcFailure::ProcessExited(self.current_exit_reason())),
                                Err(_) => Err(RpcFailure::Timeout(format!("ACP `{method_name}` timed out"))),
                            }
                        }
                    }
                }
                None => match tokio::time::timeout(timeout, rx).await {
                    Ok(Ok(inner)) => inner,
                    Ok(Err(_)) => Err(RpcFailure::ProcessExited(self.current_exit_reason())),
                    Err(_) => Err(RpcFailure::Timeout(format!("ACP `{method_name}` timed out"))),
                },
            }
        };

        let result = fut.await;
        if result.is_err() {
            self.pending_rpcs
                .lock()
                .expect("pending_rpcs lock poisoned")
                .remove(&id);
        }
        result
    }

    fn register_session(&self, session_id: &str) -> mpsc::UnboundedReceiver<SessionEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.session_handlers
            .lock()
            .expect("session_handlers lock poisoned")
            .insert(session_id.to_string(), tx);
        rx
    }

    fn unregister_session(&self, session_id: &str) {
        self.session_handlers
            .lock()
            .expect("session_handlers lock poisoned")
            .remove(session_id);
    }

    fn send_cancel(&self, session_id: &str) {
        let _ = self.send_json(&build_session_cancel_notification(session_id));
    }

    async fn close_session_and_wait(&self, session_id: &str) {
        if self.is_exited() {
            return;
        }
        let _ = self
            .call_rpc(
                "session/close",
                |id| build_session_close_request(id, session_id),
                Duration::from_millis(SESSION_CLOSE_WAIT_MS),
                None,
            )
            .await;
    }

    fn send_close_fire_and_forget(&self, session_id: &str) {
        if self.is_exited() {
            return;
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let _ = self.send_json(&build_session_close_request(id, session_id));
    }

    async fn terminate(&self) {
        self.intentional_shutdown.store(true, Ordering::SeqCst);
        self.exited.store(true, Ordering::SeqCst);
        let mut child_guard = self.child.lock().await;
        if let Some(ref mut child) = *child_guard {
            let _ = child.kill().await;
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
        }
        *child_guard = None;
    }
}

struct AdapterState {
    next_generation: u64,
    last_recorded_crash_gen: u64,
    process: Option<Arc<AcpProcess>>,
    standby: Option<StandbySession>,
    refilling: bool,
    shutting_down: bool,
    circuit_breaker: CircuitBreaker,
    next_allowed_restart: Option<Instant>,
}

struct AdapterInner {
    config: AntigravityAcpConfig,
    startup_lock: AsyncMutex<()>,
    state: Mutex<AdapterState>,
    health_tx: watch::Sender<AcpHealth>,
}

impl AdapterInner {
    fn set_health(&self, health: AcpHealth) {
        let _ = self.health_tx.send(health);
    }

    fn record_unexpected_exit(&self, generation: u64, reason: String) {
        let mut st = self.state.lock().expect("adapter state lock poisoned");
        if st.shutting_down || generation <= st.last_recorded_crash_gen {
            return;
        }
        st.last_recorded_crash_gen = generation;

        if st
            .process
            .as_ref()
            .is_some_and(|p| p.generation == generation)
        {
            st.process = None;
        }
        if st
            .standby
            .as_ref()
            .is_some_and(|s| s.generation == generation)
        {
            st.standby = None;
        }
        st.refilling = false;

        let outcome = st.circuit_breaker.record_crash(Instant::now(), reason);
        if outcome.tripped {
            st.next_allowed_restart = None;
            drop(st);
            self.set_health(AcpHealth::Error(
                "Antigravity ACP circuit breaker open after 3 crashes in 60s".to_string(),
            ));
        } else {
            st.next_allowed_restart = outcome.restart_backoff.map(|b| Instant::now() + b);
        }
    }

    fn resolve_gemini_api_key(&self) -> Result<Option<String>, ProviderError> {
        match self.config.auth {
            AntigravityAuthMode::AgyLogin => Ok(None),
            AntigravityAuthMode::GeminiApiKey => {
                // Spec §6.2 credential precedence: GEMINI_API_KEY env > secrets.toml.
                match resolve_backend_secret(
                    Some(&self.config.coach_home),
                    "antigravity",
                    Some("GEMINI_API_KEY"),
                ) {
                    Ok(Some(secret)) => Ok(Some(secret.value)),
                    Ok(None) => Err(ProviderError::setup_required(
                        "Missing GEMINI_API_KEY for Antigravity ACP (`auth = \"gemini-api-key\"`)",
                        "Export GEMINI_API_KEY, run `herdr-coach auth set antigravity --stdin`, or switch auth to \"agy-login\".",
                    )),
                    Err(err) => Err(ProviderError::setup_required(
                        format!("Failed to read secrets.toml for Antigravity ACP: {err}"),
                        "Run `herdr-coach auth status` or export GEMINI_API_KEY.",
                    )),
                }
            }
        }
    }
}

/// Persistent stdio JSON-RPC adapter for unmodified `agy acp` enforcing 4-layer
/// zero-tool isolation, `gemini-helium` (`thought_level = "low"`) defaults,
/// 1 asynchronously refilled standby session, and a 3-in-60s crash circuit breaker.
pub struct AntigravityAcpAdapter {
    inner: Arc<AdapterInner>,
}

impl AntigravityAcpAdapter {
    /// Constructs the adapter lazily without spawning `agy acp`.
    pub fn new(config: AntigravityAcpConfig) -> Self {
        let (health_tx, _) = watch::channel(AcpHealth::Warming);
        Self {
            inner: Arc::new(AdapterInner {
                config,
                startup_lock: AsyncMutex::new(()),
                state: Mutex::new(AdapterState {
                    next_generation: 0,
                    last_recorded_crash_gen: 0,
                    process: None,
                    standby: None,
                    refilling: false,
                    shutting_down: false,
                    circuit_breaker: CircuitBreaker::default(),
                    next_allowed_restart: None,
                }),
                health_tx,
            }),
        }
    }

    /// Subscribes to background warm-up, ready, and circuit-breaker/auth health updates.
    pub fn subscribe_health(&self) -> watch::Receiver<AcpHealth> {
        self.inner.health_tx.subscribe()
    }

    /// Current health snapshot.
    pub fn current_health(&self) -> AcpHealth {
        self.inner.health_tx.borrow().clone()
    }

    /// Pre-warms the persistent `agy acp` subprocess and 1 standby session asynchronously.
    pub async fn warmup(&self) -> Result<(), ProviderError> {
        let deadline =
            Instant::now() + Duration::from_millis(self.inner.config.timeouts.warmup_ms);
        match self.ensure_ready(deadline, None).await {
            Ok(_) => Ok(()),
            Err(AttemptError::Fatal(err)) => {
                self.inner.set_health(AcpHealth::Error(err.message.clone()));
                Err(err)
            }
            Err(AttemptError::ProcessCrashed { reason, .. }) => {
                let err = if self.is_circuit_breaker_open() {
                    circuit_breaker_open_error()
                } else {
                    ProviderError::transient(
                        format!("Antigravity ACP exited during warm-up ({reason})"),
                        "Retry or run `herdr-coach doctor`.",
                        true,
                    )
                };
                self.inner.set_health(AcpHealth::Error(err.message.clone()));
                Err(err)
            }
        }
    }

    /// Resets the 3-in-60s crash circuit breaker (called on manual retry, config reload, or doctor).
    pub fn reset_circuit_breaker_now(&self) {
        let mut st = self.inner.state.lock().expect("adapter state lock poisoned");
        st.circuit_breaker.reset();
        st.next_allowed_restart = None;
    }

    /// Returns whether the 3-in-60s crash circuit breaker is currently open.
    pub fn circuit_breaker_open(&self) -> bool {
        self.inner
            .state
            .lock()
            .expect("adapter state lock poisoned")
            .circuit_breaker
            .is_open()
    }

    async fn ensure_ready(
        &self,
        deadline: Instant,
        cancel: Option<&CancellationToken>,
    ) -> Result<Arc<AcpProcess>, AttemptError> {
        // Fast path: live process already initialized.
        {
            let st = self.inner.state.lock().expect("adapter state lock poisoned");
            if st.circuit_breaker.is_open() {
                return Err(AttemptError::Fatal(circuit_breaker_open_error()));
            }
            if let Some(ref proc) = st.process {
                if !proc.is_exited() {
                    return Ok(Arc::clone(proc));
                }
            }
        }

        // Serialize cold spawn / restart, strictly bounded by `deadline` so early
        // requests awaiting background warm-up respect `ttft_ms` without killing warm-up.
        let lock_wait = deadline.saturating_duration_since(Instant::now());
        if lock_wait.is_zero() {
            return Err(AttemptError::Fatal(ProviderError::transient(
                "Timed out waiting for Antigravity ACP warm-up (TTFT exceeded)",
                "Wait a moment and retry, or use Send Raw.",
                true,
            )));
        }
        let _guard = match cancel {
            Some(tok) => tokio::select! {
                biased;
                _ = tok.cancelled() => return Err(AttemptError::Fatal(ProviderError::cancelled())),
                res = tokio::time::timeout(lock_wait, self.inner.startup_lock.lock()) => {
                    match res {
                        Ok(g) => g,
                        Err(_) => {
                            return Err(AttemptError::Fatal(ProviderError::transient(
                                "Timed out waiting for Antigravity ACP warm-up (TTFT exceeded)",
                                "Wait a moment and retry, or use Send Raw.",
                                true,
                            )));
                        }
                    }
                }
            },
            None => match tokio::time::timeout(lock_wait, self.inner.startup_lock.lock()).await {
                Ok(g) => g,
                Err(_) => {
                    return Err(AttemptError::Fatal(ProviderError::transient(
                        "Timed out waiting for Antigravity ACP warm-up",
                        "Wait a moment and retry, or use Send Raw.",
                        true,
                    )));
                }
            },
        };

        // Re-check after acquiring startup lock.
        let wait_until = {
            let st = self.inner.state.lock().expect("adapter state lock poisoned");
            if st.circuit_breaker.is_open() {
                return Err(AttemptError::Fatal(circuit_breaker_open_error()));
            }
            if let Some(ref proc) = st.process {
                if !proc.is_exited() {
                    return Ok(Arc::clone(proc));
                }
            }
            st.next_allowed_restart
        };

        if let Some(target_instant) = wait_until {
            let now = Instant::now();
            if target_instant > now {
                let remaining_budget = deadline.saturating_duration_since(now);
                let sleep_for = target_instant.saturating_duration_since(now);
                if sleep_for >= remaining_budget {
                    return Err(AttemptError::Fatal(ProviderError::transient(
                        "Antigravity ACP restart backoff exceeded request timeout",
                        "Retry or use Send Raw.",
                        true,
                    )));
                }
                match cancel {
                    Some(tok) => tokio::select! {
                        biased;
                        _ = tok.cancelled() => return Err(AttemptError::Fatal(ProviderError::cancelled())),
                        _ = tokio::time::sleep(sleep_for) => {}
                    },
                    None => tokio::time::sleep(sleep_for).await,
                }
            }
        }

        // Validate env auth policy before spawning subprocess.
        let gemini_api_key = self
            .inner
            .resolve_gemini_api_key()
            .map_err(AttemptError::Fatal)?;

        // Layer 1 & 3: materialize isolated acp-cwd/.agents/agents/herdr-coach.md
        let acp_cwd_path = ensure_acp_agent_file(&self.inner.config.coach_home).map_err(|err| {
            AttemptError::Fatal(ProviderError::transient(
                format!("Failed to prepare isolated ACP agent directory: {err}"),
                "Check permissions on ~/.config/herdr-coach/.",
                false,
            ))
        })?;
        let acp_cwd_str = canonical_acp_cwd_string(&acp_cwd_path);

        self.inner.set_health(AcpHealth::Warming);

        let generation = {
            let mut st = self.inner.state.lock().expect("adapter state lock poisoned");
            if st.circuit_breaker.is_open() {
                return Err(AttemptError::Fatal(circuit_breaker_open_error()));
            }
            st.next_generation += 1;
            st.next_generation
        };

        let proc = spawn_acp_process(
            Arc::clone(&self.inner),
            generation,
            &acp_cwd_path,
            acp_cwd_str,
            gemini_api_key.as_deref(),
        )
        .map_err(|err| {
            AttemptError::Fatal(ProviderError::setup_required(
                format!(
                    "Failed to spawn Antigravity CLI (`{}`): {err}",
                    self.inner.config.binary_path.display()
                ),
                "Verify Antigravity CLI (`agy`) installation or set [backends.antigravity].binary_path.",
            ))
        })?;

        let init_timeout = Duration::from_millis(self.inner.config.timeouts.warmup_ms)
            .min(deadline.saturating_duration_since(Instant::now()));
        if init_timeout.is_zero() {
            proc.terminate().await;
            return Err(AttemptError::Fatal(ProviderError::transient(
                "Timed out before Antigravity ACP initialize",
                "Retry or use Send Raw.",
                true,
            )));
        }

        // Layer 4: initialize with clientCapabilities: {}
        let init_res = proc
            .call_rpc(
                "initialize",
                build_initialize_request,
                init_timeout,
                cancel,
            )
            .await;

        let init_val = match init_res {
            Ok(v) => v,
            Err(RpcFailure::ProcessExited(reason)) => {
                return Err(AttemptError::ProcessCrashed {
                    reason,
                    saw_first_chunk: false,
                });
            }
            Err(RpcFailure::Rpc(rpc_err)) => {
                proc.terminate().await;
                let mapped = map_acp_rpc_error(&rpc_err, self.inner.config.auth);
                return Err(AttemptError::Fatal(mapped));
            }
            Err(RpcFailure::Timeout(_)) => {
                proc.terminate().await;
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return Err(AttemptError::Fatal(ProviderError::cancelled()));
                }
                return Err(AttemptError::Fatal(ProviderError::transient(
                    "Antigravity ACP initialize timed out",
                    "Retry or run `herdr-coach doctor`.",
                    true,
                )));
            }
        };

        let advertises_gemini = init_val
            .get("authMethods")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|m| m.get("id").and_then(Value::as_str) == Some("gemini-api-key"))
            });
        proc.advertises_gemini_api_key_auth
            .store(advertises_gemini, Ordering::SeqCst);

        // Publish live initialized process before creating initial standby session.
        {
            let mut st = self.inner.state.lock().expect("adapter state lock poisoned");
            st.process = Some(Arc::clone(&proc));
            st.standby = None;
            st.refilling = false;
            st.next_allowed_restart = None;
        }

        // Pre-warm 1 standby configured session (session/new + session/set_config_option).
        let standby_timeout = Duration::from_millis(self.inner.config.timeouts.warmup_ms)
            .min(deadline.saturating_duration_since(Instant::now()));
        match create_configured_session(
            &proc,
            &self.inner.config,
            standby_timeout,
            cancel,
        )
        .await
        {
            Ok(sid) => {
                let mut st = self.inner.state.lock().expect("adapter state lock poisoned");
                if st
                    .process
                    .as_ref()
                    .is_some_and(|p| p.generation == proc.generation)
                    && !proc.is_exited()
                {
                    st.standby = Some(StandbySession {
                        session_id: sid,
                        generation: proc.generation,
                    });
                }
                drop(st);
                self.inner.set_health(AcpHealth::Ready);
                Ok(proc)
            }
            Err(err) => Err(err),
        }
    }

    async fn acquire_session(
        &self,
        proc: &Arc<AcpProcess>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<String, AttemptError> {
        let (taken_sid, should_spawn_refill) = {
            let mut st = self.inner.state.lock().expect("adapter state lock poisoned");
            let taken = match st.standby.take() {
                Some(s) if s.generation == proc.generation && !proc.is_exited() => {
                    Some(s.session_id)
                }
                _ => None,
            };
            let spawn_refill =
                taken.is_some() && !st.refilling && !st.shutting_down && !proc.is_exited();
            if spawn_refill {
                st.refilling = true;
            }
            (taken, spawn_refill)
        };

        if should_spawn_refill {
            spawn_standby_refill(Arc::clone(&self.inner), Arc::clone(proc));
        }

        if let Some(sid) = taken_sid {
            return Ok(sid);
        }

        let timeout = Duration::from_millis(self.inner.config.timeouts.warmup_ms)
            .min(deadline.saturating_duration_since(Instant::now()));
        let sid = create_configured_session(proc, &self.inner.config, timeout, Some(cancel)).await?;

        let trigger_refill = {
            let mut st = self.inner.state.lock().expect("adapter state lock poisoned");
            if st.standby.is_none() && !st.refilling && !st.shutting_down && !proc.is_exited() {
                st.refilling = true;
                true
            } else {
                false
            }
        };
        if trigger_refill {
            spawn_standby_refill(Arc::clone(&self.inner), Arc::clone(proc));
        }

        Ok(sid)
    }

    async fn run_single_attempt(
        &self,
        req: &CompletionRequest,
        chunk_tx: &mpsc::Sender<String>,
        cancel: &CancellationToken,
        total_deadline: Instant,
    ) -> Result<(), AttemptError> {
        let attempt_started = Instant::now();
        let ttft_budget = Duration::from_millis(self.inner.config.timeouts.ttft_ms);
        let chunk_idle_budget = Duration::from_millis(self.inner.config.timeouts.chunk_idle_ms);
        let first_token_deadline = (attempt_started + ttft_budget).min(total_deadline);

        let proc = self.ensure_ready(first_token_deadline, Some(cancel)).await?;
        let sid = self
            .acquire_session(&proc, first_token_deadline, cancel)
            .await?;

        let mut session_rx = proc.register_session(&sid);
        let prompt_call = proc.start_rpc(|id| build_session_prompt_request(id, &sid, &req.user_prompt));
        let (prompt_rpc_id, mut prompt_rpc_rx) = match prompt_call {
            Ok(pair) => pair,
            Err(reason) => {
                proc.unregister_session(&sid);
                return Err(AttemptError::ProcessCrashed {
                    reason,
                    saw_first_chunk: false,
                });
            }
        };

        // RAII guard ensures `session/cancel`, `session/close`, and handler cleanup run
        // even if the caller drops or aborts the `stream_completion` future mid-turn.
        struct ActiveTurnGuard<'a> {
            proc: &'a AcpProcess,
            session_id: &'a str,
            prompt_rpc_id: u64,
            send_cancel_on_drop: bool,
            completed: bool,
        }
        impl Drop for ActiveTurnGuard<'_> {
            fn drop(&mut self) {
                if !self.completed {
                    if let Ok(mut pending) = self.proc.pending_rpcs.lock() {
                        pending.remove(&self.prompt_rpc_id);
                    }
                    if self.send_cancel_on_drop {
                        self.proc.send_cancel(self.session_id);
                    }
                    self.proc.unregister_session(self.session_id);
                    self.proc.send_close_fire_and_forget(self.session_id);
                }
            }
        }

        let mut turn_guard = ActiveTurnGuard {
            proc: &proc,
            session_id: &sid,
            prompt_rpc_id,
            send_cancel_on_drop: true,
            completed: false,
        };

        let mut saw_first_chunk = false;

        loop {
            let now = Instant::now();
            let remaining_total = total_deadline.saturating_duration_since(now);
            if remaining_total.is_zero() {
                return Err(AttemptError::Fatal(ProviderError::transient(
                    "Antigravity ACP exceeded total timeout",
                    "Retry or use Send Raw.",
                    true,
                )));
            }

            let step_timeout = if saw_first_chunk {
                chunk_idle_budget.min(remaining_total)
            } else {
                let remaining_ttft = first_token_deadline.saturating_duration_since(now);
                if remaining_ttft.is_zero() {
                    return Err(AttemptError::Fatal(ProviderError::transient(
                        "Antigravity ACP timed out waiting for first token",
                        "Retry or use Send Raw.",
                        true,
                    )));
                }
                remaining_ttft.min(remaining_total)
            };

            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(AttemptError::Fatal(ProviderError::cancelled()));
                }
                event = session_rx.recv() => {
                    match event {
                        Some(SessionEvent::TextChunk(text)) => {
                            saw_first_chunk = true;
                            if chunk_tx.send(text).await.is_err() {
                                return Err(AttemptError::Fatal(ProviderError::cancelled()));
                            }
                        }
                        Some(SessionEvent::ToolCallViolation(detail)) => {
                            // `session/cancel` was already dispatched immediately by the stdout reader task.
                            turn_guard.send_cancel_on_drop = false;
                            return Err(AttemptError::Fatal(ProviderError::transient(
                                format!("Antigravity ACP attempted tool call ({detail}); aborted by zero-tool isolation"),
                                "Verify acp-cwd/.agents/agents/herdr-coach.md or switch Coach Backend.",
                                false,
                            )));
                        }
                        Some(SessionEvent::ProcessExited(reason)) => {
                            turn_guard.send_cancel_on_drop = false;
                            return Err(AttemptError::ProcessCrashed {
                                reason,
                                saw_first_chunk,
                            });
                        }
                        None => {
                            turn_guard.send_cancel_on_drop = false;
                            return Err(AttemptError::ProcessCrashed {
                                reason: proc.current_exit_reason(),
                                saw_first_chunk,
                            });
                        }
                    }
                }
                rpc_res = &mut prompt_rpc_rx => {
                    // Drain any chunks or tool_call violations queued right before the RPC result.
                    while let Ok(ev) = session_rx.try_recv() {
                        match ev {
                            SessionEvent::TextChunk(text) => {
                                saw_first_chunk = true;
                                if chunk_tx.send(text).await.is_err() {
                                    return Err(AttemptError::Fatal(ProviderError::cancelled()));
                                }
                            }
                            SessionEvent::ToolCallViolation(detail) => {
                                turn_guard.send_cancel_on_drop = false;
                                return Err(AttemptError::Fatal(ProviderError::transient(
                                    format!("Antigravity ACP attempted tool call ({detail}); aborted by zero-tool isolation"),
                                    "Verify acp-cwd/.agents/agents/herdr-coach.md or switch Coach Backend.",
                                    false,
                                )));
                            }
                            SessionEvent::ProcessExited(_) => {}
                        }
                    }

                    turn_guard.completed = true;
                    proc.unregister_session(&sid);

                    match rpc_res {
                        Ok(Ok(result_val)) => {
                            proc.close_session_and_wait(&sid).await;
                            let stop_reason = result_val
                                .get("stopReason")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if cancel.is_cancelled() || stop_reason == "cancelled" {
                                return Err(AttemptError::Fatal(ProviderError::cancelled()));
                            }
                            self.inner.set_health(AcpHealth::Ready);
                            return Ok(());
                        }
                        Ok(Err(RpcFailure::Rpc(rpc_err))) => {
                            proc.close_session_and_wait(&sid).await;
                            let mapped = map_acp_rpc_error(&rpc_err, self.inner.config.auth);
                            if mapped.class == crate::provider::ErrorClass::AuthFailed {
                                self.inner.set_health(AcpHealth::Error(mapped.message.clone()));
                            }
                            return Err(AttemptError::Fatal(mapped));
                        }
                        Ok(Err(RpcFailure::ProcessExited(reason))) => {
                            return Err(AttemptError::ProcessCrashed {
                                reason,
                                saw_first_chunk,
                            });
                        }
                        Ok(Err(RpcFailure::Timeout(msg))) => {
                            proc.send_cancel(&sid);
                            proc.send_close_fire_and_forget(&sid);
                            return Err(AttemptError::Fatal(ProviderError::transient(
                                msg,
                                "Retry or use Send Raw.",
                                true,
                            )));
                        }
                        Err(_) => {
                            return Err(AttemptError::ProcessCrashed {
                                reason: proc.current_exit_reason(),
                                saw_first_chunk,
                            });
                        }
                    }
                }
                _ = tokio::time::sleep(step_timeout) => {
                    let msg = if saw_first_chunk {
                        "Antigravity ACP stream stalled between chunks"
                    } else {
                        "Antigravity ACP timed out waiting for first token"
                    };
                    return Err(AttemptError::Fatal(ProviderError::transient(
                        msg,
                        "Retry or use Send Raw.",
                        true,
                    )));
                }
            }
        }
    }
}

#[async_trait]
impl CoachProvider for AntigravityAcpAdapter {
    fn backend_name(&self) -> &str {
        &self.inner.config.name
    }

    fn model_name(&self) -> &str {
        &self.inner.config.model
    }

    fn timeouts(&self) -> TimeoutConfig {
        self.inner.config.timeouts.clone()
    }

    fn reset_circuit_breaker(&self) {
        self.reset_circuit_breaker_now();
    }

    fn is_circuit_breaker_open(&self) -> bool {
        self.circuit_breaker_open()
    }

    async fn warm_up(&self) {
        let _ = self.warmup().await;
    }

    async fn shutdown(&self) {
        let proc = {
            let mut st = self.inner.state.lock().expect("adapter state lock poisoned");
            st.shutting_down = true;
            st.standby = None;
            st.refilling = false;
            st.process.take()
        };
        if let Some(proc) = proc {
            proc.terminate().await;
        }
    }

    async fn stream_completion(
        &self,
        req: CompletionRequest,
        chunk_tx: mpsc::Sender<String>,
        cancel: CancellationToken,
    ) -> Result<(), ProviderError> {
        let started = Instant::now();
        let total_deadline = req
            .total_deadline
            .unwrap_or_else(|| started + Duration::from_millis(self.inner.config.timeouts.total_ms));
        let mut crash_retried = false;

        loop {
            if cancel.is_cancelled() {
                return Err(ProviderError::cancelled());
            }
            if self.circuit_breaker_open() {
                return Err(circuit_breaker_open_error());
            }
            if total_deadline.saturating_duration_since(Instant::now()).is_zero() {
                return Err(ProviderError::transient(
                    "Antigravity ACP exceeded total timeout",
                    "Retry or use Send Raw.",
                    true,
                ));
            }

            match self
                .run_single_attempt(&req, &chunk_tx, &cancel, total_deadline)
                .await
            {
                Ok(()) => return Ok(()),
                Err(AttemptError::Fatal(err)) => return Err(err),
                Err(AttemptError::ProcessCrashed {
                    reason,
                    saw_first_chunk,
                }) => {
                    if self.circuit_breaker_open() {
                        return Err(circuit_breaker_open_error());
                    }
                    // Bounded max 1 silent retry ONLY on pre-first-token subprocess crash.
                    if !saw_first_chunk && !crash_retried {
                        crash_retried = true;
                        continue;
                    }
                    return Err(ProviderError::transient(
                        format!("Antigravity ACP subprocess crashed ({reason})"),
                        "Retry or use Send Raw.",
                        true,
                    ));
                }
            }
        }
    }
}

impl Drop for AdapterInner {
    fn drop(&mut self) {
        if let Ok(mut st) = self.state.lock() {
            st.shutting_down = true;
            if let Some(proc) = st.process.take() {
                proc.intentional_shutdown.store(true, Ordering::SeqCst);
                proc.exited.store(true, Ordering::SeqCst);
                if let Ok(mut guard) = proc.child.try_lock() {
                    if let Some(ref mut child) = *guard {
                        let _ = child.start_kill();
                    }
                }
            }
        }
    }
}

fn circuit_breaker_open_error() -> ProviderError {
    ProviderError::transient(
        "Antigravity ACP circuit breaker open after 3 crashes in 60s",
        "Click Retry, run `herdr-coach doctor`, or switch Coach Backend (`herdr-coach use <name>`).",
        true,
    )
}

fn spawn_standby_refill(inner: Arc<AdapterInner>, proc: Arc<AcpProcess>) {
    tokio::spawn(async move {
        let timeout = Duration::from_millis(inner.config.timeouts.warmup_ms);
        let created = create_configured_session(&proc, &inner.config, timeout, None).await;
        match created {
            Ok(sid) => {
                let keep = {
                    let mut st = inner.state.lock().expect("adapter state lock poisoned");
                    st.refilling = false;
                    let still_current = !st.shutting_down
                        && !proc.is_exited()
                        && st
                            .process
                            .as_ref()
                            .is_some_and(|p| p.generation == proc.generation)
                        && st.standby.is_none();
                    if still_current {
                        st.standby = Some(StandbySession {
                            session_id: sid.clone(),
                            generation: proc.generation,
                        });
                        true
                    } else {
                        false
                    }
                };
                if !keep {
                    proc.send_close_fire_and_forget(&sid);
                }
            }
            Err(_) => {
                let mut st = inner.state.lock().expect("adapter state lock poisoned");
                st.refilling = false;
            }
        }
    });
}

async fn create_configured_session(
    proc: &Arc<AcpProcess>,
    config: &AntigravityAcpConfig,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Result<String, AttemptError> {
    if timeout.is_zero() {
        return Err(AttemptError::Fatal(ProviderError::transient(
            "Timed out before Antigravity ACP session/new",
            "Retry or use Send Raw.",
            true,
        )));
    }

    let mut res = proc
        .call_rpc(
            "session/new",
            |id| build_session_new_request(id, &proc.acp_cwd),
            timeout,
            cancel,
        )
        .await;

    // If `auth = "gemini-api-key"` is explicitly enabled and server advertised `gemini-api-key`,
    // authenticate once if `session/new` responded with -32000.
    if let Err(RpcFailure::Rpc(ref rpc_err)) = res {
        if rpc_err.code == ACP_AUTH_ERROR_CODE
            && config.auth == AntigravityAuthMode::GeminiApiKey
            && proc.advertises_gemini_api_key_auth.load(Ordering::SeqCst)
        {
            let auth_res = proc
                .call_rpc(
                    "authenticate",
                    |id| build_authenticate_request(id, "gemini-api-key"),
                    Duration::from_millis(CONFIG_OPTION_TIMEOUT_MS).min(timeout),
                    cancel,
                )
                .await;
            if auth_res.is_ok() {
                res = proc
                    .call_rpc(
                        "session/new",
                        |id| build_session_new_request(id, &proc.acp_cwd),
                        timeout,
                        cancel,
                    )
                    .await;
            }
        }
    }

    let val = match res {
        Ok(v) => v,
        Err(RpcFailure::ProcessExited(reason)) => {
            return Err(AttemptError::ProcessCrashed {
                reason,
                saw_first_chunk: false,
            });
        }
        Err(RpcFailure::Rpc(rpc_err)) => {
            return Err(AttemptError::Fatal(map_acp_rpc_error(&rpc_err, config.auth)));
        }
        Err(RpcFailure::Timeout(_)) => {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(AttemptError::Fatal(ProviderError::cancelled()));
            }
            return Err(AttemptError::Fatal(ProviderError::transient(
                "Antigravity ACP session/new timed out",
                "Retry or use Send Raw.",
                true,
            )));
        }
    };

    let Some(sid) = val
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
    else {
        return Err(AttemptError::Fatal(ProviderError::transient(
            "Antigravity ACP session/new response missing sessionId",
            "Check Antigravity CLI version or switch Coach Backend.",
            false,
        )));
    };

    let opt_timeout = Duration::from_millis(CONFIG_OPTION_TIMEOUT_MS).min(timeout);
    for (config_id, value) in [
        ("model", config.model.as_str()),
        ("thought_level", config.thought_level.as_str()),
    ] {
        match proc
            .call_rpc(
                "session/set_config_option",
                |id| build_set_config_option_request(id, &sid, config_id, value),
                opt_timeout,
                cancel,
            )
            .await
        {
            Ok(_) => {}
            Err(RpcFailure::ProcessExited(reason)) => {
                return Err(AttemptError::ProcessCrashed {
                    reason,
                    saw_first_chunk: false,
                });
            }
            Err(RpcFailure::Rpc(rpc_err)) => {
                let mapped = map_acp_rpc_error(&rpc_err, config.auth);
                if matches!(
                    mapped.class,
                    crate::provider::ErrorClass::AuthFailed
                        | crate::provider::ErrorClass::QuotaOrRateLimited
                ) {
                    proc.send_close_fire_and_forget(&sid);
                    return Err(AttemptError::Fatal(mapped));
                }
                // Non-fatal config option error (e.g. older CLI build); continue with session.
            }
            Err(RpcFailure::Timeout(_)) => {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    proc.send_close_fire_and_forget(&sid);
                    return Err(AttemptError::Fatal(ProviderError::cancelled()));
                }
                proc.send_close_fire_and_forget(&sid);
                return Err(AttemptError::Fatal(ProviderError::transient(
                    format!("Antigravity ACP session/set_config_option({config_id}) timed out"),
                    "Retry or use Send Raw.",
                    true,
                )));
            }
        }
    }

    Ok(sid)
}

fn spawn_acp_process(
    inner: Arc<AdapterInner>,
    generation: u64,
    acp_cwd_path: &Path,
    acp_cwd_str: String,
    gemini_api_key: Option<&str>,
) -> std::io::Result<Arc<AcpProcess>> {
    let mut cmd = Command::new(&inner.config.binary_path);
    cmd.args([
        "acp",
        "--agent",
        "herdr-coach",
        "--include-default-customizations=false",
        "--disable-telemetry",
    ])
    .current_dir(acp_cwd_path)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    // Auth environment hygiene: explicitly strip ambient GEMINI_API_KEY unless opted in.
    match gemini_api_key {
        Some(key) => {
            cmd.env("GEMINI_API_KEY", key);
        }
        None => {
            cmd.env_remove("GEMINI_API_KEY");
        }
    }

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("missing child stdin pipe"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("missing child stdout pipe"))?;
    let stderr = child.stderr.take();

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
    let proc = Arc::new(AcpProcess {
        generation,
        acp_cwd: acp_cwd_str,
        stdin_tx,
        next_id: AtomicU64::new(1),
        pending_rpcs: Mutex::new(HashMap::new()),
        session_handlers: Mutex::new(HashMap::new()),
        exited: AtomicBool::new(false),
        intentional_shutdown: AtomicBool::new(false),
        exit_reason: Mutex::new(None),
        child: AsyncMutex::new(Some(child)),
        advertises_gemini_api_key_auth: AtomicBool::new(false),
    });

    // Dedicated stdin writer guarantees atomic newline-delimited JSON-RPC framing across concurrent sessions.
    tokio::spawn(async move {
        let mut stdin = stdin;
        while let Some(line) = stdin_rx.recv().await {
            if stdin.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if stdin.write_all(b"\n").await.is_err() {
                break;
            }
            if stdin.flush().await.is_err() {
                break;
            }
        }
    });

    // Drain stderr continuously into a bounded ring buffer so the pipe never blocks.
    let stderr_ring: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    if let Some(stderr_pipe) = stderr {
        let ring = Arc::clone(&stderr_ring);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr_pipe).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    let mut guard = ring.lock().expect("stderr ring lock poisoned");
                    if guard.len() >= STDERR_RING_LIMIT {
                        guard.pop_front();
                    }
                    guard.push_back(trimmed.to_string());
                }
            }
        });
    }

    // Dedicated stdout JSON-RPC demultiplexer + crash monitor.
    let reader_proc = Arc::clone(&proc);
    let reader_inner = Arc::clone(&inner);
    let reader_stderr = Arc::clone(&stderr_ring);
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            handle_stdout_message(&reader_proc, msg);
        }

        // Child stdout reached EOF: collect exit status, record crash BEFORE waking waiters!
        let exit_detail = {
            let mut guard = reader_proc.child.lock().await;
            match guard.as_mut() {
                Some(child) => match tokio::time::timeout(Duration::from_millis(250), child.wait()).await {
                    Ok(Ok(status)) => format!("exit status {status}"),
                    Ok(Err(err)) => format!("wait error: {err}"),
                    Err(_) => {
                        let _ = child.kill().await;
                        let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
                        "stdout EOF (killed)".to_string()
                    }
                },
                None => "terminated".to_string(),
            }
        };

        let stderr_tail = reader_stderr
            .lock()
            .expect("stderr ring lock poisoned")
            .back()
            .cloned();
        let reason = match stderr_tail {
            Some(tail) => format!("{exit_detail}: {tail}"),
            None => exit_detail,
        };

        reader_proc.exited.store(true, Ordering::SeqCst);
        *reader_proc
            .exit_reason
            .lock()
            .expect("exit_reason lock poisoned") = Some(reason.clone());

        if !reader_proc.intentional_shutdown.load(Ordering::SeqCst) {
            reader_inner.record_unexpected_exit(reader_proc.generation, reason.clone());
        }

        let pending: Vec<_> = {
            let mut map = reader_proc
                .pending_rpcs
                .lock()
                .expect("pending_rpcs lock poisoned");
            map.drain().collect()
        };
        for (_, tx) in pending {
            let _ = tx.send(Err(RpcFailure::ProcessExited(reason.clone())));
        }

        let handlers: Vec<_> = {
            let mut map = reader_proc
                .session_handlers
                .lock()
                .expect("session_handlers lock poisoned");
            map.drain().collect()
        };
        for (_, tx) in handlers {
            let _ = tx.send(SessionEvent::ProcessExited(reason.clone()));
        }
    });

    Ok(proc)
}

fn handle_stdout_message(proc: &AcpProcess, msg: Value) {
    let has_method = msg.get("method").and_then(Value::as_str);
    let has_id = msg.get("id");

    // 1. JSON-RPC Response to our pending request.
    if has_method.is_none() {
        if let Some(id_val) = has_id.and_then(Value::as_u64) {
            let waiter = proc
                .pending_rpcs
                .lock()
                .expect("pending_rpcs lock poisoned")
                .remove(&id_val);
            if let Some(tx) = waiter {
                if let Some(err_val) = msg.get("error") {
                    let _ = tx.send(Err(RpcFailure::Rpc(parse_rpc_error(err_val))));
                } else {
                    let result = msg.get("result").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(Ok(result));
                }
            }
        }
        return;
    }

    let method = has_method.unwrap();

    // 2. Server -> Client request (has both `method` and `id`).
    if let Some(id_val) = has_id {
        if method == "session/request_permission" {
            // Layer 4 backstop: unconditionally reject any permission request.
            let _ = proc.send_json(&build_permission_reject_response(id_val));
        } else {
            let _ = proc.send_json(&build_method_not_found_response(
                id_val,
                "Client capabilities disabled by herdr-coach zero-tool policy",
            ));
        }
        return;
    }

    // 3. Server -> Client notification.
    if method == "session/update" {
        if let Some(params) = msg.get("params") {
            if let Some((sid, update)) = parse_session_update(params) {
                match update {
                    AcpSessionUpdate::MessageChunk(text) => {
                        let handler = proc
                            .session_handlers
                            .lock()
                            .expect("session_handlers lock poisoned")
                            .get(&sid)
                            .cloned();
                        if let Some(tx) = handler {
                            let _ = tx.send(SessionEvent::TextChunk(text));
                        }
                    }
                    AcpSessionUpdate::ToolCallViolation(detail) => {
                        // Layer 4 backstop: cancel immediately on any tool_call and notify active turn.
                        proc.send_cancel(&sid);
                        let handler = proc
                            .session_handlers
                            .lock()
                            .expect("session_handlers lock poisoned")
                            .get(&sid)
                            .cloned();
                        if let Some(tx) = handler {
                            let _ = tx.send(SessionEvent::ToolCallViolation(detail));
                        }
                    }
                    AcpSessionUpdate::Other => {}
                }
            }
        }
    }
}

/// Layer 1 & Layer 3: creates isolated `<coach_home>/acp-cwd/.agents/agents/herdr-coach.md`
/// with Unix `0700` dirs, `0600` file, `excludeDefaultComponents: true`, `tools: []`,
/// and the byte-identical unified static system prompt.
pub fn ensure_acp_agent_file(coach_home: &Path) -> std::io::Result<PathBuf> {
    let acp_cwd = coach_home.join("acp-cwd");
    let dot_agents = acp_cwd.join(".agents");
    let agents_dir = dot_agents.join("agents");
    let agent_file = agents_dir.join("herdr-coach.md");

    create_private_dir(coach_home)?;
    create_private_dir(&acp_cwd)?;
    create_private_dir(&dot_agents)?;
    create_private_dir(&agents_dir)?;

    let content = render_herdr_coach_agent_markdown();

    // Stage temporary file outside `acp-cwd` so `acp-cwd` never contains stray files.
    let mut nonce = [0u8; 4];
    let _ = getrandom::getrandom(&mut nonce);
    let tmp_path = coach_home.join(format!(
        "herdr-coach.md.tmp.{}.{:02x}{:02x}{:02x}{:02x}",
        std::process::id(),
        nonce[0],
        nonce[1],
        nonce[2],
        nonce[3]
    ));

    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
    }

    #[cfg(not(unix))]
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }

    if let Err(err) = std::fs::rename(&tmp_path, &agent_file) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(acp_cwd)
}

pub fn render_herdr_coach_agent_markdown() -> String {
    format!(
        "---\n\
         name: herdr-coach\n\
         description: Bilingual English coach for Herdr terminal Coding Agents\n\
         excludeDefaultComponents: true\n\
         tools: []\n\
         ---\n\n\
         {SYSTEM_PROMPT_V1}\n"
    )
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if !dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn canonical_acp_cwd_string(acp_cwd: &Path) -> String {
    #[cfg(unix)]
    {
        std::fs::canonicalize(acp_cwd)
            .unwrap_or_else(|_| acp_cwd.to_path_buf())
            .to_string_lossy()
            .to_string()
    }
    #[cfg(not(unix))]
    {
        use crate::herdr::install_js::strip_windows_verbatim;
        let abs = if acp_cwd.is_absolute() {
            acp_cwd.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(acp_cwd))
                .unwrap_or_else(|_| acp_cwd.to_path_buf())
        };
        strip_windows_verbatim(&abs.to_string_lossy())
    }
}
