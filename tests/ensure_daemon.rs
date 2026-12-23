use futures_util::{SinkExt, StreamExt};
use herdr_coach::assets::PROTOCOL_VERSION;
use herdr_coach::config::{resolve_app_home_from, resolve_coach_home_from};
use herdr_coach::ws::protocol::{ClientFrame, DaemonHealth, ServerFrame};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_herdr-coach"))
}

#[test]
fn resolves_app_home_and_coach_home_with_strict_precedence() {
    let app = resolve_app_home_from(
        Some(OsStr::new("/override/app")),
        Some(OsStr::new("/xdg")),
        Some(OsStr::new("/home/u")),
    )
    .unwrap();
    assert_eq!(app, PathBuf::from("/override/app"));

    // Empty override falls through to XDG_CONFIG_HOME
    let app_xdg = resolve_app_home_from(
        Some(OsStr::new("")),
        Some(OsStr::new("/xdg")),
        Some(OsStr::new("/home/u")),
    )
    .unwrap();
    assert_eq!(app_xdg, PathBuf::from("/xdg/herdr-app"));

    // Missing XDG falls through to <home>/.config/herdr-app
    let app_home = resolve_app_home_from(None, None, Some(OsStr::new("/home/u"))).unwrap();
    assert_eq!(app_home, PathBuf::from("/home/u/.config/herdr-app"));

    // Same precedence for coach home
    let coach = resolve_coach_home_from(
        Some(OsStr::new("/override/coach")),
        Some(OsStr::new("/xdg")),
        Some(OsStr::new("/home/u")),
    )
    .unwrap();
    assert_eq!(coach, PathBuf::from("/override/coach"));

    let coach_xdg =
        resolve_coach_home_from(None, Some(OsStr::new("/xdg")), Some(OsStr::new("/home/u")))
            .unwrap();
    assert_eq!(coach_xdg, PathBuf::from("/xdg/herdr-coach"));

    let coach_default = resolve_coach_home_from(None, None, Some(OsStr::new("/home/u"))).unwrap();
    assert_eq!(coach_default, PathBuf::from("/home/u/.config/herdr-coach"));
}

#[tokio::test]
async fn ensure_spawns_detached_daemon_writes_private_runtime_reuses_warm_and_exits_idle() {
    let coach_home = TempDir::new().unwrap();
    // Keep ensure lifecycle test hermetic regardless of whether host `agy` is installed.
    std::fs::write(
        coach_home.path().join("config.toml"),
        "[coach]\nbackend = \"ollama\"\n",
    )
    .unwrap();

    // Cold ensure with piped stdout/stderr: MUST return promptly without hanging on daemon stdio!
    let t0 = Instant::now();
    let cold_out = Command::new(bin_path())
        .args(["ensure", "--idle-grace-ms", "600"])
        .env("HERDR_COACH_HOME", coach_home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run cold ensure");
    let cold_elapsed = t0.elapsed();

    assert!(
        cold_out.status.success(),
        "cold ensure failed: stdout={} stderr={}",
        String::from_utf8_lossy(&cold_out.stdout),
        String::from_utf8_lossy(&cold_out.stderr)
    );
    assert!(
        cold_elapsed < Duration::from_secs(3),
        "cold ensure appeared to hang on child stdio: {cold_elapsed:?}"
    );

    let cold_json: serde_json::Value =
        serde_json::from_slice(&cold_out.stdout).expect("ensure stdout must be valid JSON");
    let port = cold_json["port"].as_u64().expect("port number") as u16;
    let token = cold_json["token"].as_str().expect("token string").to_string();
    assert_eq!(cold_json["protocol_version"].as_u64(), Some(PROTOCOL_VERSION as u64));
    assert_eq!(token.len(), 64, "token must be 256-bit (64 hex chars)");
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()));

    // runtime.json must exist and be 0600 on Unix
    let runtime_path = coach_home.path().join("runtime.json");
    assert!(runtime_path.exists(), "runtime.json must exist");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&runtime_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "runtime.json must have 0600 permissions on Unix");
    }
    let rt_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&runtime_path).unwrap()).unwrap();
    assert_eq!(rt_json["port"].as_u64(), Some(port as u64));
    assert_eq!(rt_json["token"].as_str(), Some(token.as_str()));
    assert_eq!(rt_json["protocol_version"].as_u64(), Some(PROTOCOL_VERSION as u64));
    let daemon_pid = rt_json["pid"].as_u64().expect("pid in runtime.json");
    assert!(daemon_pid > 0);

    // Warm ensure reuses the exact same daemon (same port, token, pid)
    let warm_out = Command::new(bin_path())
        .args(["ensure", "--idle-grace-ms", "600"])
        .env("HERDR_COACH_HOME", coach_home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run warm ensure");
    assert!(warm_out.status.success());
    let warm_json: serde_json::Value = serde_json::from_slice(&warm_out.stdout).unwrap();
    assert_eq!(warm_json["port"].as_u64(), Some(port as u64));
    assert_eq!(warm_json["token"].as_str(), Some(token.as_str()));

    // Connect a real WS client to the detached daemon and authenticate
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
        .await
        .expect("connect to detached daemon");
    let auth = serde_json::to_string(&ClientFrame::Auth {
        token: token.clone(),
        protocol_version: PROTOCOL_VERSION,
        client: "coach-composer".into(),
    })
    .unwrap();
    ws.send(Message::Text(auth.into())).await.unwrap();
    let msg = ws.next().await.unwrap().unwrap();
    let frame: ServerFrame = serde_json::from_str(&msg.into_text().unwrap()).unwrap();
    match frame {
        ServerFrame::AuthOk { status, .. } => assert_eq!(status.health, DaemonHealth::Ready),
        other => panic!("expected auth.ok from detached daemon, got {other:?}"),
    }

    // Disconnect client -> daemon should exit cleanly after 600ms idle grace and remove runtime.json
    ws.close(None).await.unwrap();
    drop(ws);

    let deadline = Instant::now() + Duration::from_secs(4);
    while runtime_path.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !runtime_path.exists(),
        "detached daemon should clean up runtime.json on idle exit"
    );
}
