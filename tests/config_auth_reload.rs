use futures_util::{SinkExt, StreamExt};
use herdr_coach::assets::PROTOCOL_VERSION;
use herdr_coach::config::secrets::SecretsStore;
use herdr_coach::ws::protocol::{ClientFrame, DaemonHealth, ServerFrame};
use herdr_coach::ws::{RunningWsServer, WsServerConfig};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_herdr-coach"))
}

fn run_cli(
    coach_home: &std::path::Path,
    args: &[&str],
    stdin_data: Option<&str>,
    extra_envs: &[(&str, &str)],
    remove_envs: &[&str],
) -> std::process::Output {
    let mut cmd = Command::new(bin_path());
    cmd.args(args)
        .env("HERDR_COACH_HOME", coach_home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for key in remove_envs {
        cmd.env_remove(key);
    }
    for (k, v) in extra_envs {
        cmd.env(k, v);
    }

    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = cmd.spawn().expect("spawn herdr-coach");
    if let Some(input) = stdin_data {
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(input.as_bytes()).expect("write stdin");
    }
    child.wait_with_output().expect("wait for herdr-coach")
}

#[test]
fn cli_auth_set_status_unset_enforces_stdin_only_0600_and_precedence() {
    let coach_home = TempDir::new().unwrap();
    let secret = "sk-deepseek-super-secret-value-9876";

    // 1. Positional secret argument MUST be rejected (never accept secrets via CLI args).
    let pos_reject = run_cli(
        coach_home.path(),
        &["auth", "set", "deepseek", secret],
        None,
        &[],
        &["DEEPSEEK_API_KEY"],
    );
    assert!(
        !pos_reject.status.success(),
        "passing secret as positional arg must fail; stdout={} stderr={}",
        String::from_utf8_lossy(&pos_reject.stdout),
        String::from_utf8_lossy(&pos_reject.stderr)
    );

    // 2. `auth set deepseek --stdin` stores secret in secrets.toml without echoing raw secret.
    let set_out = run_cli(
        coach_home.path(),
        &["auth", "set", "deepseek", "--stdin"],
        Some(&format!("{secret}\n")),
        &[],
        &["DEEPSEEK_API_KEY"],
    );
    assert!(
        set_out.status.success(),
        "auth set failed: stdout={} stderr={}",
        String::from_utf8_lossy(&set_out.stdout),
        String::from_utf8_lossy(&set_out.stderr)
    );
    let set_stdout = String::from_utf8_lossy(&set_out.stdout);
    assert!(
        !set_stdout.contains(secret),
        "auth set output must never leak raw secret: {set_stdout}"
    );

    let secrets_path = coach_home.path().join("secrets.toml");
    assert!(secrets_path.exists(), "secrets.toml must be created");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&secrets_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "secrets.toml must have 0600 permissions on Unix");
    }

    #[cfg(windows)]
    {
        let raw_secrets = std::fs::read_to_string(&secrets_path).unwrap();
        assert!(
            !raw_secrets.contains(secret),
            "Windows secrets.toml must encrypt values via DPAPI (never store plaintext)"
        );
        assert!(
            raw_secrets.contains("dpapi:"),
            "Windows secrets.toml must mark DPAPI-protected values: {raw_secrets}"
        );
        let round_trip = SecretsStore::load(coach_home.path())
            .unwrap()
            .get("deepseek")
            .unwrap();
        assert_eq!(
            round_trip.as_deref(),
            Some(secret),
            "Windows DPAPI round-trip must recover exact secret"
        );
    }

    // 3. `auth status` without env var shows secrets.toml source + masked presence + agy-login for antigravity.
    let status_file = run_cli(
        coach_home.path(),
        &["auth", "status"],
        None,
        &[],
        &["DEEPSEEK_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY"],
    );
    assert!(
        status_file.status.success(),
        "auth status failed: stderr={}",
        String::from_utf8_lossy(&status_file.stderr)
    );
    let status_file_out = String::from_utf8_lossy(&status_file.stdout);
    assert!(
        !status_file_out.contains(secret),
        "auth status must mask secrets: {status_file_out}"
    );
    assert!(
        status_file_out.contains("deepseek") && status_file_out.contains("secrets.toml"),
        "expected deepseek via secrets.toml in status:\n{status_file_out}"
    );
    assert!(
        status_file_out.contains("antigravity") && status_file_out.contains("agy-login"),
        "expected antigravity via agy-login in status:\n{status_file_out}"
    );

    // 4. `auth status` WITH env var shows env precedence over secrets.toml and masks env secret too.
    let env_secret = "sk-env-override-secret-1122";
    let status_env = run_cli(
        coach_home.path(),
        &["auth", "status"],
        None,
        &[("DEEPSEEK_API_KEY", env_secret)],
        &["OPENAI_API_KEY", "GEMINI_API_KEY"],
    );
    assert!(status_env.status.success());
    let status_env_out = String::from_utf8_lossy(&status_env.stdout);
    assert!(
        !status_env_out.contains(env_secret) && !status_env_out.contains(secret),
        "auth status must never leak env or file secret:\n{status_env_out}"
    );
    assert!(
        status_env_out.contains("env") && status_env_out.contains("DEEPSEEK_API_KEY"),
        "env var must take precedence over secrets.toml:\n{status_env_out}"
    );

    // 5. `auth unset deepseek` removes the stored key.
    let unset_out = run_cli(
        coach_home.path(),
        &["auth", "unset", "deepseek"],
        None,
        &[],
        &["DEEPSEEK_API_KEY"],
    );
    assert!(
        unset_out.status.success(),
        "auth unset failed: stderr={}",
        String::from_utf8_lossy(&unset_out.stderr)
    );

    let status_after = run_cli(
        coach_home.path(),
        &["auth", "status"],
        None,
        &[],
        &["DEEPSEEK_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY"],
    );
    assert!(status_after.status.success());
    let status_after_out = String::from_utf8_lossy(&status_after.stdout);
    let deepseek_line = status_after_out
        .lines()
        .find(|l| l.contains("deepseek"))
        .expect("deepseek line in auth status");
    assert!(
        !deepseek_line.contains("secrets.toml"),
        "deepseek should no longer report secrets.toml after unset: {deepseek_line}"
    );
}

#[test]
fn cli_config_path_init_show_and_plaintext_api_key_rejection() {
    let coach_home = TempDir::new().unwrap();

    // 1. `config path` prints resolved <coachHome>
    let path_out = run_cli(coach_home.path(), &["config", "path"], None, &[], &[]);
    assert!(
        path_out.status.success(),
        "config path failed: stderr={}",
        String::from_utf8_lossy(&path_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&path_out.stdout).trim(),
        coach_home.path().to_string_lossy()
    );

    // 2. `config init` writes commented starter config.toml and refuses accidental overwrite
    let init_out = run_cli(coach_home.path(), &["config", "init"], None, &[], &[]);
    assert!(
        init_out.status.success(),
        "config init failed: stderr={}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let config_path = coach_home.path().join("config.toml");
    let starter = std::fs::read_to_string(&config_path).unwrap();
    assert!(starter.contains("[coach]"));
    assert!(starter.contains("backend = \"auto\""));
    assert!(starter.contains("[timeouts]"));
    assert!(starter.contains("[lookup]"));
    assert!(starter.contains("settle_ms = 250"));
    assert!(starter.contains("# [backends.antigravity]"));

    let init_again = run_cli(coach_home.path(), &["config", "init"], None, &[], &[]);
    assert!(
        !init_again.status.success(),
        "second config init without --force must refuse to overwrite"
    );

    // 3. `config show` merges presets + overrides and masks stored secrets
    let secret = "sk-config-show-secret-4321";
    let set_out = run_cli(
        coach_home.path(),
        &["auth", "set", "deepseek", "--stdin"],
        Some(secret),
        &[],
        &["DEEPSEEK_API_KEY"],
    );
    assert!(set_out.status.success());

    std::fs::write(
        &config_path,
        r#"
[coach]
backend = "deepseek"

[lookup]
settle_ms = 320
max_chars = 400
enable_non_agent_panes = false

[backends.deepseek]
model = "deepseek-custom-v2"

[backends.my-gateway]
adapter = "openai-compat"
base_url = "https://gateway.example.com/v1"
model = "gw-mini"
api_key_env = "MY_GW_KEY"
"#,
    )
    .unwrap();

    let show_out = run_cli(
        coach_home.path(),
        &["config", "show"],
        None,
        &[],
        &["DEEPSEEK_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY", "MY_GW_KEY"],
    );
    assert!(
        show_out.status.success(),
        "config show failed: stderr={}",
        String::from_utf8_lossy(&show_out.stderr)
    );
    let show_stdout = String::from_utf8_lossy(&show_out.stdout);
    assert!(!show_stdout.contains(secret), "config show leaked secret:\n{show_stdout}");
    assert!(show_stdout.contains("deepseek-custom-v2"), "override missing:\n{show_stdout}");
    assert!(show_stdout.contains("https://api.deepseek.com/v1"), "preset base_url missing:\n{show_stdout}");
    assert!(show_stdout.contains("settle_ms = 320"), "lookup override missing:\n{show_stdout}");
    assert!(show_stdout.contains("enable_non_agent_panes = false"), "lookup bool missing:\n{show_stdout}");
    assert!(show_stdout.contains("my-gateway"), "custom backend missing:\n{show_stdout}");
    assert!(show_stdout.contains("secrets.toml"), "secret source missing:\n{show_stdout}");

    // 4. Plaintext `api_key` inside config.toml is rejected/warned and never echoed
    let forbidden_key = "sk-plaintext-must-never-appear-9999";
    std::fs::write(
        &config_path,
        format!(
            r#"
[coach]
backend = "deepseek"

[backends.deepseek]
api_key = "{forbidden_key}"
"#
        ),
    )
    .unwrap();

    let bad_show = run_cli(coach_home.path(), &["config", "show"], None, &[], &[]);
    assert!(
        !bad_show.status.success(),
        "config show must reject plaintext api_key in config.toml"
    );
    let bad_stderr = String::from_utf8_lossy(&bad_show.stderr);
    let bad_stdout = String::from_utf8_lossy(&bad_show.stdout);
    assert!(
        bad_stderr.to_lowercase().contains("api_key"),
        "error must explain api_key is disallowed: {bad_stderr}"
    );
    assert!(
        !bad_stderr.contains(forbidden_key) && !bad_stdout.contains(forbidden_key),
        "plaintext api_key must never be echoed back"
    );
}

#[test]
fn cli_use_validates_preserves_comments_via_toml_edit_and_surfaces_hints() {
    let coach_home = TempDir::new().unwrap();
    let config_path = coach_home.path().join("config.toml");

    let original = r#"# Top-level user comment: DO NOT DELETE
[coach]
backend = "ollama" # inline backend comment

# Custom timeout comment
[timeouts]
ttft_ms = 12000

[lookup]
settle_ms = 300 # lookup comment

[backends.my-gw]
adapter = "openai-compat"
base_url = "https://gw.example.com/v1"
model = "gw-fast"
api_key_env = "MY_GW_TOKEN"

[backends.antigravity]
binary_path = "/definitely/nonexistent/herdr-coach-agy-bin"
"#;
    std::fs::write(&config_path, original).unwrap();

    // 1. Unknown backend fails without modifying config.toml
    let bad_use = run_cli(coach_home.path(), &["use", "nonexistent-backend"], None, &[], &[]);
    assert!(!bad_use.status.success(), "unknown backend must fail");
    assert_eq!(
        std::fs::read_to_string(&config_path).unwrap(),
        original,
        "failed `use` must leave config.toml untouched"
    );

    // 2. Switching to `deepseek` preserves ALL comments & sections and warns about missing credentials
    let use_ds = run_cli(
        coach_home.path(),
        &["use", "deepseek"],
        None,
        &[],
        &["DEEPSEEK_API_KEY"],
    );
    assert!(
        use_ds.status.success(),
        "use deepseek failed: stderr={}",
        String::from_utf8_lossy(&use_ds.stderr)
    );
    let updated = std::fs::read_to_string(&config_path).unwrap();
    assert!(updated.contains("# Top-level user comment: DO NOT DELETE"));
    assert!(updated.contains("backend = \"deepseek\" # inline backend comment"), "updated:\n{updated}");
    assert!(updated.contains("# Custom timeout comment"));
    assert!(updated.contains("settle_ms = 300 # lookup comment"));
    assert!(updated.contains("base_url = \"https://gw.example.com/v1\""));

    let ds_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&use_ds.stdout),
        String::from_utf8_lossy(&use_ds.stderr)
    );
    assert!(
        ds_combined.contains("DEEPSEEK_API_KEY") && ds_combined.contains("herdr-coach auth set deepseek"),
        "use deepseek without key must immediately hint missing credentials:\n{ds_combined}"
    );

    // 3. Switching to custom backend `my-gw` succeeds cleanly
    let use_custom = run_cli(
        coach_home.path(),
        &["use", "my-gw"],
        None,
        &[("MY_GW_TOKEN", "tok-123")],
        &[],
    );
    assert!(use_custom.status.success());
    let updated_custom = std::fs::read_to_string(&config_path).unwrap();
    assert!(updated_custom.contains("backend = \"my-gw\" # inline backend comment"));

    // 4. Switching to `antigravity` with missing binary immediately surfaces missing binary hint
    let use_agy = run_cli(coach_home.path(), &["use", "antigravity"], None, &[], &[]);
    assert!(
        use_agy.status.success(),
        "use antigravity failed: stderr={}",
        String::from_utf8_lossy(&use_agy.stderr)
    );
    let agy_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&use_agy.stdout),
        String::from_utf8_lossy(&use_agy.stderr)
    );
    assert!(
        agy_combined.to_lowercase().contains("agy") && agy_combined.to_lowercase().contains("not found"),
        "use antigravity with missing binary must immediately surface missing binary hint:\n{agy_combined}"
    );
}

fn test_token() -> String {
    "0123456789abcdef".repeat(4)
}

#[derive(Debug, Clone)]
struct CapturedReq {
    headers: HashMap<String, String>,
    _body: Value,
}

struct SimpleSseStub {
    addr: std::net::SocketAddr,
    captured: Arc<Mutex<Vec<CapturedReq>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl SimpleSseStub {
    async fn start(rewrites: Vec<&'static str>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);
        let queue = Arc::new(Mutex::new(VecDeque::from(rewrites)));

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let cap = Arc::clone(&captured_clone);
                let q = Arc::clone(&queue);
                tokio::spawn(async move {
                    let Some(req) = read_http_req(&mut stream).await else {
                        return;
                    };
                    cap.lock().unwrap().push(req);
                    let rewrite = q.lock().unwrap().pop_front().unwrap_or("Fallback rewrite.");
                    let json_payload = serde_json::json!({
                        "status": "rewrite",
                        "rewrite": rewrite,
                        "chips": [],
                        "notes": []
                    })
                    .to_string();
                    let sse_chunk = serde_json::json!({
                        "id": "chatcmpl-test",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": { "content": json_payload },
                            "finish_reason": null
                        }]
                    });
                    let body = format!("data: {sse_chunk}\n\ndata: [DONE]\n\n");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });

        Self {
            addr,
            captured,
            handle,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn requests(&self) -> Vec<CapturedReq> {
        self.captured.lock().unwrap().clone()
    }
}

impl Drop for SimpleSseStub {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn read_http_req(stream: &mut tokio::net::TcpStream) -> Option<CapturedReq> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut headers = HashMap::new();
    let mut content_len: usize = 0;
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_len = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body_bytes = &buf[header_end..buf.len().min(header_end + content_len)];
    let body: Value = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
    Some(CapturedReq {
        headers,
        _body: body,
    })
}

async fn connect_and_auth(
    addr: std::net::SocketAddr,
) -> (
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    ServerFrame,
) {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .unwrap();
    let auth = serde_json::to_string(&ClientFrame::Auth {
        token: test_token(),
        protocol_version: PROTOCOL_VERSION,
        client: "coach-composer".into(),
    })
    .unwrap();
    ws.send(Message::Text(auth.into())).await.unwrap();
    let reply = ws.next().await.unwrap().unwrap();
    let frame: ServerFrame = serde_json::from_str(&reply.into_text().unwrap()).unwrap();
    assert!(matches!(frame, ServerFrame::AuthOk { .. }), "got {frame:?}");
    (ws, frame)
}

async fn recv_frame_within(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    timeout: Duration,
) -> ServerFrame {
    let raw = tokio::time::timeout(timeout, ws.next())
        .await
        .expect("timed out waiting for WS server frame")
        .expect("ws stream closed unexpectedly")
        .expect("ws read error");
    serde_json::from_str(&raw.into_text().unwrap()).expect("valid ServerFrame")
}

async fn run_coach_and_get_rewrite(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    request_id: u64,
    draft: &str,
) -> String {
    let frame = serde_json::to_string(&ClientFrame::CoachRequest {
        request_id,
        draft: draft.to_string(),
        bypass_cache: false,
    })
    .unwrap();
    ws.send(Message::Text(frame.into())).await.unwrap();
    loop {
        match recv_frame_within(ws, Duration::from_secs(5)).await {
            ServerFrame::CoachDone {
                request_id: rid,
                final_rewrite,
                ..
            } if rid == request_id => return final_rewrite,
            ServerFrame::RequestError {
                request_id: rid,
                message,
                ..
            } if rid == request_id => panic!("unexpected coach error for req {rid}: {message}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn ws_hot_reload_applies_valid_edits_retains_last_known_good_on_invalid_and_uses_secrets_toml() {
    let stub_a = SimpleSseStub::start(vec![
        "From backend A (initial).",
        "From backend A (still active during broken TOML).",
        "From backend A (still active during plaintext api_key).",
    ])
    .await;
    let stub_b = SimpleSseStub::start(vec!["From backend B (hot-reloaded)."]).await;

    let coach_home = TempDir::new().unwrap();
    let config_path = coach_home.path().join("config.toml");

    // Store BYOK credential ONLY in secrets.toml (using an unset env var name).
    let mut store = SecretsStore::load(coach_home.path()).unwrap();
    store
        .set(coach_home.path(), "custom-a", "sk-from-secrets-toml-21")
        .unwrap();

    std::fs::write(
        &config_path,
        format!(
            r#"
[coach]
backend = "custom-a"

[lookup]
settle_ms = 250

[backends.custom-a]
adapter = "openai-compat"
base_url = "{}"
model = "model-a"
api_key_env = "HERDR_COACH_UNSET_TEST_KEY_21"
"#,
            stub_a.base_url()
        ),
    )
    .unwrap();

    let server = RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home: coach_home.path().to_path_buf(),
        auth_timeout: Duration::from_secs(5),
        idle_grace: Duration::from_secs(10),
    })
    .await
    .unwrap();

    let (mut ws, auth_ok) = connect_and_auth(server.addr).await;
    match auth_ok {
        ServerFrame::AuthOk { status, .. } => {
            assert_eq!(status.health, DaemonHealth::Ready);
            assert_eq!(status.backend, "custom-a");
            assert_eq!(status.model, "model-a");
        }
        other => panic!("expected AuthOk, got {other:?}"),
    }

    // 1. Live request resolves Bearer token from secrets.toml when env var is absent
    let r1 = run_coach_and_get_rewrite(&mut ws, 1, "test secrets resolution").await;
    assert_eq!(r1, "From backend A (initial).");
    assert_eq!(
        stub_a.requests()[0].headers.get("authorization").map(String::as_str),
        Some("Bearer sk-from-secrets-toml-21")
    );

    // 2. Invalid TOML edit -> debounced ~300ms hot-reload sets Amber warning and retains last-known-good!
    std::fs::write(&config_path, "[coach\nbackend = \"broken\n").unwrap();
    let warn_frame = loop {
        let f = recv_frame_within(&mut ws, Duration::from_secs(4)).await;
        if let ServerFrame::StatusUpdate {
            health: DaemonHealth::Warning,
            config_warning: Some(_),
            ..
        } = &f
        {
            break f;
        }
    };
    match warn_frame {
        ServerFrame::StatusUpdate {
            health,
            backend,
            model,
            config_warning,
            ..
        } => {
            assert_eq!(health, DaemonHealth::Warning);
            assert_eq!(backend, "custom-a", "must retain last known-good backend");
            assert_eq!(model, "model-a");
            assert!(config_warning.is_some());
        }
        _ => unreachable!(),
    }

    // Last known-good backend MUST continue serving requests despite broken config.toml
    let r2 = run_coach_and_get_rewrite(&mut ws, 2, "still works during broken edit").await;
    assert_eq!(r2, "From backend A (still active during broken TOML).");

    // 3. Plaintext `api_key` edit -> rejected with Amber warning without leaking secret; last-known-good retained!
    let leaked_candidate = "sk-plaintext-hot-reload-forbidden";
    std::fs::write(
        &config_path,
        format!(
            r#"
[coach]
backend = "custom-a"

[backends.custom-a]
adapter = "openai-compat"
base_url = "{}"
model = "model-a"
api_key = "{leaked_candidate}"
"#,
            stub_a.base_url()
        ),
    )
    .unwrap();
    let key_warn = loop {
        let f = recv_frame_within(&mut ws, Duration::from_secs(4)).await;
        if let ServerFrame::StatusUpdate {
            health: DaemonHealth::Warning,
            config_warning: Some(msg),
            ..
        } = &f
        {
            if msg.to_lowercase().contains("api_key") {
                break msg.clone();
            }
        }
    };
    assert!(
        !key_warn.contains(leaked_candidate),
        "config_warning must never leak plaintext api_key: {key_warn}"
    );
    let r3 = run_coach_and_get_rewrite(&mut ws, 3, "still works after plaintext reject").await;
    assert_eq!(r3, "From backend A (still active during plaintext api_key).");

    // 4. Valid edit switching to backend B + updating [lookup] & [timeouts] clears warning and swaps live provider!
    std::fs::write(
        &config_path,
        format!(
            r#"
[coach]
backend = "custom-b"

[timeouts]
ttft_ms = 12345

[lookup]
settle_ms = 400
max_chars = 350
max_lines = 3
enable_non_agent_panes = false

[backends.custom-b]
adapter = "openai-compat"
base_url = "{}"
model = "model-b"
"#,
            stub_b.base_url()
        ),
    )
    .unwrap();

    loop {
        let f = recv_frame_within(&mut ws, Duration::from_secs(4)).await;
        if let ServerFrame::StatusUpdate {
            health,
            backend,
            model,
            config_warning,
            lookup_config,
            ..
        } = f
        {
            if backend == "custom-b" {
                assert_eq!(health, DaemonHealth::Ready);
                assert_eq!(model, "model-b");
                assert!(config_warning.is_none());
                let lc = lookup_config.expect("lookup_config should be broadcast on reload");
                assert_eq!(lc.settle_ms, 400);
                assert_eq!(lc.max_chars, 350);
                assert_eq!(lc.max_lines, 3);
                assert!(!lc.enable_non_agent_panes);
                break;
            }
        }
    }

    let r4 = run_coach_and_get_rewrite(&mut ws, 4, "now hits backend B").await;
    assert_eq!(r4, "From backend B (hot-reloaded).");

    server.handle.abort();
}

#[tokio::test]
async fn ws_backend_switch_preserves_comments_swaps_provider_and_flags_missing_credentials() {
    let stub_a = SimpleSseStub::start(vec!["From A."]).await;
    let stub_b = SimpleSseStub::start(vec!["From B after backend.switch."]).await;

    let coach_home = TempDir::new().unwrap();
    let config_path = coach_home.path().join("config.toml");
    let commented = format!(
        r#"# Header comment preserved on WS backend.switch
[coach]
backend = "custom-a" # keep inline comment

[backends.custom-a]
adapter = "openai-compat"
base_url = "{}"
model = "model-a"

[backends.custom-b]
adapter = "openai-compat"
base_url = "{}"
model = "model-b"

[backends.needs-key]
adapter = "openai-compat"
base_url = "{}"
model = "model-k"
api_key_env = "HERDR_COACH_MISSING_SWITCH_KEY_21"
"#,
        stub_a.base_url(),
        stub_b.base_url(),
        stub_b.base_url()
    );
    std::fs::write(&config_path, &commented).unwrap();

    let server = RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home: coach_home.path().to_path_buf(),
        auth_timeout: Duration::from_secs(5),
        idle_grace: Duration::from_secs(10),
    })
    .await
    .unwrap();

    let (mut ws1, _) = connect_and_auth(server.addr).await;
    let (mut ws2, _) = connect_and_auth(server.addr).await;

    // 1. Switch to custom-b via backend.switch WS frame
    let switch_b = serde_json::to_string(&ClientFrame::BackendSwitch {
        backend: "custom-b".to_string(),
    })
    .unwrap();
    ws1.send(Message::Text(switch_b.into())).await.unwrap();

    for ws in [&mut ws1, &mut ws2] {
        loop {
            if let ServerFrame::StatusUpdate {
                health,
                backend,
                model,
                ..
            } = recv_frame_within(ws, Duration::from_secs(3)).await
            {
                if backend == "custom-b" {
                    assert_eq!(health, DaemonHealth::Ready);
                    assert_eq!(model, "model-b");
                    break;
                }
            }
        }
    }

    // Comments in config.toml MUST be preserved by toml_edit
    let disk_after_b = std::fs::read_to_string(&config_path).unwrap();
    assert!(disk_after_b.contains("# Header comment preserved on WS backend.switch"));
    assert!(disk_after_b.contains("backend = \"custom-b\" # keep inline comment"));

    // Live provider swapped to stub_b
    let r = run_coach_and_get_rewrite(&mut ws1, 10, "after backend switch").await;
    assert_eq!(r, "From B after backend.switch.");

    // 2. Switch to backend with missing credentials immediately surfaces hint in status.update
    let switch_missing = serde_json::to_string(&ClientFrame::BackendSwitch {
        backend: "needs-key".to_string(),
    })
    .unwrap();
    ws1.send(Message::Text(switch_missing.into())).await.unwrap();
    loop {
        if let ServerFrame::StatusUpdate {
            health,
            backend,
            detail,
            ..
        } = recv_frame_within(&mut ws1, Duration::from_secs(3)).await
        {
            if backend == "needs-key" {
                assert_eq!(health, DaemonHealth::Error);
                let msg = detail.unwrap_or_default();
                assert!(
                    msg.contains("HERDR_COACH_MISSING_SWITCH_KEY_21"),
                    "expected missing credential hint in detail: {msg}"
                );
                break;
            }
        }
    }

    // Storing the missing key in secrets.toml live-recovers health from Error -> Ready via watcher
    let mut store = SecretsStore::load(coach_home.path()).unwrap();
    store
        .set(coach_home.path(), "needs-key", "sk-newly-added-21")
        .unwrap();
    loop {
        if let ServerFrame::StatusUpdate {
            health,
            backend,
            detail,
            ..
        } = recv_frame_within(&mut ws1, Duration::from_secs(4)).await
        {
            if backend == "needs-key" && health == DaemonHealth::Ready {
                assert!(detail.is_none());
                break;
            }
        }
    }

    // 3. Invalid backend.switch does NOT touch config.toml and emits Amber warning
    let disk_before_bad = std::fs::read_to_string(&config_path).unwrap();
    let switch_bad = serde_json::to_string(&ClientFrame::BackendSwitch {
        backend: "totally-unknown-backend".to_string(),
    })
    .unwrap();
    ws1.send(Message::Text(switch_bad.into())).await.unwrap();
    loop {
        if let ServerFrame::StatusUpdate {
            health,
            config_warning,
            ..
        } = recv_frame_within(&mut ws1, Duration::from_secs(3)).await
        {
            if health == DaemonHealth::Warning && config_warning.is_some() {
                assert!(config_warning
                    .unwrap()
                    .contains("totally-unknown-backend"));
                break;
            }
        }
    }
    assert_eq!(
        std::fs::read_to_string(&config_path).unwrap(),
        disk_before_bad,
        "invalid backend.switch must leave config.toml untouched"
    );

    server.handle.abort();
}

#[tokio::test]
async fn ws_state_update_persists_in_state_json_without_touching_config_toml_and_hydrates_auth_ok() {
    let coach_home = TempDir::new().unwrap();
    let config_path = coach_home.path().join("config.toml");
    let config_content = "# User config must stay untouched by state.update\n[coach]\nbackend = \"ollama\"\n";
    std::fs::write(&config_path, config_content).unwrap();

    // Seed state.json metadata fields (synced_herdr_version, main_coach_hash, last_update_check_at)
    // to verify `state.update` preserves them cleanly.
    std::fs::write(
        coach_home.path().join("state.json"),
        serde_json::json!({
            "lookup_paused": false,
            "expanded_height_px": 216,
            "synced_herdr_version": "0.1.21",
            "main_coach_hash": "deadbeef1234",
            "last_update_check_at": 1735000000
        })
        .to_string(),
    )
    .unwrap();

    let server = RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home: coach_home.path().to_path_buf(),
        auth_timeout: Duration::from_secs(5),
        idle_grace: Duration::from_secs(10),
    })
    .await
    .unwrap();

    let (mut ws1, _) = connect_and_auth(server.addr).await;

    let update = serde_json::to_string(&ClientFrame::StateUpdate {
        lookup_paused: Some(true),
        expanded_height_px: Some(310),
    })
    .unwrap();
    ws1.send(Message::Text(update.into())).await.unwrap();

    loop {
        if let ServerFrame::StatusUpdate { lookup_paused, .. } =
            recv_frame_within(&mut ws1, Duration::from_secs(3)).await
        {
            if lookup_paused {
                break;
            }
        }
    }

    // config.toml MUST NOT be modified by state.update
    assert_eq!(
        std::fs::read_to_string(&config_path).unwrap(),
        config_content
    );

    // state.json preserves all five canonical fields
    let state_json: Value =
        serde_json::from_str(&std::fs::read_to_string(coach_home.path().join("state.json")).unwrap())
            .unwrap();
    assert_eq!(state_json["lookup_paused"], true);
    assert_eq!(state_json["expanded_height_px"], 310);
    assert_eq!(state_json["synced_herdr_version"], "0.1.21");
    assert_eq!(state_json["main_coach_hash"], "deadbeef1234");
    assert_eq!(state_json["last_update_check_at"], 1735000000);

    // Reconnecting client hydrates lookup_paused & expanded_height_px from auth.ok
    let (_ws2, auth_ok) = connect_and_auth(server.addr).await;
    match auth_ok {
        ServerFrame::AuthOk { state, status, .. } => {
            assert!(state.lookup_paused);
            assert_eq!(state.expanded_height_px, 310);
            assert!(status.lookup_paused);
        }
        other => panic!("expected AuthOk, got {other:?}"),
    }

    server.handle.abort();
}
