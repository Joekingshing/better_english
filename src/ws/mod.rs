pub mod protocol;

use crate::assets::{DAEMON_VERSION, MIN_HERDR_VERSION, PROTOCOL_VERSION};
use crate::config::coach_config::{
    config_path, load_coach_config, load_coach_config_strict, update_backend_in_config_toml,
    LoadedCoachConfig,
};
use crate::config::secrets::secrets_path;
use crate::config::state::{PersistedState, UiState};
use crate::config::watcher::{spawn_config_watcher, DEFAULT_RELOAD_DEBOUNCE};
use crate::daemon::update_check::{
    check_latest_release_if_due_with_options, compute_lifecycle_badges, UpdateCheckSchedule,
};
use crate::engine::lookup::LookupInput;
use crate::engine::resilience::{
    format_rail_fix_detail, now_epoch_ms, DEFAULT_RATE_LIMIT_COOLDOWN_MS,
};
use crate::engine::CoachEngine;
use crate::provider::acp::AcpHealth;
use crate::provider::{build_provider_for_backend, ErrorClass};
use crate::ws::protocol::{
    constant_time_eq, AuthErrorCode, ClientFrame, CoachStatus, DaemonHealth, DaemonStatus,
    RequestLane, ServerFrame,
};
use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{header, StatusCode};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_IDLE_GRACE: Duration = Duration::from_secs(45);

#[derive(Debug, Clone)]
pub struct WsServerConfig {
    pub token: String,
    pub coach_home: PathBuf,
    pub auth_timeout: Duration,
    pub idle_grace: Duration,
}

pub struct RunningWsServer {
    pub addr: SocketAddr,
    pub shutdown_tx: watch::Sender<bool>,
    pub handle: JoinHandle<Result<()>>,
}

struct SharedHub {
    token: String,
    coach_home: PathBuf,
    auth_timeout: Duration,
    state: Mutex<PersistedState>,
    status: Mutex<DaemonStatus>,
    active_config: Mutex<LoadedCoachConfig>,
    last_config_bytes: Mutex<Option<Vec<u8>>>,
    last_secrets_bytes: Mutex<Option<Vec<u8>>>,
    engine: RwLock<Arc<CoachEngine>>,
    acp_health_task: Mutex<Option<JoinHandle<()>>>,
    broadcast_tx: broadcast::Sender<ServerFrame>,
    active_clients: AtomicUsize,
    activity_gen: AtomicU64,
    idle_notify: Notify,
}

impl Drop for SharedHub {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.acp_health_task.lock() {
            if let Some(handle) = guard.take() {
                handle.abort();
            }
        }
    }
}

fn read_config_bytes(coach_home: &std::path::Path) -> Option<Vec<u8>> {
    std::fs::read(config_path(coach_home)).ok()
}

fn read_secrets_bytes(coach_home: &std::path::Path) -> Option<Vec<u8>> {
    std::fs::read(secrets_path(coach_home)).ok()
}

fn build_status_from_loaded(
    loaded: &LoadedCoachConfig,
    built_health: DaemonHealth,
    built_detail: Option<String>,
    lookup_paused: bool,
    badges: Vec<String>,
) -> DaemonStatus {
    let (health, detail) = if let Some(warn) = loaded.config_warning.as_ref() {
        (DaemonHealth::Warning, Some(warn.clone()))
    } else {
        (built_health, built_detail)
    };
    DaemonStatus {
        health,
        backend: loaded.backend.backend_name().to_string(),
        model: loaded.backend.model_name().to_string(),
        lookup_paused,
        lookup_suppressed_until_ms: None,
        config_warning: loaded.config_warning.clone(),
        badges,
        detail,
        available_backends: loaded.available_backends.clone(),
        lookup_config: Some(loaded.lookup.clone()),
    }
}

impl SharedHub {
    fn new(config: &WsServerConfig) -> (Self, Option<watch::Receiver<AcpHealth>>) {
        let persisted = PersistedState::load(&config.coach_home);
        let loaded = load_coach_config(&config.coach_home);
        let built = build_provider_for_backend(&config.coach_home, &loaded.backend);
        let badges = compute_lifecycle_badges(&persisted, DAEMON_VERSION);
        let status = build_status_from_loaded(
            &loaded,
            built.health,
            built.detail,
            persisted.lookup_paused,
            badges,
        );
        let config_bytes = read_config_bytes(&config.coach_home);
        let secrets_bytes = read_secrets_bytes(&config.coach_home);

        let (broadcast_tx, _) = broadcast::channel(64);
        let hub = Self {
            token: config.token.clone(),
            coach_home: config.coach_home.clone(),
            auth_timeout: config.auth_timeout,
            state: Mutex::new(persisted),
            status: Mutex::new(status),
            active_config: Mutex::new(loaded),
            last_config_bytes: Mutex::new(config_bytes),
            last_secrets_bytes: Mutex::new(secrets_bytes),
            engine: RwLock::new(built.engine),
            acp_health_task: Mutex::new(None),
            broadcast_tx,
            active_clients: AtomicUsize::new(0),
            activity_gen: AtomicU64::new(0),
            idle_notify: Notify::new(),
        };
        (hub, built.acp_health_rx)
    }

    fn current_engine(&self) -> Arc<CoachEngine> {
        Arc::clone(&self.engine.read().expect("engine lock poisoned"))
    }

    fn apply_acp_health(&self, acp_health: AcpHealth) {
        let updated = {
            let mut status = self.status.lock().expect("status lock poisoned");
            // Never overwrite an active Amber config parse warning.
            if status.config_warning.is_some() {
                return;
            }
            match acp_health {
                AcpHealth::Warming => {
                    status.health = DaemonHealth::Warming;
                    status.detail = Some("Warming up Coach Backend...".to_string());
                }
                AcpHealth::Ready => {
                    status.health = DaemonHealth::Ready;
                    status.detail = None;
                }
                AcpHealth::Error(msg) => {
                    status.health = DaemonHealth::Error;
                    status.detail = Some(msg);
                }
            }
            status.clone()
        };
        let _ = self.broadcast_tx.send(ServerFrame::from_status(&updated));
    }

    fn attach_acp_health_watcher(self: &Arc<Self>, health_rx: Option<watch::Receiver<AcpHealth>>) {
        let mut slot = self
            .acp_health_task
            .lock()
            .expect("acp_health_task lock poisoned");
        if let Some(prev) = slot.take() {
            prev.abort();
        }
        if let Some(mut rx) = health_rx {
            let weak_hub = Arc::downgrade(self);
            *slot = Some(tokio::spawn(async move {
                while rx.changed().await.is_ok() {
                    let latest = rx.borrow().clone();
                    let Some(hub) = weak_hub.upgrade() else {
                        break;
                    };
                    hub.apply_acp_health(latest);
                }
            }));
        }
    }

    fn snapshot(&self) -> (UiState, DaemonStatus) {
        let disk = PersistedState::load(&self.coach_home);
        let mut state = self.state.lock().expect("state lock poisoned");
        state.synced_herdr_version = disk.synced_herdr_version;
        state.synced_coach_version = disk.synced_coach_version;
        state.main_coach_hash = disk.main_coach_hash;
        state.sync_needed = disk.sync_needed;
        if disk.last_update_check_at.is_some() {
            state.last_update_check_at = disk.last_update_check_at;
        }
        state.available_update_version = disk.available_update_version;
        let badges = compute_lifecycle_badges(&state, DAEMON_VERSION);
        let mut status = self.status.lock().expect("status lock poisoned");
        status.badges = badges;
        (UiState::from(&*state), status.clone())
    }

    fn apply_update_check_result(&self, updated: PersistedState) {
        let broadcast_frame = {
            let mut state = self.state.lock().expect("state lock poisoned");
            state.last_update_check_at = updated.last_update_check_at;
            state.available_update_version = updated.available_update_version;
            let new_badges = compute_lifecycle_badges(&state, DAEMON_VERSION);
            let mut status = self.status.lock().expect("status lock poisoned");
            if status.badges != new_badges {
                status.badges = new_badges;
                Some(ServerFrame::from_status(&status))
            } else {
                None
            }
        };
        if let Some(frame) = broadcast_frame {
            let _ = self.broadcast_tx.send(frame);
        }
    }

    fn apply_state_update(
        &self,
        lookup_paused: Option<bool>,
        expanded_height_px: Option<u32>,
    ) -> ServerFrame {
        let updated_status = {
            let mut state = self.state.lock().expect("state lock poisoned");
            // Preserve externally-written metadata fields (e.g. from `sync`/`ensure`) on disk.
            let disk = PersistedState::load(&self.coach_home);
            state.synced_herdr_version = disk.synced_herdr_version;
            state.synced_coach_version = disk.synced_coach_version;
            state.main_coach_hash = disk.main_coach_hash;
            state.sync_needed = disk.sync_needed;
            if disk.last_update_check_at.is_some() {
                state.last_update_check_at = disk.last_update_check_at;
            }
            state.available_update_version = disk.available_update_version;
            if let Some(paused) = lookup_paused {
                state.lookup_paused = paused;
            }
            if let Some(px) = expanded_height_px {
                state.expanded_height_px = px.clamp(34, 420);
            }
            let _ = state.save(&self.coach_home);

            let badges = compute_lifecycle_badges(&state, DAEMON_VERSION);
            let mut status = self.status.lock().expect("status lock poisoned");
            status.lookup_paused = state.lookup_paused;
            status.badges = badges;
            status.clone()
        };
        let frame = ServerFrame::from_status(&updated_status);
        let _ = self.broadcast_tx.send(frame.clone());
        frame
    }

    /// Atomically applies a validated `LoadedCoachConfig`, swapping the live provider
    /// (gracefully shutting down the previous provider and warming the new one) and
    /// broadcasting `status.update`. Also resets an open ACP circuit breaker on reload.
    fn swap_to_validated_config(
        self: &Arc<Self>,
        new_cfg: LoadedCoachConfig,
        force_broadcast: bool,
    ) {
        let new_config_bytes = read_config_bytes(&self.coach_home);
        let new_secrets_bytes = read_secrets_bytes(&self.coach_home);
        let circuit_open = self.current_engine().is_circuit_breaker_open();

        let unchanged = {
            let cur_cfg = self.active_config.lock().expect("active_config poisoned");
            let cur_secrets = self
                .last_secrets_bytes
                .lock()
                .expect("last_secrets_bytes poisoned");
            let cur_status = self.status.lock().expect("status lock poisoned");
            *cur_cfg == new_cfg
                && *cur_secrets == new_secrets_bytes
                && cur_status.config_warning.is_none()
                && !circuit_open
        };
        if unchanged && !force_broadcast {
            *self
                .last_config_bytes
                .lock()
                .expect("last_config_bytes poisoned") = new_config_bytes;
            return;
        }

        let built = build_provider_for_backend(&self.coach_home, &new_cfg.backend);
        let (lookup_paused, badges) = {
            let state = self.state.lock().expect("state lock poisoned");
            (
                state.lookup_paused,
                compute_lifecycle_badges(&state, DAEMON_VERSION),
            )
        };
        let new_status = build_status_from_loaded(
            &new_cfg,
            built.health,
            built.detail,
            lookup_paused,
            badges,
        );

        let old_engine = {
            let mut eng_guard = self.engine.write().expect("engine lock poisoned");
            std::mem::replace(&mut *eng_guard, Arc::clone(&built.engine))
        };
        *self.active_config.lock().expect("active_config poisoned") = new_cfg;
        *self
            .last_config_bytes
            .lock()
            .expect("last_config_bytes poisoned") = new_config_bytes;
        *self
            .last_secrets_bytes
            .lock()
            .expect("last_secrets_bytes poisoned") = new_secrets_bytes;
        *self.status.lock().expect("status lock poisoned") = new_status.clone();

        self.attach_acp_health_watcher(built.acp_health_rx);

        let new_engine = built.engine;
        tokio::spawn(async move {
            old_engine.shutdown().await;
            new_engine.warm_up().await;
        });

        let _ = self.broadcast_tx.send(ServerFrame::from_status(&new_status));
    }

    /// Hot-reloads `config.toml` / `secrets.toml` from disk.
    /// On invalid TOML, schema error, or disallowed plaintext `api_key`, preserves the
    /// last known-good active `CoachEngine`, sets the rail dot to Amber warning, and
    /// broadcasts `status.update` with `config_warning`.
    fn reload_from_disk(self: &Arc<Self>) {
        match load_coach_config_strict(&self.coach_home) {
            Ok(valid_cfg) => {
                let new_config_bytes = read_config_bytes(&self.coach_home);
                let new_secrets_bytes = read_secrets_bytes(&self.coach_home);
                let bytes_changed = {
                    let prev_cfg = self
                        .last_config_bytes
                        .lock()
                        .expect("last_config_bytes poisoned");
                    let prev_sec = self
                        .last_secrets_bytes
                        .lock()
                        .expect("last_secrets_bytes poisoned");
                    *prev_cfg != new_config_bytes || *prev_sec != new_secrets_bytes
                };
                let had_warning = self
                    .status
                    .lock()
                    .expect("status lock poisoned")
                    .config_warning
                    .is_some();
                // Clear in-memory LRU caches on real config/secrets edits (including comment
                // edits) or warning recovery, while ignoring delayed FSEvents replays of
                // unchanged initial files (e.g. macOS).
                if bytes_changed || had_warning {
                    self.current_engine().clear_caches();
                }
                self.swap_to_validated_config(valid_cfg, false);
            }
            Err(err_msg) => {
                let updated_status = {
                    let mut status = self.status.lock().expect("status lock poisoned");
                    status.health = DaemonHealth::Warning;
                    status.config_warning = Some(err_msg.clone());
                    status.detail = Some(err_msg);
                    status.clone()
                };
                let _ = self
                    .broadcast_tx
                    .send(ServerFrame::from_status(&updated_status));
            }
        }
    }

    /// Updates shared daemon health / cooldown status after a terminal `request.error`
    /// according to the 4-class failure isolation matrix (never clobbering an active
    /// Amber `config_warning`).
    fn record_request_error(
        &self,
        error_class: ErrorClass,
        message: &str,
        hint: &str,
        cooldown_ms: Option<u64>,
    ) {
        let circuit_open = self.current_engine().is_circuit_breaker_open();
        let updated = {
            let mut status = self.status.lock().expect("status lock poisoned");
            if status.config_warning.is_some() {
                return;
            }
            let prev = status.clone();
            match error_class {
                ErrorClass::SetupRequired | ErrorClass::AuthFailed => {
                    status.health = DaemonHealth::Error;
                    status.detail = Some(format_rail_fix_detail(message, hint));
                }
                ErrorClass::QuotaOrRateLimited => {
                    let duration = cooldown_ms
                        .filter(|&ms| ms > 0)
                        .unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN_MS);
                    status.health = DaemonHealth::Warning;
                    status.detail = Some(format_rail_fix_detail(message, hint));
                    status.lookup_suppressed_until_ms = Some(now_epoch_ms().saturating_add(duration));
                }
                ErrorClass::TransientOrProcessError => {
                    if circuit_open {
                        status.health = DaemonHealth::Error;
                        status.detail = Some(format_rail_fix_detail(message, hint));
                    } else {
                        // Ordinary transient errors keep the rail dot Green.
                        return;
                    }
                }
            }
            if *status == prev {
                return;
            }
            status.clone()
        };
        let _ = self.broadcast_tx.send(ServerFrame::from_status(&updated));
    }

    /// Restores healthy status and clears any quota cooldown after a live (non-cached,
    /// non-passthrough) backend turn succeeds.
    fn record_request_success(&self) {
        let updated = {
            let mut status = self.status.lock().expect("status lock poisoned");
            if status.config_warning.is_some() {
                return;
            }
            if status.health == DaemonHealth::Ready
                && status.lookup_suppressed_until_ms.is_none()
                && status.detail.is_none()
            {
                return;
            }
            status.health = DaemonHealth::Ready;
            status.detail = None;
            status.lookup_suppressed_until_ms = None;
            status.clone()
        };
        let _ = self.broadcast_tx.send(ServerFrame::from_status(&updated));
    }

    /// Resets any open provider circuit breaker (invoked by `herdr-coach doctor`) and
    /// broadcasts `status.update` when recovering from an open-breaker `Error` state.
    fn reset_circuit_breaker(&self) -> bool {
        let was_open = self.current_engine().reset_circuit_breaker();
        if was_open {
            let updated = {
                let mut status = self.status.lock().expect("status lock poisoned");
                if status.config_warning.is_none() && status.health == DaemonHealth::Error {
                    status.health = DaemonHealth::Ready;
                    status.detail = None;
                }
                status.clone()
            };
            let _ = self.broadcast_tx.send(ServerFrame::from_status(&updated));
        }
        was_open
    }

    /// Handles `backend.switch`: validates target backend, updates `[coach].backend` via
    /// comment-preserving `toml_edit`, swaps the live provider, and broadcasts `status.update`.
    /// On validation error, leaves `config.toml` and active provider untouched and returns
    /// a targeted warning `ServerFrame` for the requesting client.
    fn apply_backend_switch(self: &Arc<Self>, backend: &str) -> Option<ServerFrame> {
        match update_backend_in_config_toml(&self.coach_home, backend) {
            Ok(new_cfg) => {
                self.swap_to_validated_config(new_cfg, true);
                None
            }
            Err(err) => {
                let mut warn_status = self.status.lock().expect("status lock poisoned").clone();
                let msg = format!("{err:#}");
                warn_status.health = DaemonHealth::Warning;
                warn_status.config_warning = Some(msg.clone());
                warn_status.detail = Some(msg);
                Some(ServerFrame::from_status(&warn_status))
            }
        }
    }
}

struct ActiveClientGuard {
    hub: Arc<SharedHub>,
}

impl ActiveClientGuard {
    fn enter(hub: Arc<SharedHub>) -> Self {
        hub.active_clients.fetch_add(1, Ordering::SeqCst);
        hub.activity_gen.fetch_add(1, Ordering::SeqCst);
        hub.idle_notify.notify_one();
        Self { hub }
    }
}

impl Drop for ActiveClientGuard {
    fn drop(&mut self) {
        self.hub.active_clients.fetch_sub(1, Ordering::SeqCst);
        self.hub.activity_gen.fetch_add(1, Ordering::SeqCst);
        self.hub.idle_notify.notify_one();
    }
}

struct AbortOnDrop(Vec<JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

impl RunningWsServer {
    pub async fn start(config: WsServerConfig) -> Result<Self> {
        Self::start_with_update_schedule(config, None).await
    }

    pub async fn start_daemon(config: WsServerConfig) -> Result<Self> {
        Self::start_with_update_schedule(config, Some(UpdateCheckSchedule::default())).await
    }

    pub async fn start_with_update_schedule(
        config: WsServerConfig,
        update_schedule: Option<UpdateCheckSchedule>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let (raw_hub, initial_acp_health_rx) = SharedHub::new(&config);
        let hub = Arc::new(raw_hub);
        let idle_grace = config.idle_grace;
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let mut background_tasks = Vec::new();
        hub.attach_acp_health_watcher(initial_acp_health_rx);

        // Non-blocking warm-up of the initial active provider.
        let initial_engine = hub.current_engine();
        background_tasks.push(tokio::spawn(async move {
            initial_engine.warm_up().await;
        }));

        // Periodic passive daily (<= 1 / 24h) GitHub Releases check for update-available rail badge
        // (enabled in the real Companion Daemon; disabled in hermetic in-process WS tests).
        if let Some(schedule) = update_schedule {
            let update_hub = Arc::clone(&hub);
            let update_coach_home = config.coach_home.clone();
            let mut update_shutdown_rx = shutdown_rx.clone();
            background_tasks.push(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(schedule.poll_interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        biased;
                        changed = update_shutdown_rx.changed() => {
                            if changed.is_err() || *update_shutdown_rx.borrow() {
                                break;
                            }
                        }
                        _ = ticker.tick() => {
                            if let Some(updated_state) = check_latest_release_if_due_with_options(
                                &update_coach_home,
                                DAEMON_VERSION,
                                schedule.min_interval_secs,
                                schedule.releases_api_url.as_deref(),
                            )
                            .await
                            {
                                update_hub.apply_update_check_result(updated_state);
                            }
                        }
                    }
                }
            }));
        }

        // Start ~300 ms debounced config.toml / secrets.toml hot-reload watcher.
        let watcher_hub = Arc::clone(&hub);
        if let Ok(watcher_handle) = spawn_config_watcher(
            config.coach_home.clone(),
            DEFAULT_RELOAD_DEBOUNCE,
            shutdown_rx.clone(),
            move || {
                watcher_hub.reload_from_disk();
            },
        ) {
            background_tasks.push(watcher_handle);
        }

        let handle = tokio::spawn(async move {
            let _bg_guard = AbortOnDrop(background_tasks);
            let mut armed_gen = hub.activity_gen.load(Ordering::SeqCst);
            let mut idle_deadline: Option<Instant> = Some(Instant::now() + idle_grace);

            loop {
                let sleep_fut = async {
                    match idle_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                };

                tokio::select! {
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _peer)) => {
                                let conn_hub = Arc::clone(&hub);
                                tokio::spawn(async move {
                                    handle_connection(stream, conn_hub).await;
                                });
                            }
                            Err(_) => {
                                // Keep accepting on transient socket errors.
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        }
                    }
                    _ = hub.idle_notify.notified() => {
                        if hub.active_clients.load(Ordering::SeqCst) == 0 {
                            armed_gen = hub.activity_gen.load(Ordering::SeqCst);
                            idle_deadline = Some(Instant::now() + idle_grace);
                        } else {
                            idle_deadline = None;
                        }
                    }
                    _ = sleep_fut => {
                        if hub.active_clients.load(Ordering::SeqCst) == 0 {
                            let cur_gen = hub.activity_gen.load(Ordering::SeqCst);
                            if cur_gen == armed_gen {
                                break;
                            }
                            armed_gen = cur_gen;
                            idle_deadline = Some(Instant::now() + idle_grace);
                        } else {
                            idle_deadline = None;
                        }
                    }
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }

            hub.attach_acp_health_watcher(None);
            hub.current_engine().shutdown().await;
            Ok(())
        });

        Ok(Self {
            addr,
            shutdown_tx,
            handle,
        })
    }
}

struct ActiveLane {
    request_id: u64,
    cancel: CancellationToken,
}

async fn handle_connection(stream: TcpStream, hub: Arc<SharedHub>) {
    let ws_stream = match tokio_tungstenite::accept_hdr_async(
        stream,
        |req: &Request, resp: Response| -> std::result::Result<Response, ErrorResponse> {
            if req.headers().contains_key(header::ORIGIN) {
                let forbidden = Response::builder()
                    .status(StatusCode::FORBIDDEN)
                    .body(Some("Forbidden: Origin header is not permitted".to_string()))
                    .expect("valid 403 response");
                return Err(forbidden);
            }
            Ok(resp)
        },
    )
    .await
    {
        Ok(ws) => ws,
        Err(_) => return,
    };

    let (mut sink, mut source) = ws_stream.split();

    // First-frame authentication within auth_timeout.
    let auth_frame = match tokio::time::timeout(hub.auth_timeout, async {
        while let Some(item) = source.next().await {
            match item {
                Ok(Message::Text(text)) => return Some(Ok(text.to_string())),
                Ok(Message::Ping(payload)) => {
                    let _ = sink.send(Message::Pong(payload)).await;
                }
                Ok(Message::Pong(_)) => continue,
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => return Some(Err("Expected text JSON auth frame")),
            }
        }
        None
    })
    .await
    {
        Ok(Some(Ok(text))) => text,
        Ok(Some(Err(reason))) => {
            let _ = send_frame(
                &mut sink,
                &ServerFrame::AuthError {
                    code: AuthErrorCode::InvalidToken,
                    message: reason.to_string(),
                },
            )
            .await;
            let _ = sink.send(Message::Close(None)).await;
            return;
        }
        Ok(None) | Err(_) => {
            let _ = sink.send(Message::Close(None)).await;
            return;
        }
    };

    let parsed = serde_json::from_str::<ClientFrame>(&auth_frame);
    let (token, protocol_version) = match parsed {
        Ok(ClientFrame::Auth {
            token,
            protocol_version,
            client: _,
        }) => (token, protocol_version),
        _ => {
            let _ = send_frame(
                &mut sink,
                &ServerFrame::AuthError {
                    code: AuthErrorCode::InvalidToken,
                    message: "First frame must be a valid auth message".to_string(),
                },
            )
            .await;
            let _ = sink.send(Message::Close(None)).await;
            return;
        }
    };

    if !constant_time_eq(&token, &hub.token) {
        let _ = send_frame(
            &mut sink,
            &ServerFrame::AuthError {
                code: AuthErrorCode::InvalidToken,
                message: "Invalid authentication token".to_string(),
            },
        )
        .await;
        let _ = sink.send(Message::Close(None)).await;
        return;
    }

    if protocol_version != PROTOCOL_VERSION {
        let _ = send_frame(
            &mut sink,
            &ServerFrame::AuthError {
                code: AuthErrorCode::ProtocolMismatch,
                message: format!(
                    "Protocol version mismatch (daemon={PROTOCOL_VERSION}, client={protocol_version}); run herdr-coach sync"
                ),
            },
        )
        .await;
        let _ = sink.send(Message::Close(None)).await;
        return;
    }

    // Subscribe before snapshotting to avoid missing concurrent broadcasts.
    let mut broadcast_rx = hub.broadcast_tx.subscribe();
    let _client_guard = ActiveClientGuard::enter(Arc::clone(&hub));
    let (state, status) = hub.snapshot();

    if send_frame(
        &mut sink,
        &ServerFrame::AuthOk {
            protocol_version: PROTOCOL_VERSION,
            daemon_version: DAEMON_VERSION.to_string(),
            min_herdr_version: MIN_HERDR_VERSION.to_string(),
            state,
            status,
        },
    )
    .await
    .is_err()
    {
        return;
    }

    let (outbound_tx, mut outbound_rx) = mpsc::channel::<ServerFrame>(128);
    let mut active_coach: Option<ActiveLane> = None;
    let mut active_lookup: Option<ActiveLane> = None;

    loop {
        tokio::select! {
            incoming = source.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(frame) = serde_json::from_str::<ClientFrame>(&text) {
                            match frame {
                                ClientFrame::StateUpdate { lookup_paused, expanded_height_px } => {
                                    let _ = hub.apply_state_update(lookup_paused, expanded_height_px);
                                }
                                ClientFrame::BackendSwitch { backend } => {
                                    if let Some(err_frame) = hub.apply_backend_switch(&backend) {
                                        if send_frame(&mut sink, &err_frame).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                                ClientFrame::CoachRequest { request_id, draft, bypass_cache } => {
                                    // Latest-wins implicit cancellation on the coach lane.
                                    if let Some(prev) = active_coach.take() {
                                        prev.cancel.cancel();
                                    }
                                    let cancel = CancellationToken::new();
                                    active_coach = Some(ActiveLane {
                                        request_id,
                                        cancel: cancel.clone(),
                                    });
                                    let engine = hub.current_engine();
                                    let tx = outbound_tx.clone();
                                    tokio::spawn(async move {
                                        engine
                                            .coach_prompt(request_id, &draft, bypass_cache, tx, cancel)
                                            .await;
                                    });
                                }
                                ClientFrame::LookupRequest {
                                    request_id,
                                    selection,
                                    context_before,
                                    context_after,
                                    bypass_cache,
                                } => {
                                    // Latest-wins implicit cancellation on the independent lookup lane.
                                    if let Some(prev) = active_lookup.take() {
                                        prev.cancel.cancel();
                                    }
                                    let cancel = CancellationToken::new();
                                    active_lookup = Some(ActiveLane {
                                        request_id,
                                        cancel: cancel.clone(),
                                    });
                                    let engine = hub.current_engine();
                                    let tx = outbound_tx.clone();
                                    tokio::spawn(async move {
                                        engine
                                            .lookup_selection(
                                                LookupInput {
                                                    request_id,
                                                    selection: &selection,
                                                    context_before: &context_before,
                                                    context_after: &context_after,
                                                    bypass_cache,
                                                },
                                                tx,
                                                cancel,
                                            )
                                            .await;
                                    });
                                }
                                ClientFrame::RequestCancel { lane, request_id } => {
                                    match lane {
                                        RequestLane::Coach => {
                                            if let Some(active) = active_coach.as_ref() {
                                                if active.request_id == request_id {
                                                    active.cancel.cancel();
                                                    active_coach = None;
                                                }
                                            }
                                            if send_frame(
                                                &mut sink,
                                                &ServerFrame::RequestCancelled { lane, request_id },
                                            )
                                            .await
                                            .is_err()
                                            {
                                                break;
                                            }
                                        }
                                        RequestLane::Lookup => {
                                            if let Some(active) = active_lookup.as_ref() {
                                                if active.request_id == request_id {
                                                    active.cancel.cancel();
                                                    active_lookup = None;
                                                }
                                            }
                                            if send_frame(
                                                &mut sink,
                                                &ServerFrame::RequestCancelled { lane, request_id },
                                            )
                                            .await
                                            .is_err()
                                            {
                                                break;
                                            }
                                        }
                                    }
                                }
                                ClientFrame::ProviderResetCircuitBreaker => {
                                    let was_open = hub.reset_circuit_breaker();
                                    if send_frame(
                                        &mut sink,
                                        &ServerFrame::ProviderCircuitBreakerReset { was_open },
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                }
                                ClientFrame::Auth { .. } => {}
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                }
            }
            outgoing = outbound_rx.recv() => {
                if let Some(frame) = outgoing {
                    // Drop any stale frames from superseded/cancelled coach or lookup requests.
                    if let Some(frame_req_id) = coach_frame_request_id(&frame) {
                        let is_active = active_coach
                            .as_ref()
                            .is_some_and(|lane| lane.request_id == frame_req_id);
                        if !is_active {
                            continue;
                        }
                        if matches!(
                            frame,
                            ServerFrame::CoachDone { .. }
                                | ServerFrame::RequestError {
                                    lane: RequestLane::Coach,
                                    ..
                                }
                        ) {
                            active_coach = None;
                        }
                    } else if let Some(frame_req_id) = lookup_frame_request_id(&frame) {
                        let is_active = active_lookup
                            .as_ref()
                            .is_some_and(|lane| lane.request_id == frame_req_id);
                        if !is_active {
                            continue;
                        }
                        if matches!(
                            frame,
                            ServerFrame::LookupDone { .. }
                                | ServerFrame::RequestError {
                                    lane: RequestLane::Lookup,
                                    ..
                                }
                        ) {
                            active_lookup = None;
                        }
                    }
                    if send_frame(&mut sink, &frame).await.is_err() {
                        break;
                    }
                    match &frame {
                        ServerFrame::RequestError {
                            error_class,
                            message,
                            hint,
                            cooldown_ms,
                            ..
                        } => {
                            hub.record_request_error(*error_class, message, hint, *cooldown_ms);
                        }
                        ServerFrame::CoachDone {
                            status, cached: false, ..
                        } if *status != CoachStatus::Passthrough => {
                            hub.record_request_success();
                        }
                        ServerFrame::LookupDone { cached: false, .. } => {
                            hub.record_request_success();
                        }
                        _ => {}
                    }
                }
            }
            broadcast = broadcast_rx.recv() => {
                match broadcast {
                    Ok(frame) => {
                        if send_frame(&mut sink, &frame).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let (_, latest_status) = hub.snapshot();
                        if send_frame(&mut sink, &ServerFrame::from_status(&latest_status)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    if let Some(prev) = active_coach.take() {
        prev.cancel.cancel();
    }
    if let Some(prev) = active_lookup.take() {
        prev.cancel.cancel();
    }
}

fn coach_frame_request_id(frame: &ServerFrame) -> Option<u64> {
    match frame {
        ServerFrame::CoachStatus { request_id, .. }
        | ServerFrame::CoachRewriteDelta { request_id, .. }
        | ServerFrame::CoachChip { request_id, .. }
        | ServerFrame::CoachNote { request_id, .. }
        | ServerFrame::CoachDone { request_id, .. } => Some(*request_id),
        ServerFrame::RequestError {
            lane: RequestLane::Coach,
            request_id,
            ..
        } => Some(*request_id),
        _ => None,
    }
}

fn lookup_frame_request_id(frame: &ServerFrame) -> Option<u64> {
    match frame {
        ServerFrame::LookupMeta { request_id, .. }
        | ServerFrame::LookupTextDelta { request_id, .. }
        | ServerFrame::LookupGloss { request_id, .. }
        | ServerFrame::LookupDone { request_id, .. } => Some(*request_id),
        ServerFrame::RequestError {
            lane: RequestLane::Lookup,
            request_id,
            ..
        } => Some(*request_id),
        _ => None,
    }
}

async fn send_frame<S, E>(sink: &mut S, frame: &ServerFrame) -> Result<(), E>
where
    S: SinkExt<Message, Error = E> + Unpin,
{
    let text = serde_json::to_string(frame).expect("ServerFrame always serializes");
    sink.send(Message::Text(text.into())).await
}
