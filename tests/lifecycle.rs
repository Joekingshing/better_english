use futures_util::{SinkExt, StreamExt};
use herdr_coach::assets::PROTOCOL_VERSION;
use herdr_coach::ws::protocol::{ClientFrame, ServerFrame};
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_herdr-coach"))
}

#[cfg(unix)]
fn sample_main_layout(extra_field: &str) -> String {
    format!(
        r#"{{
  "id": "root",
  "type": "row",
  "upstream_marker": "{extra_field}",
  "children": [
    {{
      "id": "sheet",
      "type": "row",
      "children": [
        {{
          "id": "main",
          "type": "block",
          "background": "border",
          "content": {{ "tab": "active" }}
        }}
      ]
    }}
  ]
}}"#
    )
}

#[cfg(unix)]
fn write_fake_herdr_app(dir: &Path, name: &str, script_body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{script_body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[cfg(unix)]
#[tokio::test]
async fn slice1_auto_sync_on_herdr_upgrade_vs_edited_layout_badge_and_explicit_sync_backup() {
    let sandbox = TempDir::new().unwrap();
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    let bin_dir = sandbox.path().join("fake-bin");
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::create_dir_all(&coach_home).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();

    // Use keyless ollama config so daemon startup is hermetic and fast.
    std::fs::write(
        coach_home.join("config.toml"),
        "[coach]\nbackend = \"ollama\"\n",
    )
    .unwrap();
    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout("v0.1.21")).unwrap();

    let version_file = sandbox.path().join("herdr-version.txt");
    let check_log = sandbox.path().join("check.log");
    std::fs::write(&version_file, "0.1.21\n").unwrap();

    let fake_herdr = write_fake_herdr_app(
        &bin_dir,
        "herdr-app",
        &format!(
            r#"case "$1" in
  --version)
    echo "herdr-app $(cat "{}")"
    exit 0
    ;;
  check)
    echo "$2" >> "{}"
    exit 0
    ;;
  *)
    exit 1
    ;;
esac"#,
            version_file.display(),
            check_log.display()
        ),
    );

    // 1. Install records synced_herdr_version and main_coach_hash in state.json
    let out = Command::new(bin_path())
        .args(["install", "--no-keys"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .output()
        .expect("run install");
    assert!(
        out.status.success(),
        "install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let state: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(coach_home.join("state.json")).unwrap())
            .unwrap();
    assert_eq!(state["synced_herdr_version"].as_str(), Some("0.1.21"));
    let hash_v21 = state["main_coach_hash"].as_str().unwrap().to_string();
    assert_eq!(hash_v21.len(), 64);

    // 2. Herdr upgrades to 0.1.22 with updated main.json while main-coach.json is UNEDITED
    std::fs::write(&version_file, "0.1.22\n").unwrap();
    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout("v0.1.22")).unwrap();

    let ensure_v22 = Command::new(bin_path())
        .args(["ensure", "--idle-grace-ms", "600"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("HERDR_COACH_DISABLE_UPDATE_CHECK", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run ensure after unedited upgrade");
    assert!(
        ensure_v22.status.success(),
        "ensure failed: {}",
        String::from_utf8_lossy(&ensure_v22.stderr)
    );

    // main-coach.json MUST have been silently regenerated with v0.1.22 upstream marker
    let regenerated = std::fs::read_to_string(app_home.join("layouts/main-coach.json")).unwrap();
    assert!(
        regenerated.contains("v0.1.22"),
        "expected silently regenerated main-coach.json to include v0.1.22 marker, got:\n{regenerated}"
    );
    let state_v22: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(coach_home.join("state.json")).unwrap())
            .unwrap();
    assert_eq!(state_v22["synced_herdr_version"].as_str(), Some("0.1.22"));
    assert_ne!(state_v22["main_coach_hash"].as_str(), Some(hash_v21.as_str()));

    // Connect over WS and verify NO sync-needed badge is emitted
    let info_v22: serde_json::Value = serde_json::from_slice(&ensure_v22.stdout).unwrap();
    let port = info_v22["port"].as_u64().unwrap() as u16;
    let token = info_v22["token"].as_str().unwrap().to_string();
    {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
            .await
            .unwrap();
        let auth = serde_json::to_string(&ClientFrame::Auth {
            token: token.clone(),
            protocol_version: PROTOCOL_VERSION,
            client: "coach-composer".into(),
        })
        .unwrap();
        ws.send(Message::Text(auth.into())).await.unwrap();
        let frame: ServerFrame =
            serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        match frame {
            ServerFrame::AuthOk { status, .. } => {
                assert!(
                    !status.badges.iter().any(|b| b.contains("sync needed")),
                    "unedited auto-sync must not emit sync-needed badge: {:?}",
                    status.badges
                );
            }
            other => panic!("expected auth.ok, got {other:?}"),
        }
        let _ = ws.close(None).await;
    }

    // 3. User manually edits main-coach.json, then Herdr restarts after upgrading to 0.1.23
    let _ = herdr_coach::daemon::stop_running_daemon(&coach_home).await;
    let user_edited = r#"{"id":"root","user_custom_edit":true,"children":[]}"#;
    std::fs::write(app_home.join("layouts/main-coach.json"), user_edited).unwrap();
    std::fs::write(&version_file, "0.1.23\n").unwrap();
    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout("v0.1.23")).unwrap();

    let ensure_v23 = Command::new(bin_path())
        .args(["ensure", "--idle-grace-ms", "600"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("HERDR_COACH_DISABLE_UPDATE_CHECK", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run ensure after edited upgrade");
    assert!(ensure_v23.status.success());

    // User's manually edited main-coach.json MUST remain untouched!
    assert_eq!(
        std::fs::read_to_string(app_home.join("layouts/main-coach.json")).unwrap(),
        user_edited
    );

    // Connect over WS and verify "Herdr updated — sync needed" rail badge IS emitted
    let info_v23: serde_json::Value = serde_json::from_slice(&ensure_v23.stdout).unwrap();
    let port23 = info_v23["port"].as_u64().unwrap() as u16;
    let token23 = info_v23["token"].as_str().unwrap().to_string();
    {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port23}"))
            .await
            .unwrap();
        let auth = serde_json::to_string(&ClientFrame::Auth {
            token: token23.clone(),
            protocol_version: PROTOCOL_VERSION,
            client: "coach-composer".into(),
        })
        .unwrap();
        ws.send(Message::Text(auth.into())).await.unwrap();
        let frame: ServerFrame =
            serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        match frame {
            ServerFrame::AuthOk { status, .. } => {
                assert!(
                    status
                        .badges
                        .contains(&"Herdr updated — sync needed".to_string()),
                    "edited main-coach on Herdr upgrade must emit rail badge, got: {:?}",
                    status.badges
                );
            }
            other => panic!("expected auth.ok, got {other:?}"),
        }
        let _ = ws.close(None).await;
    }

    // 4. Explicit `herdr-coach sync` backs up edited layout to main-coach.bak-<timestamp>,
    //    regenerates main-coach.json with v0.1.23, runs herdr-app check, and clears the badge.
    std::fs::write(&check_log, "").unwrap();
    let sync_out = Command::new(bin_path())
        .args(["sync"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .output()
        .expect("run sync");
    assert!(
        sync_out.status.success(),
        "sync failed: stdout={} stderr={}",
        String::from_utf8_lossy(&sync_out.stdout),
        String::from_utf8_lossy(&sync_out.stderr)
    );

    let backups: Vec<PathBuf> = std::fs::read_dir(app_home.join("layouts"))
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("main-coach.bak-"))
        })
        .collect();
    assert_eq!(backups.len(), 1, "expected exactly one main-coach.bak-<timestamp> backup");
    assert_eq!(std::fs::read_to_string(&backups[0]).unwrap(), user_edited);

    let synced_layout = std::fs::read_to_string(app_home.join("layouts/main-coach.json")).unwrap();
    assert!(synced_layout.contains("v0.1.23"));

    let sync_checks = std::fs::read_to_string(&check_log).unwrap();
    assert!(sync_checks.contains("coach-composer"));
    assert!(sync_checks.contains("coach-lookup"));

    let state_v23: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(coach_home.join("state.json")).unwrap())
            .unwrap();
    assert_eq!(state_v23["synced_herdr_version"].as_str(), Some("0.1.23"));

    // Verify badge is cleared on next WS auth
    let ensure_after_sync = Command::new(bin_path())
        .args(["ensure", "--idle-grace-ms", "600"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("HERDR_COACH_DISABLE_UPDATE_CHECK", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run ensure after sync");
    assert!(ensure_after_sync.status.success());
    let info_after: serde_json::Value = serde_json::from_slice(&ensure_after_sync.stdout).unwrap();
    let port_after = info_after["port"].as_u64().unwrap() as u16;
    let token_after = info_after["token"].as_str().unwrap().to_string();
    {
        let (mut ws, _) =
            tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port_after}"))
                .await
                .unwrap();
        let auth = serde_json::to_string(&ClientFrame::Auth {
            token: token_after,
            protocol_version: PROTOCOL_VERSION,
            client: "coach-composer".into(),
        })
        .unwrap();
        ws.send(Message::Text(auth.into())).await.unwrap();
        let frame: ServerFrame =
            serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        match frame {
            ServerFrame::AuthOk { status, .. } => {
                assert!(
                    !status.badges.iter().any(|b| b.contains("sync needed")),
                    "sync badge should be cleared after sync, got: {:?}",
                    status.badges
                );
            }
            other => panic!("expected auth.ok, got {other:?}"),
        }
        let _ = ws.close(None).await;
    }
}

#[cfg(unix)]
#[test]
fn slice2_consent_gated_keys_json_interactive_non_interactive_conflicts_and_layout_switch() {
    let sandbox = TempDir::new().unwrap();
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    let bin_dir = sandbox.path().join("fake-bin");
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::create_dir_all(&coach_home).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();

    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout("v0.1.21")).unwrap();
    let initial_keys = r#"{
  "global": {
    "cmd-t": "tab.new"
  }
}
"#;
    std::fs::write(app_home.join("keys.json"), initial_keys).unwrap();

    let switch_log = sandbox.path().join("switch.log");
    let fake_herdr = write_fake_herdr_app(
        &bin_dir,
        "herdr-app",
        &format!(
            r#"case "$1" in
  --version)
    echo "herdr-app 0.1.21"
    exit 0
    ;;
  check)
    exit 0
    ;;
  do)
    echo "$2 $3" >> "{}"
    exit 0
    ;;
  *)
    exit 1
    ;;
esac"#,
            switch_log.display()
        ),
    );

    let expected_key = if cfg!(target_os = "macos") {
        "cmd-j"
    } else {
        "ctrl-shift-j"
    };

    // 1. Non-interactive install WITHOUT --keys (even with --yes) skips keys.json & prints Ctrl+Shift+L hint when Herdr not running
    let out_noninteractive = Command::new(bin_path())
        .args(["install", "--yes"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .stdin(Stdio::null())
        .output()
        .expect("run non-interactive install");
    assert!(
        out_noninteractive.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out_noninteractive.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(app_home.join("keys.json")).unwrap(),
        initial_keys,
        "non-interactive install without --keys must leave keys.json untouched"
    );
    let stdout_ni = String::from_utf8_lossy(&out_noninteractive.stdout);
    assert!(
        stdout_ni.contains("Ctrl+Shift+L"),
        "when Herdr is not running, install must print Ctrl+Shift+L hint, got:\n{stdout_ni}"
    );
    assert!(!switch_log.exists(), "must not call layout.switch when Herdr is not running");

    // 2. Interactive install explains freezing future Herdr default shortcuts, defaults YES on Enter, backs up keys.json, and adds toggle binding
    let mut child = Command::new(bin_path())
        .args(["install"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("HERDR_COACH_FORCE_INTERACTIVE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn interactive install");
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        // Empty line accepts default-yes prompt
        stdin.write_all(b"\n").unwrap();
    }
    let out_interactive = child.wait_with_output().unwrap();
    assert!(
        out_interactive.status.success(),
        "interactive install failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out_interactive.stdout),
        String::from_utf8_lossy(&out_interactive.stderr)
    );
    let combined_interactive = format!(
        "{}{}",
        String::from_utf8_lossy(&out_interactive.stdout),
        String::from_utf8_lossy(&out_interactive.stderr)
    );
    assert!(
        combined_interactive.to_lowercase().contains("freeze")
            || combined_interactive.to_lowercase().contains("freezes"),
        "interactive install must explain that editing keys.json freezes future Herdr default shortcuts, got:\n{combined_interactive}"
    );

    let keys_after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(app_home.join("keys.json")).unwrap())
            .unwrap();
    assert_eq!(
        keys_after["global"][expected_key].as_str(),
        Some("coach-composer.toggle")
    );
    assert_eq!(keys_after["global"]["cmd-t"].as_str(), Some("tab.new"));

    let key_backups: Vec<PathBuf> = std::fs::read_dir(&app_home)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("keys.json.bak-"))
        })
        .collect();
    assert_eq!(key_backups.len(), 1, "expected backup of keys.json before writing");
    assert_eq!(std::fs::read_to_string(&key_backups[0]).unwrap(), initial_keys);

    // 3. Conflicting binding in keys.json:
    //    (a) Interactive decline keeps existing binding untouched
    let conflicting_keys = format!(
        "{{\n  \"global\": {{\n    \"{expected_key}\": \"user.custom_action\"\n  }}\n}}\n"
    );
    std::fs::write(app_home.join("keys.json"), &conflicting_keys).unwrap();

    let mut child_decline = Command::new(bin_path())
        .args(["install"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("HERDR_COACH_FORCE_INTERACTIVE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        // 'y' for adding keys, 'n' for overwriting conflict
        child_decline.stdin.as_mut().unwrap().write_all(b"y\nn\n").unwrap();
    }
    let out_decline = child_decline.wait_with_output().unwrap();
    assert!(out_decline.status.success());
    let keys_declined: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(app_home.join("keys.json")).unwrap())
            .unwrap();
    assert_eq!(
        keys_declined["global"][expected_key].as_str(),
        Some("user.custom_action"),
        "declining conflict prompt must keep user's existing binding"
    );

    //    (b) Non-interactive --keys without --yes preserves conflict
    let out_ni_conflict = Command::new(bin_path())
        .args(["install", "--keys"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out_ni_conflict.status.success());
    let keys_ni_conflict: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(app_home.join("keys.json")).unwrap())
            .unwrap();
    assert_eq!(
        keys_ni_conflict["global"][expected_key].as_str(),
        Some("user.custom_action"),
        "non-interactive --keys without --yes must not silently clobber conflicting binding"
    );

    //    (c) Non-interactive --keys --yes overwrites conflict & calls layout.switch when Herdr socket exists
    std::fs::write(app_home.join("herdr-app.sock"), "").unwrap();
    let out_keys_yes = Command::new(bin_path())
        .args(["install", "--keys", "--yes"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out_keys_yes.status.success());
    let keys_overwritten: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(app_home.join("keys.json")).unwrap())
            .unwrap();
    assert_eq!(
        keys_overwritten["global"][expected_key].as_str(),
        Some("coach-composer.toggle")
    );
    let switches = std::fs::read_to_string(&switch_log).unwrap();
    assert!(
        switches.contains(r#"layout.switch {"name":"main-coach"}"#),
        "expected layout.switch call when Herdr is running, got: {switches}"
    );
}

async fn spawn_http_stub(
    handler: impl Fn(String) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind local http stub");
    let addr = listener.local_addr().unwrap();
    let handler = std::sync::Arc::new(handler);
    let handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let h = std::sync::Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let (status, content_type, body) = h(req);
                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    404 => "Not Found",
                    _ => "Error",
                };
                let header = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), handle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice3_daemon_daily_release_check_rate_limited_and_emits_update_badge() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_cb = Arc::clone(&hits);
    let (base_url, stub_handle) = spawn_http_stub(move |_req| {
        hits_cb.fetch_add(1, Ordering::SeqCst);
        let body = serde_json::json!({
            "tag_name": "v9.9.9",
            "assets": []
        })
        .to_string()
        .into_bytes();
        (200, "application/json", body)
    })
    .await;

    let coach_home = TempDir::new().unwrap();
    std::fs::write(
        coach_home.path().join("config.toml"),
        "[coach]\nbackend = \"ollama\"\n",
    )
    .unwrap();

    // 1. First daemon boot: triggers background check against releases stub, updates last_update_check_at,
    //    and broadcasts "herdr-coach update available" rail badge.
    let releases_url = format!("{base_url}/releases/latest");
    let ensure1 = Command::new(bin_path())
        .args(["ensure", "--idle-grace-ms", "400"])
        .env("HERDR_COACH_HOME", coach_home.path())
        .env("HERDR_COACH_RELEASES_API_URL", &releases_url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run ensure 1");
    assert!(ensure1.status.success());
    let info1: serde_json::Value = serde_json::from_slice(&ensure1.stdout).unwrap();
    let port1 = info1["port"].as_u64().unwrap() as u16;
    let token1 = info1["token"].as_str().unwrap().to_string();

    {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port1}"))
            .await
            .unwrap();
        let auth = serde_json::to_string(&ClientFrame::Auth {
            token: token1,
            protocol_version: PROTOCOL_VERSION,
            client: "coach-composer".into(),
        })
        .unwrap();
        ws.send(Message::Text(auth.into())).await.unwrap();

        let mut saw_update_badge = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), ws.next()).await {
                Ok(Some(Ok(msg))) => {
                    let text = msg.into_text().unwrap();
                    let frame: ServerFrame = serde_json::from_str(&text).unwrap();
                    let badges = match frame {
                        ServerFrame::AuthOk { status, .. } => status.badges,
                        ServerFrame::StatusUpdate { badges, .. } => badges,
                        _ => Vec::new(),
                    };
                    if badges.contains(&"herdr-coach update available".to_string()) {
                        saw_update_badge = true;
                        break;
                    }
                }
                _ => continue,
            }
        }
        assert!(
            saw_update_badge,
            "daemon must surface \"herdr-coach update available\" rail badge"
        );
        let _ = ws.close(None).await;
    }

    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "expected exactly 1 GitHub Releases check on first boot"
    );

    let state: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(coach_home.path().join("state.json")).unwrap(),
    )
    .unwrap();
    assert!(
        state["last_update_check_at"].as_u64().is_some_and(|t| t > 0),
        "state.json must record last_update_check_at, got: {state}"
    );

    // Wait for first daemon to exit on idle grace
    let runtime_path = coach_home.path().join("runtime.json");
    let wait_deadline = Instant::now() + Duration::from_secs(4);
    while runtime_path.exists() && Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 2. Second daemon boot within 24h: MUST NOT hit GitHub Releases again (<= 1 / 24h),
    //    but MUST still surface the cached "herdr-coach update available" rail badge!
    let ensure2 = Command::new(bin_path())
        .args(["ensure", "--idle-grace-ms", "400"])
        .env("HERDR_COACH_HOME", coach_home.path())
        .env("HERDR_COACH_RELEASES_API_URL", &releases_url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run ensure 2");
    assert!(ensure2.status.success());
    let info2: serde_json::Value = serde_json::from_slice(&ensure2.stdout).unwrap();
    let port2 = info2["port"].as_u64().unwrap() as u16;
    let token2 = info2["token"].as_str().unwrap().to_string();

    {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port2}"))
            .await
            .unwrap();
        let auth = serde_json::to_string(&ClientFrame::Auth {
            token: token2,
            protocol_version: PROTOCOL_VERSION,
            client: "coach-composer".into(),
        })
        .unwrap();
        ws.send(Message::Text(auth.into())).await.unwrap();
        let frame: ServerFrame =
            serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        match frame {
            ServerFrame::AuthOk { status, .. } => {
                assert!(
                    status
                        .badges
                        .contains(&"herdr-coach update available".to_string()),
                    "second boot within 24h must still surface cached update badge: {:?}",
                    status.badges
                );
            }
            other => panic!("expected auth.ok, got {other:?}"),
        }
        let _ = ws.close(None).await;
    }

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "daily update check must run at most once per 24h"
    );

    stub_handle.abort();
}

#[cfg(unix)]
fn current_target_triple() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "x86_64-apple-darwin"
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        "x86_64-pc-windows-msvc"
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        "x86_64-unknown-linux-gnu"
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-unknown-linux-gnu"
    } else {
        "unknown-target"
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice4_self_update_verifies_sha256sums_replaces_atomically_runs_sync_and_detects_homebrew() {
    use herdr_coach::herdr::layout::sha256_hex;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let sandbox = TempDir::new().unwrap();
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    let script_bin_dir = sandbox.path().join("script-bin");
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::create_dir_all(&coach_home).unwrap();
    std::fs::create_dir_all(&script_bin_dir).unwrap();
    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout("v0.1.21")).unwrap();

    // Copy real compiled binary into sandbox so update can safely self-replace it
    let target_bin = script_bin_dir.join("herdr-coach");
    std::fs::copy(bin_path(), &target_bin).unwrap();
    std::fs::set_permissions(&target_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let original_size = std::fs::metadata(&target_bin).unwrap().len();

    // New release artifact: a small executable script that records `sync` invocation
    let sync_marker = sandbox.path().join("updated-sync-called.txt");
    let new_artifact_bytes = format!(
        "#!/bin/sh\necho \"NEW_BIN_CALLED:$*\" > \"{}\"\nexit 0\n",
        sync_marker.display()
    )
    .into_bytes();
    let good_sha = sha256_hex(&new_artifact_bytes);
    let bad_sha = "0".repeat(64);

    let triple = current_target_triple();
    let asset_name = format!("herdr-coach-v9.9.9-{triple}");
    let serve_bad_checksum = Arc::new(AtomicBool::new(true));

    let serve_bad_cb = Arc::clone(&serve_bad_checksum);
    let asset_name_cb = asset_name.clone();
    let artifact_cb = new_artifact_bytes.clone();
    let good_sha_cb = good_sha.clone();
    let bad_sha_cb = bad_sha.clone();

    let (base_url, stub_handle) = spawn_http_stub(move |req| {
        let first_line = req.lines().next().unwrap_or("");
        let path = first_line.split_whitespace().nth(1).unwrap_or("/");
        if path == "/releases/latest" {
            let host_header = req
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("host:"))
                .and_then(|l| l.split_once(':'))
                .map(|(_, v)| v.trim().to_string())
                .unwrap_or_else(|| "127.0.0.1".to_string());
            let body = serde_json::json!({
                "tag_name": "v9.9.9",
                "assets": [
                    {
                        "name": asset_name_cb,
                        "browser_download_url": format!("http://{host_header}/download/{asset_name_cb}")
                    },
                    {
                        "name": "SHA256SUMS",
                        "browser_download_url": format!("http://{host_header}/download/SHA256SUMS")
                    }
                ]
            })
            .to_string()
            .into_bytes();
            (200, "application/json", body)
        } else if path == "/download/SHA256SUMS" {
            let hash = if serve_bad_cb.load(Ordering::SeqCst) {
                &bad_sha_cb
            } else {
                &good_sha_cb
            };
            let body = format!("{hash}  {asset_name_cb}\n").into_bytes();
            (200, "text/plain", body)
        } else if path == format!("/download/{asset_name_cb}") {
            (200, "application/octet-stream", artifact_cb.clone())
        } else {
            (404, "text/plain", b"not found".to_vec())
        }
    })
    .await;

    let releases_url = format!("{base_url}/releases/latest");

    // 1. Bad SHA256SUMS MUST fail and leave binary completely untouched
    let bad_out = Command::new(&target_bin)
        .args(["update"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_COACH_RELEASES_API_URL", &releases_url)
        .output()
        .expect("run update with bad checksum");
    assert!(
        !bad_out.status.success(),
        "update must fail on SHA256SUMS mismatch"
    );
    let bad_err = String::from_utf8_lossy(&bad_out.stderr);
    assert!(
        bad_err.to_lowercase().contains("sha256") || bad_err.to_lowercase().contains("checksum"),
        "error should mention SHA256 checksum mismatch, got: {bad_err}"
    );
    assert_eq!(
        std::fs::metadata(&target_bin).unwrap().len(),
        original_size,
        "binary must remain untouched after failed checksum verification"
    );
    assert!(!sync_marker.exists());

    // 2. Valid SHA256SUMS atomically replaces binary and automatically executes `<new-bin> sync`
    serve_bad_checksum.store(false, Ordering::SeqCst);
    let ok_out = Command::new(&target_bin)
        .args(["update"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_COACH_RELEASES_API_URL", &releases_url)
        .output()
        .expect("run update with valid checksum");
    assert!(
        ok_out.status.success(),
        "update failed: stdout={} stderr={}",
        String::from_utf8_lossy(&ok_out.stdout),
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert_eq!(
        std::fs::read(&target_bin).unwrap(),
        new_artifact_bytes,
        "binary must be atomically replaced with verified release artifact"
    );
    assert_eq!(
        std::fs::read_to_string(&sync_marker).unwrap().trim(),
        "NEW_BIN_CALLED:sync",
        "update must automatically invoke `herdr-coach sync` on the updated binary"
    );

    // 3. Homebrew install advises `brew upgrade herdr-coach` without modifying the binary
    let brew_bin_dir = sandbox.path().join("Cellar/herdr-coach/0.1.0/bin");
    std::fs::create_dir_all(&brew_bin_dir).unwrap();
    let brew_bin = brew_bin_dir.join("herdr-coach");
    std::fs::copy(bin_path(), &brew_bin).unwrap();
    std::fs::set_permissions(&brew_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let brew_out = Command::new(&brew_bin)
        .args(["update"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_COACH_RELEASES_API_URL", &releases_url)
        .output()
        .expect("run update on homebrew binary");
    assert!(brew_out.status.success());
    let brew_stdout = String::from_utf8_lossy(&brew_out.stdout);
    assert!(
        brew_stdout.contains("brew upgrade herdr-coach"),
        "expected brew upgrade hint for Homebrew install, got: {brew_stdout}"
    );
    assert_eq!(
        std::fs::metadata(&brew_bin).unwrap().len(),
        original_size,
        "Homebrew binary must not be overwritten by self-update"
    );

    stub_handle.abort();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slice5_doctor_zero_quota_zap_detection_stale_hint_and_live_probe() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    let completion_calls = Arc::new(AtomicUsize::new(0));
    let return_401 = Arc::new(AtomicBool::new(false));
    let calls_cb = Arc::clone(&completion_calls);
    let auth_fail_cb = Arc::clone(&return_401);

    let (base_url, stub_handle) = spawn_http_stub(move |req| {
        let first_line = req.lines().next().unwrap_or("");
        let path = first_line.split_whitespace().nth(1).unwrap_or("/");
        if path.ends_with("/models") {
            if auth_fail_cb.load(Ordering::SeqCst) {
                return (401, "application/json", br#"{"error":"invalid api key"}"#.to_vec());
            }
            return (200, "application/json", br#"{"data":[{"id":"stub-model"}]}"#.to_vec());
        }
        if path.ends_with("/chat/completions") {
            calls_cb.fetch_add(1, Ordering::SeqCst);
            if auth_fail_cb.load(Ordering::SeqCst) {
                return (401, "application/json", br#"{"error":"unauthorized"}"#.to_vec());
            }
            let payload = serde_json::json!({
                "kind": "word",
                "headword": "hello",
                "ipa": "/həˈloʊ/",
                "pos": "interj.",
                "meaning": "你好",
                "note": "",
                "glosses": []
            })
            .to_string();
            let sse = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                serde_json::json!({
                    "choices": [{
                        "delta": { "content": payload }
                    }]
                })
            );
            return (200, "text/event-stream", sse.into_bytes());
        }
        (404, "text/plain", b"not found".to_vec())
    })
    .await;

    let sandbox = TempDir::new().unwrap();
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    let bin_dir = sandbox.path().join("fake-bin");
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::create_dir_all(&coach_home).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout("v0.1.21")).unwrap();

    let fake_herdr = write_fake_herdr_app(
        &bin_dir,
        "herdr-app",
        r#"case "$1" in
  --version) echo "herdr-app 0.1.21"; exit 0 ;;
  check) exit 0 ;;
  *) exit 1 ;;
esac"#,
    );

    // Install into sandbox
    let install_out = Command::new(bin_path())
        .args(["install", "--no-keys"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .output()
        .unwrap();
    assert!(install_out.status.success());

    // Configure custom OpenAI-compat backend pointing at local HTTP stub
    let config_toml = format!(
        r#"[coach]
backend = "local-stub"

[backends.local-stub]
adapter = "openai-compat"
base_url = "{base_url}/v1"
model = "stub-model"
api_key_env = "STUB_COACH_KEY"
structured_output_mode = "json_schema"
"#
    );
    std::fs::write(coach_home.join("config.toml"), &config_toml).unwrap();

    // 1. Default zero-quota `herdr-coach doctor` succeeds and spends ZERO completion turns
    let doc_ok = Command::new(bin_path())
        .args(["doctor"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("STUB_COACH_KEY", "sk-secret-test-value-9999")
        .output()
        .expect("run doctor");
    let doc_ok_stdout = String::from_utf8_lossy(&doc_ok.stdout);
    let doc_ok_stderr = String::from_utf8_lossy(&doc_ok.stderr);
    assert!(
        doc_ok.status.success(),
        "healthy doctor must exit 0:\nstdout={doc_ok_stdout}\nstderr={doc_ok_stderr}"
    );
    assert_eq!(
        completion_calls.load(Ordering::SeqCst),
        0,
        "default doctor MUST be zero-quota (0 /chat/completions calls)"
    );
    assert!(
        !doc_ok_stdout.contains("sk-secret-test-value-9999"),
        "doctor must never leak raw secret values"
    );
    assert!(doc_ok_stdout.contains("0.1.21"));
    assert!(doc_ok_stdout.contains("main-coach"));
    assert!(doc_ok_stdout.contains("install.js"));

    // 2. `herdr-coach doctor --probe` runs minimal live turn and reports auth status + TTFT
    let probe_ok = Command::new(bin_path())
        .args(["doctor", "--probe"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("STUB_COACH_KEY", "sk-secret-test-value-9999")
        .output()
        .expect("run doctor --probe");
    let probe_stdout = String::from_utf8_lossy(&probe_ok.stdout);
    assert!(
        probe_ok.status.success(),
        "doctor --probe failed:\nstdout={probe_stdout}\nstderr={}",
        String::from_utf8_lossy(&probe_ok.stderr)
    );
    assert_eq!(completion_calls.load(Ordering::SeqCst), 1);
    assert!(
        probe_stdout.to_lowercase().contains("ttft") && probe_stdout.to_lowercase().contains("auth"),
        "doctor --probe must report auth status and TTFT, got:\n{probe_stdout}"
    );

    // 3. `herdr-coach doctor --probe` with 401 auth failure exits non-zero and reports auth failure
    return_401.store(true, Ordering::SeqCst);
    let probe_fail = Command::new(bin_path())
        .args(["doctor", "--probe"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("STUB_COACH_KEY", "sk-bad-key")
        .output()
        .expect("run doctor --probe with 401");
    assert!(!probe_fail.status.success(), "doctor --probe must fail on 401");
    let probe_fail_out = format!(
        "{}{}",
        String::from_utf8_lossy(&probe_fail.stdout),
        String::from_utf8_lossy(&probe_fail.stderr)
    );
    assert!(
        probe_fail_out.to_lowercase().contains("auth"),
        "expected auth failure detail, got:\n{probe_fail_out}"
    );
    return_401.store(false, Ordering::SeqCst);

    // 4. Stale Herdr binary missing while appHome/mods exist -> non-destructive uninstall hint
    let missing_bin = sandbox.path().join("nonexistent-herdr-app");
    let doc_stale = Command::new(bin_path())
        .args(["doctor"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &missing_bin)
        .env("STUB_COACH_KEY", "sk-secret-test-value-9999")
        .output()
        .expect("run doctor with missing herdr-app");
    assert!(!doc_stale.status.success());
    let stale_out = format!(
        "{}{}",
        String::from_utf8_lossy(&doc_stale.stdout),
        String::from_utf8_lossy(&doc_stale.stderr)
    );
    assert!(
        stale_out.contains("herdr-coach uninstall"),
        "stale Herdr check must include non-destructive uninstall hint, got:\n{stale_out}"
    );

    // 4b. Outdated Herdr (< 0.1.21) and plaintext api_key in config.toml both fail doctor
    let old_herdr = write_fake_herdr_app(
        &bin_dir,
        "herdr-app-old",
        r#"case "$1" in
  --version) echo "herdr-app 0.1.20"; exit 0 ;;
  *) exit 1 ;;
esac"#,
    );
    std::fs::write(
        coach_home.join("config.toml"),
        "[coach]\nbackend = \"deepseek\"\n[backends.deepseek]\napi_key = \"sk-plaintext\"\n",
    )
    .unwrap();
    let doc_bad = Command::new(bin_path())
        .args(["doctor"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &old_herdr)
        .output()
        .unwrap();
    assert!(!doc_bad.status.success());
    let bad_out = String::from_utf8_lossy(&doc_bad.stdout);
    assert!(
        bad_out.contains("0.1.20") && bad_out.contains("0.1.21"),
        "doctor must flag Herdr < 0.1.21, got:\n{bad_out}"
    );
    assert!(
        bad_out.to_lowercase().contains("plaintext") && !bad_out.contains("sk-plaintext"),
        "doctor must flag plaintext api_key without leaking value, got:\n{bad_out}"
    );
    std::fs::write(coach_home.join("config.toml"), &config_toml).unwrap();

    // 5. Simulate `brew uninstall --zap herdr-app` (remove <appHome> while state.json records prior install)
    std::fs::remove_dir_all(&app_home).unwrap();
    let doc_zap = Command::new(bin_path())
        .args(["doctor"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("STUB_COACH_KEY", "sk-secret-test-value-9999")
        .output()
        .expect("run doctor after zap");
    assert!(!doc_zap.status.success());
    let zap_out = format!(
        "{}{}",
        String::from_utf8_lossy(&doc_zap.stdout),
        String::from_utf8_lossy(&doc_zap.stderr)
    );
    assert!(
        zap_out.contains("brew uninstall --zap herdr-app"),
        "doctor must explicitly detect `brew uninstall --zap herdr-app`, got:\n{zap_out}"
    );

    stub_handle.abort();
}

#[cfg(unix)]
#[test]
fn slice6_uninstall_vs_purge_switches_layout_preserves_edited_prompts_keys_and_cleans_binary() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = TempDir::new().unwrap();
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    let bin_dir = sandbox.path().join("fake-bin");
    let script_bin = sandbox.path().join("local-bin/herdr-coach");
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::create_dir_all(&coach_home).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(script_bin.parent().unwrap()).unwrap();

    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout("v0.1.21")).unwrap();
    std::fs::write(
        app_home.join("keys.json"),
        r#"{"global":{"cmd-t":"tab.new"}}"#,
    )
    .unwrap();
    std::fs::write(app_home.join("herdr-app.sock"), "").unwrap();

    let switch_log = sandbox.path().join("uninstall-switch.log");
    let fake_herdr = write_fake_herdr_app(
        &bin_dir,
        "herdr-app",
        &format!(
            r#"case "$1" in
  --version) echo "herdr-app 0.1.21"; exit 0 ;;
  check) exit 0 ;;
  status) echo '{{"layout":"main-coach","errors":[]}}'; exit 0 ;;
  do) echo "$2 $3" >> "{}"; exit 0 ;;
  *) exit 1 ;;
esac"#,
            switch_log.display()
        ),
    );

    let expected_key = if cfg!(target_os = "macos") {
        "cmd-j"
    } else {
        "ctrl-shift-j"
    };

    // 1. Install with --keys --yes and seed config.toml + secrets.toml + script-installed binary
    let install_out = Command::new(bin_path())
        .args(["install", "--keys", "--yes"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .output()
        .unwrap();
    assert!(install_out.status.success());
    std::fs::write(&switch_log, "").unwrap();

    std::fs::write(coach_home.join("config.toml"), "[coach]\nbackend = \"ollama\"\n").unwrap();
    std::fs::write(coach_home.join("secrets.toml"), "[keys]\ndeepseek = \"dummy\"\n").unwrap();
    std::fs::write(&script_bin, b"#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&script_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 2. Interactive `uninstall` (WITHOUT --purge) declining keys.json removal:
    //    - switches away from active main-coach -> main
    //    - removes both mods
    //    - deletes UNEDITED main-coach.json
    //    - preserves keys.json because user answered 'n'
    //    - removes script-installed binary
    //    - RETAINS <coachHome> (config.toml & secrets.toml)
    let mut child = Command::new(bin_path())
        .args(["uninstall"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("HERDR_COACH_INSTALL_BIN", &script_bin)
        .env("HERDR_COACH_FORCE_INTERACTIVE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        child.stdin.as_mut().unwrap().write_all(b"n\n").unwrap();
    }
    let out1 = child.wait_with_output().unwrap();
    assert!(
        out1.status.success(),
        "uninstall failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );

    let switches = std::fs::read_to_string(&switch_log).unwrap();
    assert!(
        switches.contains(r#"layout.switch {"name":"main"}"#),
        "uninstall must switch Herdr away from main-coach to main, got: {switches}"
    );
    assert!(!app_home.join("mods/coach-composer").exists());
    assert!(!app_home.join("mods/coach-lookup").exists());
    assert!(
        !app_home.join("layouts/main-coach.json").exists(),
        "unedited main-coach.json must be deleted on uninstall"
    );
    let keys_kept: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(app_home.join("keys.json")).unwrap())
            .unwrap();
    assert_eq!(
        keys_kept["global"][expected_key].as_str(),
        Some("coach-composer.toggle"),
        "declining keys removal prompt must leave keys.json untouched"
    );
    assert!(
        !script_bin.exists(),
        "uninstall must remove script-installed binary"
    );
    assert!(
        coach_home.join("config.toml").is_file() && coach_home.join("secrets.toml").is_file(),
        "default uninstall must retain <coachHome> config & secrets"
    );

    // 3. Re-install, manually edit main-coach.json, then run `uninstall --purge --yes`:
    //    - preserves user-edited main-coach.json with a notice
    //    - removes ONLY our keys.json binding while keeping cmd-t
    //    - removes script-installed binary
    //    - PURGES <coachHome> completely
    let install2 = Command::new(bin_path())
        .args(["install", "--keys", "--yes"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .output()
        .unwrap();
    assert!(install2.status.success());

    let edited_layout = r#"{"id":"root","user_kept_me":true}"#;
    std::fs::write(app_home.join("layouts/main-coach.json"), edited_layout).unwrap();
    std::fs::write(&script_bin, b"#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&script_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let out2 = Command::new(bin_path())
        .args(["uninstall", "--purge", "--yes"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("HERDR_COACH_INSTALL_BIN", &script_bin)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let out2_stdout = String::from_utf8_lossy(&out2.stdout);
    assert!(
        out2.status.success(),
        "uninstall --purge --yes failed: stdout={out2_stdout} stderr={}",
        String::from_utf8_lossy(&out2.stderr)
    );

    assert!(!app_home.join("mods/coach-composer").exists());
    assert!(!app_home.join("mods/coach-lookup").exists());
    assert_eq!(
        std::fs::read_to_string(app_home.join("layouts/main-coach.json")).unwrap(),
        edited_layout,
        "edited main-coach.json must be preserved on uninstall"
    );
    assert!(
        out2_stdout.to_lowercase().contains("preserved")
            && out2_stdout.contains("main-coach.json"),
        "must print clear notice about preserving edited main-coach.json, got:\n{out2_stdout}"
    );
    let keys_cleaned: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(app_home.join("keys.json")).unwrap())
            .unwrap();
    assert!(
        keys_cleaned["global"].get(expected_key).is_none(),
        "uninstall --yes must remove our binding from keys.json"
    );
    assert_eq!(
        keys_cleaned["global"]["cmd-t"].as_str(),
        Some("tab.new"),
        "uninstall must preserve unrelated user bindings in keys.json"
    );
    assert!(!script_bin.exists());
    assert!(
        !coach_home.exists(),
        "uninstall --purge must remove <coachHome> completely"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn periodic_update_check_rechecks_after_24h_window_and_broadcasts_badge() {
    use herdr_coach::config::state::PersistedState;
    use herdr_coach::daemon::runtime::now_unix_secs;
    use herdr_coach::daemon::update_check::{UpdateCheckSchedule, UPDATE_CHECK_INTERVAL_SECS};
    use herdr_coach::ws::{RunningWsServer, WsServerConfig};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_cb = Arc::clone(&hits);
    let (base_url, stub_handle) = spawn_http_stub(move |_req| {
        hits_cb.fetch_add(1, Ordering::SeqCst);
        let body = serde_json::json!({
            "tag_name": "v9.9.9",
            "assets": []
        })
        .to_string()
        .into_bytes();
        (200, "application/json", body)
    })
    .await;

    let coach_home = TempDir::new().unwrap();
    std::fs::write(
        coach_home.path().join("config.toml"),
        "[coach]\nbackend = \"ollama\"\n",
    )
    .unwrap();

    // Seed recent check timestamp (within 24h window): initial tick must NOT hit GitHub Releases.
    let initial_state = PersistedState {
        last_update_check_at: Some(now_unix_secs().saturating_sub(60)),
        ..Default::default()
    };
    initial_state.save(coach_home.path()).unwrap();

    let token = "1122334455667788".repeat(4);
    let server = RunningWsServer::start_with_update_schedule(
        WsServerConfig {
            token: token.clone(),
            coach_home: coach_home.path().to_path_buf(),
            auth_timeout: Duration::from_secs(5),
            idle_grace: Duration::from_secs(30),
        },
        Some(UpdateCheckSchedule {
            poll_interval: Duration::from_millis(60),
            min_interval_secs: UPDATE_CHECK_INTERVAL_SECS,
            releases_api_url: Some(format!("{base_url}/releases/latest")),
        }),
    )
    .await
    .unwrap();

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{}", server.addr))
        .await
        .unwrap();
    let auth = serde_json::to_string(&ClientFrame::Auth {
        token,
        protocol_version: PROTOCOL_VERSION,
        client: "coach-composer".into(),
    })
    .unwrap();
    ws.send(Message::Text(auth.into())).await.unwrap();

    let first_frame: ServerFrame =
        serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
    match first_frame {
        ServerFrame::AuthOk { status, .. } => {
            assert!(
                !status
                    .badges
                    .contains(&"herdr-coach update available".to_string()),
                "must not show update badge before periodic check finds a release: {:?}",
                status.badges
            );
        }
        other => panic!("expected AuthOk, got {other:?}"),
    }

    tokio::time::sleep(Duration::from_millis(160)).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "periodic loop must stay throttled while < 24h elapsed"
    );

    // Simulate the 24h window elapsing while the daemon remains open.
    let mut aged_state = PersistedState::load(coach_home.path());
    aged_state.last_update_check_at =
        Some(now_unix_secs().saturating_sub(UPDATE_CHECK_INTERVAL_SECS + 10));
    aged_state.save(coach_home.path()).unwrap();

    // Without restarting the daemon, the periodic loop must wake, check releases, and broadcast status.update.
    let mut saw_broadcast = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(300), ws.next()).await {
            Ok(Some(Ok(msg))) => {
                let frame: ServerFrame =
                    serde_json::from_str(&msg.into_text().unwrap()).unwrap();
                if let ServerFrame::StatusUpdate { badges, .. } = frame {
                    if badges.contains(&"herdr-coach update available".to_string()) {
                        saw_broadcast = true;
                        break;
                    }
                }
            }
            _ => continue,
        }
    }
    assert!(
        saw_broadcast,
        "long-running daemon must broadcast update-available badge once 24h window elapses"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Subsequent ticks must stay throttled for the next 24h window.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "periodic loop must re-throttle for 24h after successful check"
    );

    let _ = ws.close(None).await;
    let _ = server.shutdown_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), server.handle)
        .await
        .expect("server must shut down cleanly")
        .expect("server join ok")
        .expect("server returned ok");
    stub_handle.abort();
}

#[cfg(unix)]
#[test]
fn uninstall_from_sandbox_or_homebrew_never_deletes_unrelated_host_script_binary() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = TempDir::new().unwrap();
    let fake_home = sandbox.path().join("fake-home");
    let host_script_bin = fake_home.join(".local/bin/herdr-coach");
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    let bin_dir = sandbox.path().join("fake-bin");
    std::fs::create_dir_all(host_script_bin.parent().unwrap()).unwrap();
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::create_dir_all(&coach_home).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();

    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout("v0.1.21")).unwrap();
    let fake_herdr = write_fake_herdr_app(
        &bin_dir,
        "herdr-app",
        "case \"$1\" in\n  --version) echo \"herdr-app 0.1.21\"; exit 0 ;;\n  check) exit 0 ;;\n  *) exit 1 ;;\nesac",
    );

    let sentinel = b"#!/bin/sh\necho HOST_SCRIPT_BINARY\n";
    std::fs::write(&host_script_bin, sentinel).unwrap();
    std::fs::set_permissions(&host_script_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 1. Sandboxed uninstall from target/debug/herdr-coach (without HERDR_COACH_INSTALL_BIN)
    //    must NOT delete host ~/.local/bin/herdr-coach.
    let install1 = Command::new(bin_path())
        .args(["install", "--no-keys"])
        .env("HOME", &fake_home)
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .output()
        .unwrap();
    assert!(install1.status.success());

    let uninst1 = Command::new(bin_path())
        .args(["uninstall", "--purge", "--yes"])
        .env("HOME", &fake_home)
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env_remove("HERDR_COACH_INSTALL_BIN")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(uninst1.status.success());
    assert!(
        host_script_bin.is_file(),
        "sandboxed uninstall from cargo binary must NOT delete unrelated host ~/.local/bin/herdr-coach"
    );
    assert_eq!(std::fs::read(&host_script_bin).unwrap(), sentinel);

    // 2. Homebrew uninstall must NOT delete unrelated host ~/.local/bin/herdr-coach either.
    let brew_bin_dir = sandbox.path().join("Cellar/herdr-coach/0.1.0/bin");
    std::fs::create_dir_all(&brew_bin_dir).unwrap();
    let brew_bin = brew_bin_dir.join("herdr-coach");
    std::fs::copy(bin_path(), &brew_bin).unwrap();
    std::fs::set_permissions(&brew_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let install2 = Command::new(&brew_bin)
        .args(["install", "--no-keys"])
        .env("HOME", &fake_home)
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .output()
        .unwrap();
    assert!(install2.status.success());

    let uninst2 = Command::new(&brew_bin)
        .args(["uninstall", "--purge", "--yes"])
        .env("HOME", &fake_home)
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env_remove("HERDR_COACH_INSTALL_BIN")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(uninst2.status.success());
    assert!(
        host_script_bin.is_file(),
        "Homebrew uninstall must NOT delete unrelated host ~/.local/bin/herdr-coach"
    );

    // 3. Running uninstall FROM ~/.local/bin/herdr-coach itself DOES remove the script-installed binary.
    std::fs::copy(bin_path(), &host_script_bin).unwrap();
    std::fs::set_permissions(&host_script_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let install3 = Command::new(&host_script_bin)
        .args(["install", "--no-keys"])
        .env("HOME", &fake_home)
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .output()
        .unwrap();
    assert!(install3.status.success());

    let uninst3 = Command::new(&host_script_bin)
        .args(["uninstall", "--purge", "--yes"])
        .env("HOME", &fake_home)
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env_remove("HERDR_COACH_INSTALL_BIN")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(uninst3.status.success());
    assert!(
        !host_script_bin.exists(),
        "running uninstall from ~/.local/bin/herdr-coach itself must remove the script binary"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn homebrew_symlink_preserved_in_install_js_and_binary_upgrade_auto_syncs_mods() {
    use herdr_coach::assets::{COACH_COMPOSER_MAIN_JS, COACH_LOOKUP_MAIN_JS, DAEMON_VERSION};
    use herdr_coach::cli::doctor::parse_install_js;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::time::{Duration, Instant};

    let sandbox = TempDir::new().unwrap();
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    let fake_bin_dir = sandbox.path().join("fake-bin");
    let brew_prefix = sandbox.path().join("homebrew");
    let cellar_v1 = brew_prefix.join("Cellar/herdr-coach/0.1.0/bin");
    let brew_bin_dir = brew_prefix.join("bin");
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::create_dir_all(&coach_home).unwrap();
    std::fs::create_dir_all(&fake_bin_dir).unwrap();
    std::fs::create_dir_all(&cellar_v1).unwrap();
    std::fs::create_dir_all(&brew_bin_dir).unwrap();

    std::fs::write(
        coach_home.join("config.toml"),
        "[coach]\nbackend = \"ollama\"\n",
    )
    .unwrap();
    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout("v0.1.21")).unwrap();
    let fake_herdr = write_fake_herdr_app(
        &fake_bin_dir,
        "herdr-app",
        "case \"$1\" in\n  --version) echo \"herdr-app 0.1.21\"; exit 0 ;;\n  check) exit 0 ;;\n  *) exit 1 ;;\nesac",
    );

    let cellar_bin_v1 = cellar_v1.join("herdr-coach");
    std::fs::copy(bin_path(), &cellar_bin_v1).unwrap();
    std::fs::set_permissions(&cellar_bin_v1, std::fs::Permissions::from_mode(0o755)).unwrap();
    let brew_symlink = brew_bin_dir.join("herdr-coach");
    symlink("../Cellar/herdr-coach/0.1.0/bin/herdr-coach", &brew_symlink).unwrap();

    // 1. Install via Homebrew symlink -> install.js MUST store stable symlink path (NO /Cellar/).
    let install_out = Command::new(&brew_symlink)
        .args(["install", "--no-keys"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .output()
        .unwrap();
    assert!(
        install_out.status.success(),
        "homebrew install failed: {}",
        String::from_utf8_lossy(&install_out.stderr)
    );

    let install_js =
        std::fs::read_to_string(app_home.join("mods/coach-composer/install.js")).unwrap();
    let parsed_js = parse_install_js(&install_js);
    let host_bin = parsed_js.host_bin.expect("HOST_BIN in install.js");
    assert!(
        !host_bin.contains("/Cellar/"),
        "install.js must NOT canonicalize through Homebrew Cellar symlink, got: {host_bin}"
    );
    assert!(
        host_bin.ends_with("/homebrew/bin/herdr-coach"),
        "install.js must preserve stable Homebrew bin symlink, got: {host_bin}"
    );

    let state1: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(coach_home.join("state.json")).unwrap())
            .unwrap();
    assert_eq!(
        state1["synced_coach_version"].as_str(),
        Some(DAEMON_VERSION),
        "install must record synced_coach_version in state.json"
    );

    // 2. Simulate `brew upgrade herdr-coach` replacing Cellar/0.1.0 -> Cellar/0.2.0 + repointing symlink.
    let cellar_v2 = brew_prefix.join("Cellar/herdr-coach/0.2.0/bin");
    std::fs::create_dir_all(&cellar_v2).unwrap();
    let cellar_bin_v2 = cellar_v2.join("herdr-coach");
    std::fs::copy(bin_path(), &cellar_bin_v2).unwrap();
    std::fs::set_permissions(&cellar_bin_v2, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::remove_file(&brew_symlink).unwrap();
    symlink("../Cellar/herdr-coach/0.2.0/bin/herdr-coach", &brew_symlink).unwrap();
    std::fs::remove_dir_all(brew_prefix.join("Cellar/herdr-coach/0.1.0")).unwrap();

    // Simulate older installed mods + older synced_coach_version while main-coach.json is UNEDITED.
    std::fs::write(app_home.join("mods/coach-composer/main.js"), "// OLD_COMPOSER").unwrap();
    std::fs::write(app_home.join("mods/coach-lookup/main.js"), "// OLD_LOOKUP").unwrap();
    std::fs::write(
        app_home.join("layouts/main.json"),
        sample_main_layout("v0.1.21-after-brew-upgrade"),
    )
    .unwrap();
    let mut older_state = state1.clone();
    older_state["synced_coach_version"] = serde_json::Value::String("0.0.9".to_string());
    std::fs::write(
        coach_home.join("state.json"),
        serde_json::to_string_pretty(&older_state).unwrap(),
    )
    .unwrap();

    // Invoking the stable HOST_BIN recorded in install.js MUST still work after Cellar 0.1.0 is gone,
    // and MUST automatically sync mods + unedited layout!
    let ensure1 = Command::new(&host_bin)
        .args(["ensure", "--idle-grace-ms", "600"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("HERDR_COACH_DISABLE_UPDATE_CHECK", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        ensure1.status.success(),
        "ensure via stable HOST_BIN after brew upgrade failed: {}",
        String::from_utf8_lossy(&ensure1.stderr)
    );

    assert_eq!(
        std::fs::read(app_home.join("mods/coach-composer/main.js")).unwrap(),
        COACH_COMPOSER_MAIN_JS,
        "binary upgrade auto-sync must refresh coach-composer/main.js"
    );
    assert_eq!(
        std::fs::read(app_home.join("mods/coach-lookup/main.js")).unwrap(),
        COACH_LOOKUP_MAIN_JS,
        "binary upgrade auto-sync must refresh coach-lookup/main.js"
    );
    let refreshed_js = parse_install_js(
        &std::fs::read_to_string(app_home.join("mods/coach-composer/install.js")).unwrap(),
    );
    assert!(
        !refreshed_js.host_bin.as_deref().unwrap_or("").contains("/Cellar/"),
        "auto-synced install.js must keep stable Homebrew symlink: {:?}",
        refreshed_js.host_bin
    );
    assert!(
        std::fs::read_to_string(app_home.join("layouts/main-coach.json"))
            .unwrap()
            .contains("v0.1.21-after-brew-upgrade"),
        "unedited main-coach.json must be regenerated on binary upgrade auto-sync"
    );
    let state2: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(coach_home.join("state.json")).unwrap())
            .unwrap();
    assert_eq!(state2["synced_coach_version"].as_str(), Some(DAEMON_VERSION));
    assert_ne!(state2["sync_needed"].as_bool(), Some(true));

    // Wait for first daemon to exit on idle grace
    let runtime_path = coach_home.join("runtime.json");
    let wait_deadline = Instant::now() + Duration::from_secs(3);
    while runtime_path.exists() && Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // 3. Binary upgrade when user manually edited main-coach.json ->
    //    refreshes mods, PRESERVES edited main-coach.json, and emits "Herdr updated — sync needed" badge!
    let custom_layout = r#"{"id":"root","custom_user_layout":true,"children":[]}"#;
    std::fs::write(app_home.join("layouts/main-coach.json"), custom_layout).unwrap();
    std::fs::write(app_home.join("mods/coach-composer/main.js"), "// OLD_COMPOSER_2").unwrap();
    let mut older_state2 = state2.clone();
    older_state2["synced_coach_version"] = serde_json::Value::String("0.0.9".to_string());
    std::fs::write(
        coach_home.join("state.json"),
        serde_json::to_string_pretty(&older_state2).unwrap(),
    )
    .unwrap();

    let ensure2 = Command::new(&host_bin)
        .args(["ensure", "--idle-grace-ms", "600"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("HERDR_COACH_DISABLE_UPDATE_CHECK", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        ensure2.status.success(),
        "ensure2 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&ensure2.stdout),
        String::from_utf8_lossy(&ensure2.stderr)
    );

    assert_eq!(
        std::fs::read(app_home.join("mods/coach-composer/main.js")).unwrap(),
        COACH_COMPOSER_MAIN_JS,
        "binary upgrade must still refresh embedded mods when main-coach is edited"
    );
    assert_eq!(
        std::fs::read_to_string(app_home.join("layouts/main-coach.json")).unwrap(),
        custom_layout,
        "binary upgrade auto-sync must preserve manually edited main-coach.json"
    );
    let info2: serde_json::Value = serde_json::from_slice(&ensure2.stdout).unwrap();
    let port2 = info2["port"].as_u64().unwrap() as u16;
    let token2 = info2["token"].as_str().unwrap().to_string();
    {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port2}"))
            .await
            .unwrap();
        let auth = serde_json::to_string(&ClientFrame::Auth {
            token: token2,
            protocol_version: PROTOCOL_VERSION,
            client: "coach-composer".into(),
        })
        .unwrap();
        ws.send(Message::Text(auth.into())).await.unwrap();
        let frame: ServerFrame =
            serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap();
        match frame {
            ServerFrame::AuthOk { status, .. } => {
                assert!(
                    status
                        .badges
                        .contains(&"Herdr updated — sync needed".to_string()),
                    "edited main-coach on binary upgrade must emit sync-needed badge: {:?}",
                    status.badges
                );
            }
            other => panic!("expected AuthOk, got {other:?}"),
        }
        let _ = ws.close(None).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn warm_ensure_does_not_invoke_herdr_app_version() {
    let sandbox = TempDir::new().unwrap();
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    let bin_dir = sandbox.path().join("fake-bin");
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::create_dir_all(&coach_home).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();

    std::fs::write(
        coach_home.join("config.toml"),
        "[coach]\nbackend = \"ollama\"\n",
    )
    .unwrap();
    std::fs::write(app_home.join("layouts/main.json"), sample_main_layout("v0.1.21")).unwrap();
    let version_log = sandbox.path().join("version-calls.log");
    let fake_herdr = write_fake_herdr_app(
        &bin_dir,
        "herdr-app",
        &format!(
            "case \"$1\" in\n  --version) echo called >> \"{}\"; echo \"herdr-app 0.1.21\"; exit 0 ;;\n  check) exit 0 ;;\n  *) exit 1 ;;\nesac",
            version_log.display()
        ),
    );

    let install_out = Command::new(bin_path())
        .args(["install", "--no-keys"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .output()
        .unwrap();
    assert!(install_out.status.success());

    // Cold ensure boots the daemon
    let cold_out = Command::new(bin_path())
        .args(["ensure", "--idle-grace-ms", "1500"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .env("HERDR_COACH_DISABLE_UPDATE_CHECK", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(cold_out.status.success());

    // Clear log, then invoke warm ensure 3 times -> MUST make 0 calls to `herdr-app --version`!
    std::fs::write(&version_log, "").unwrap();
    for _ in 0..3 {
        let warm_out = Command::new(bin_path())
            .args(["ensure", "--idle-grace-ms", "1500"])
            .env("HERDR_APP_HOME", &app_home)
            .env("HERDR_COACH_HOME", &coach_home)
            .env("HERDR_APP_BIN", &fake_herdr)
            .env("HERDR_COACH_DISABLE_UPDATE_CHECK", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(warm_out.status.success());
    }

    let warm_calls = std::fs::read_to_string(&version_log).unwrap();
    assert!(
        warm_calls.trim().is_empty(),
        "warm ensure must NOT synchronously invoke `herdr-app --version`, saw:\n{warm_calls}"
    );

    let _ = herdr_coach::daemon::stop_running_daemon(&coach_home).await;
}





