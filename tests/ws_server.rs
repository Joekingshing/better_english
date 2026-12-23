use futures_util::{SinkExt, StreamExt};
use herdr_coach::assets::{DAEMON_VERSION, MIN_HERDR_VERSION, PROTOCOL_VERSION};
use herdr_coach::ws::protocol::{AuthErrorCode, ClientFrame, DaemonHealth, ServerFrame};
use herdr_coach::ws::{RunningWsServer, WsServerConfig};
use std::time::Duration;
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

fn test_token() -> String {
    "0123456789abcdef".repeat(4)
}

async fn start_server(
    coach_home: &TempDir,
    auth_timeout: Duration,
    idle_grace: Duration,
) -> RunningWsServer {
    // Keep WS server protocol tests hermetic regardless of whether host `agy` is installed.
    let cfg_path = coach_home.path().join("config.toml");
    if !cfg_path.exists() {
        std::fs::write(&cfg_path, "[coach]\nbackend = \"ollama\"\n").unwrap();
    }
    RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home: coach_home.path().to_path_buf(),
        auth_timeout,
        idle_grace,
    })
    .await
    .expect("start ws server")
}

#[tokio::test]
async fn rejects_upgrade_carrying_origin_header_with_403() {
    let dir = TempDir::new().unwrap();
    let server = start_server(&dir, Duration::from_secs(5), Duration::from_secs(10)).await;
    assert_eq!(server.addr.ip().to_string(), "127.0.0.1");

    let mut req = format!("ws://{}", server.addr)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("Origin", "https://evil.example".parse().unwrap());

    let err = tokio_tungstenite::connect_async(req)
        .await
        .expect_err("Origin header must be rejected");
    match err {
        WsError::Http(resp) => {
            assert_eq!(resp.status().as_u16(), 403);
        }
        other => panic!("expected HTTP 403 error, got: {other:?}"),
    }

    server.handle.abort();
}

#[tokio::test]
async fn enforces_first_frame_token_protocol_version_and_timeout() {
    let dir = TempDir::new().unwrap();
    let server = start_server(&dir, Duration::from_millis(200), Duration::from_secs(10)).await;
    let url = format!("ws://{}", server.addr);

    // 1. Valid auth -> auth.ok with daemon_version, min_herdr_version, state, status
    let (mut ws_ok, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let auth = serde_json::to_string(&ClientFrame::Auth {
        token: test_token(),
        protocol_version: PROTOCOL_VERSION,
        client: "coach-composer".into(),
    })
    .unwrap();
    ws_ok.send(Message::Text(auth.into())).await.unwrap();

    let first = ws_ok.next().await.unwrap().unwrap();
    let parsed: ServerFrame = serde_json::from_str(&first.into_text().unwrap()).unwrap();
    match parsed {
        ServerFrame::AuthOk {
            protocol_version,
            daemon_version,
            min_herdr_version,
            state,
            status,
        } => {
            assert_eq!(protocol_version, PROTOCOL_VERSION);
            assert_eq!(daemon_version, DAEMON_VERSION);
            assert_eq!(min_herdr_version, MIN_HERDR_VERSION);
            assert!(!state.lookup_paused);
            assert_eq!(state.expanded_height_px, 216);
            assert_eq!(status.health, DaemonHealth::Ready);
        }
        other => panic!("expected auth.ok, got {other:?}"),
    }

    // 2. Invalid token -> auth.error(invalid_token) and immediate close
    let (mut ws_bad_tok, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let bad_tok = serde_json::to_string(&ClientFrame::Auth {
        token: "f".repeat(64),
        protocol_version: PROTOCOL_VERSION,
        client: "coach-composer".into(),
    })
    .unwrap();
    ws_bad_tok.send(Message::Text(bad_tok.into())).await.unwrap();

    let reply = ws_bad_tok.next().await.unwrap().unwrap();
    let parsed: ServerFrame = serde_json::from_str(&reply.into_text().unwrap()).unwrap();
    match parsed {
        ServerFrame::AuthError { code, .. } => assert_eq!(code, AuthErrorCode::InvalidToken),
        other => panic!("expected invalid_token, got {other:?}"),
    }
    let next = ws_bad_tok.next().await;
    assert!(
        matches!(next, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "socket must close after invalid_token, got {next:?}"
    );

    // 3. Wrong protocol_version -> auth.error(protocol_mismatch) with sync hint and immediate close
    let (mut ws_bad_ver, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let bad_ver = serde_json::to_string(&ClientFrame::Auth {
        token: test_token(),
        protocol_version: PROTOCOL_VERSION + 99,
        client: "coach-composer".into(),
    })
    .unwrap();
    ws_bad_ver.send(Message::Text(bad_ver.into())).await.unwrap();

    let reply = ws_bad_ver.next().await.unwrap().unwrap();
    let parsed: ServerFrame = serde_json::from_str(&reply.into_text().unwrap()).unwrap();
    match parsed {
        ServerFrame::AuthError { code, message } => {
            assert_eq!(code, AuthErrorCode::ProtocolMismatch);
            assert!(
                message.contains("herdr-coach sync"),
                "message should instruct user to run herdr-coach sync: {message}"
            );
        }
        other => panic!("expected protocol_mismatch, got {other:?}"),
    }

    // 4. Silent unauthenticated client closes after auth_timeout
    let (mut ws_silent, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let res = tokio::time::timeout(Duration::from_secs(2), ws_silent.next())
        .await
        .expect("silent client must time out and close");
    assert!(
        matches!(res, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "expected close on auth timeout, got {res:?}"
    );

    let _ = ws_ok.close(None).await;
    server.handle.abort();
}

#[tokio::test]
async fn broadcasts_status_update_to_multiple_authenticated_windows_and_persists_state() {
    let dir = TempDir::new().unwrap();
    let server = start_server(&dir, Duration::from_secs(5), Duration::from_secs(10)).await;
    let url = format!("ws://{}", server.addr);

    let (mut ws1, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let (mut ws2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let (mut ws_unauth, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

    let auth = serde_json::to_string(&ClientFrame::Auth {
        token: test_token(),
        protocol_version: PROTOCOL_VERSION,
        client: "coach-composer".into(),
    })
    .unwrap();
    ws1.send(Message::Text(auth.clone().into())).await.unwrap();
    ws2.send(Message::Text(auth.into())).await.unwrap();
    let _ = ws1.next().await.unwrap().unwrap();
    let _ = ws2.next().await.unwrap().unwrap();

    // Window 1 toggles lookup_paused and updates expanded_height_px
    let update = serde_json::to_string(&ClientFrame::StateUpdate {
        lookup_paused: Some(true),
        expanded_height_px: Some(260),
    })
    .unwrap();
    ws1.send(Message::Text(update.into())).await.unwrap();

    for (idx, ws) in [&mut ws1, &mut ws2].into_iter().enumerate() {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("authenticated window must receive status.update")
            .unwrap()
            .unwrap();
        let frame: ServerFrame = serde_json::from_str(&msg.into_text().unwrap()).unwrap();
        match frame {
            ServerFrame::StatusUpdate { lookup_paused, .. } => {
                assert!(lookup_paused, "window {idx} must see lookup_paused=true");
            }
            other => panic!("window {idx} expected status.update, got {other:?}"),
        }
    }

    // Unauthenticated client must NOT receive status.update
    let unauth_recv = tokio::time::timeout(Duration::from_millis(100), ws_unauth.next()).await;
    assert!(
        unauth_recv.is_err(),
        "unauthenticated client must not receive broadcast"
    );

    // Persisted state.json carries the updated values
    let raw_state = std::fs::read_to_string(dir.path().join("state.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&raw_state).unwrap();
    assert_eq!(json["lookup_paused"], true);
    assert_eq!(json["expanded_height_px"], 260);

    let _ = ws1.close(None).await;
    let _ = ws2.close(None).await;
    server.handle.abort();
}

#[tokio::test]
async fn exits_cleanly_after_idle_grace_once_all_authenticated_clients_disconnect() {
    let dir = TempDir::new().unwrap();
    let server = start_server(&dir, Duration::from_secs(5), Duration::from_millis(250)).await;
    let url = format!("ws://{}", server.addr);

    let (mut ws1, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let auth = serde_json::to_string(&ClientFrame::Auth {
        token: test_token(),
        protocol_version: PROTOCOL_VERSION,
        client: "coach-composer".into(),
    })
    .unwrap();
    ws1.send(Message::Text(auth.clone().into())).await.unwrap();
    let _ = ws1.next().await.unwrap().unwrap();

    // Wait longer than idle_grace while connected: server must stay alive
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(!server.handle.is_finished(), "server must stay alive while client is connected");

    // Disconnect client 1, then reconnect client 2 before idle_grace expires -> cancels shutdown
    ws1.close(None).await.unwrap();
    drop(ws1);
    tokio::time::sleep(Duration::from_millis(100)).await;

    let (mut ws2, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws2.send(Message::Text(auth.into())).await.unwrap();
    let _ = ws2.next().await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !server.handle.is_finished(),
        "reconnecting within idle grace must cancel idle shutdown"
    );

    // Now disconnect last client and verify server exits cleanly after idle_grace
    ws2.close(None).await.unwrap();
    drop(ws2);

    let result = tokio::time::timeout(Duration::from_secs(2), server.handle)
        .await
        .expect("server must exit after idle grace elapses")
        .expect("server task must not panic");
    assert!(result.is_ok(), "server must exit cleanly: {result:?}");
}

#[tokio::test]
async fn brief_probe_connect_disconnect_refreshes_idle_grace_window() {
    let dir = TempDir::new().unwrap();
    let server = start_server(&dir, Duration::from_secs(5), Duration::from_millis(250)).await;
    let url = format!("ws://{}", server.addr);

    // Wait 180ms into the initial 250ms idle window (only ~70ms remaining).
    tokio::time::sleep(Duration::from_millis(180)).await;

    // A brief probe client (like warm `herdr-coach ensure`) connects, authenticates,
    // and disconnects immediately. This MUST refresh the full 250ms idle grace window.
    let (mut probe, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let auth = serde_json::to_string(&ClientFrame::Auth {
        token: test_token(),
        protocol_version: PROTOCOL_VERSION,
        client: "herdr-coach-ensure".into(),
    })
    .unwrap();
    probe.send(Message::Text(auth.into())).await.unwrap();
    let _ = probe.next().await.unwrap().unwrap();
    probe.close(None).await.unwrap();
    drop(probe);

    // 140ms later: past the original 250ms boot deadline (180 + 140 = 320ms),
    // but still well inside the refreshed 250ms window after probe disconnect.
    tokio::time::sleep(Duration::from_millis(140)).await;
    assert!(
        !server.handle.is_finished(),
        "brief authenticated connect/disconnect must refresh idle grace instead of exiting on stale deadline"
    );

    // After the refreshed 250ms grace finishes, server exits cleanly.
    let result = tokio::time::timeout(Duration::from_secs(2), server.handle)
        .await
        .expect("server must exit once refreshed idle grace elapses")
        .expect("server task must not panic");
    assert!(result.is_ok());
}
