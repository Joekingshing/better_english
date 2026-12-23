pub mod protocol;

use crate::assets::{DAEMON_VERSION, MIN_HERDR_VERSION, PROTOCOL_VERSION};
use crate::config::state::{PersistedState, UiState};
use crate::ws::protocol::{
    constant_time_eq, AuthErrorCode, ClientFrame, DaemonHealth, DaemonStatus, ServerFrame,
};
use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{header, StatusCode};
use tokio_tungstenite::tungstenite::Message;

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
    broadcast_tx: broadcast::Sender<ServerFrame>,
    active_clients: AtomicUsize,
    activity_gen: AtomicU64,
    idle_notify: Notify,
}

impl SharedHub {
    fn new(config: &WsServerConfig) -> Self {
        let persisted = PersistedState::load(&config.coach_home);
        let status = DaemonStatus {
            health: DaemonHealth::Ready,
            backend: "walking-skeleton".to_string(),
            model: String::new(),
            lookup_paused: persisted.lookup_paused,
            lookup_suppressed_until_ms: None,
            config_warning: None,
            badges: Vec::new(),
            detail: Some("Companion Daemon connected".to_string()),
        };
        let (broadcast_tx, _) = broadcast::channel(64);
        Self {
            token: config.token.clone(),
            coach_home: config.coach_home.clone(),
            auth_timeout: config.auth_timeout,
            state: Mutex::new(persisted),
            status: Mutex::new(status),
            broadcast_tx,
            active_clients: AtomicUsize::new(0),
            activity_gen: AtomicU64::new(0),
            idle_notify: Notify::new(),
        }
    }

    fn snapshot(&self) -> (UiState, DaemonStatus) {
        let state = self.state.lock().expect("state lock poisoned");
        let status = self.status.lock().expect("status lock poisoned");
        (UiState::from(&*state), status.clone())
    }

    fn apply_state_update(
        &self,
        lookup_paused: Option<bool>,
        expanded_height_px: Option<u32>,
    ) -> ServerFrame {
        let updated_status = {
            let mut state = self.state.lock().expect("state lock poisoned");
            if let Some(paused) = lookup_paused {
                state.lookup_paused = paused;
            }
            if let Some(px) = expanded_height_px {
                state.expanded_height_px = px.clamp(34, 420);
            }
            let _ = state.save(&self.coach_home);

            let mut status = self.status.lock().expect("status lock poisoned");
            status.lookup_paused = state.lookup_paused;
            status.clone()
        };
        let frame = ServerFrame::from_status(&updated_status);
        let _ = self.broadcast_tx.send(frame.clone());
        frame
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

impl RunningWsServer {
    pub async fn start(config: WsServerConfig) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let hub = Arc::new(SharedHub::new(&config));
        let idle_grace = config.idle_grace;
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let handle = tokio::spawn(async move {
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

            Ok(())
        });

        Ok(Self {
            addr,
            shutdown_tx,
            handle,
        })
    }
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
}

async fn send_frame<S, E>(sink: &mut S, frame: &ServerFrame) -> Result<(), E>
where
    S: SinkExt<Message, Error = E> + Unpin,
{
    let text = serde_json::to_string(frame).expect("ServerFrame always serializes");
    sink.send(Message::Text(text.into())).await
}
