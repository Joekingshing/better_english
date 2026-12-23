use futures_util::{SinkExt, StreamExt};
use herdr_coach::assets::PROTOCOL_VERSION;
use herdr_coach::config::coach_config::{
    load_coach_config_with_discovery, AntigravityAuth, ResolvedBackend,
};
use herdr_coach::engine::prompt::SYSTEM_PROMPT_V1;
use herdr_coach::provider::acp::discovery::{discover_agy_binary_with, AgyDiscoveryEnv};
use herdr_coach::provider::ErrorClass;
use herdr_coach::ws::protocol::{
    ClientFrame, CoachStatus, DaemonHealth, RequestLane, ServerFrame,
};
use herdr_coach::ws::{RunningWsServer, WsServerConfig};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;

fn touch_executable(path: &Path) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn discovers_agy_in_strict_order_binary_path_then_path_then_os_defaults_without_wsl() {
    let sandbox = TempDir::new().unwrap();
    let bin_name = if cfg!(windows) { "agy.exe" } else { "agy" };

    let explicit_bin = sandbox.path().join("explicit").join(bin_name);
    let path_dir_1 = sandbox.path().join("path1");
    let path_bin = path_dir_1.join(bin_name);
    let fake_home = sandbox.path().join("home");
    let fake_local_app_data = sandbox.path().join("localappdata");
    let homebrew_dir = sandbox.path().join("homebrew-bin");
    let usr_local_dir = sandbox.path().join("usr-local-bin");

    let home_default = fake_home.join(".local/bin/agy");
    let homebrew_default = homebrew_dir.join("agy");
    let usr_local_default = usr_local_dir.join("agy");
    let win_default = fake_local_app_data.join("agy").join("bin").join("agy.exe");

    // Seed every candidate so we can peel layers back in strict precedence order.
    touch_executable(&explicit_bin);
    touch_executable(&path_bin);
    touch_executable(&home_default);
    touch_executable(&homebrew_default);
    touch_executable(&usr_local_default);
    touch_executable(&win_default);

    let env_all = AgyDiscoveryEnv {
        path_dirs: vec![path_dir_1.clone()],
        home_dir: Some(fake_home.clone()),
        local_app_data: Some(fake_local_app_data.clone()),
        unix_system_candidates: vec![homebrew_default.clone(), usr_local_default.clone()],
    };

    // 1. Explicit backends.antigravity.binary_path wins over PATH and OS defaults.
    assert_eq!(
        discover_agy_binary_with(Some(explicit_bin.as_path()), &env_all),
        Some(explicit_bin.clone())
    );

    // 1b. Non-existent explicit binary_path does NOT silently fall back to PATH/defaults.
    let missing_explicit = sandbox.path().join("does-not-exist").join(bin_name);
    assert_eq!(
        discover_agy_binary_with(Some(missing_explicit.as_path()), &env_all),
        None
    );

    // 2. Without explicit override, process PATH wins over OS defaults.
    assert_eq!(discover_agy_binary_with(None, &env_all), Some(path_bin));

    // 3. Without PATH match, OS default install paths are checked in exact spec order.
    let env_no_path = AgyDiscoveryEnv {
        path_dirs: vec![sandbox.path().join("empty-path")],
        home_dir: Some(fake_home.clone()),
        local_app_data: Some(fake_local_app_data.clone()),
        unix_system_candidates: vec![homebrew_default.clone(), usr_local_default.clone()],
    };

    #[cfg(target_os = "macos")]
    {
        assert_eq!(
            discover_agy_binary_with(None, &env_no_path),
            Some(home_default.clone())
        );
        std::fs::remove_file(&home_default).unwrap();
        assert_eq!(
            discover_agy_binary_with(None, &env_no_path),
            Some(homebrew_default.clone())
        );
        std::fs::remove_file(&homebrew_default).unwrap();
        assert_eq!(
            discover_agy_binary_with(None, &env_no_path),
            Some(usr_local_default.clone())
        );
        std::fs::remove_file(&usr_local_default).unwrap();
        assert_eq!(discover_agy_binary_with(None, &env_no_path), None);
    }

    #[cfg(windows)]
    {
        assert_eq!(
            discover_agy_binary_with(None, &env_no_path),
            Some(win_default.clone())
        );
        std::fs::remove_file(&win_default).unwrap();
        assert_eq!(discover_agy_binary_with(None, &env_no_path), None);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let env_linux = AgyDiscoveryEnv {
            path_dirs: vec![sandbox.path().join("empty-path")],
            home_dir: Some(fake_home.clone()),
            local_app_data: Some(fake_local_app_data.clone()),
            unix_system_candidates: vec![usr_local_default.clone()],
        };
        assert_eq!(
            discover_agy_binary_with(None, &env_linux),
            Some(home_default.clone())
        );
        std::fs::remove_file(&home_default).unwrap();
        assert_eq!(
            discover_agy_binary_with(None, &env_linux),
            Some(usr_local_default.clone())
        );
        std::fs::remove_file(&usr_local_default).unwrap();
        assert_eq!(discover_agy_binary_with(None, &env_linux), None);
    }
}

#[test]
fn auto_backend_selects_antigravity_with_gemini_helium_defaults_when_found_else_setup_required() {
    let sandbox = TempDir::new().unwrap();
    let coach_home = sandbox.path().join("coach-home");
    let bin_name = if cfg!(windows) { "agy.exe" } else { "agy" };
    let fake_agy = sandbox.path().join("bin").join(bin_name);
    touch_executable(&fake_agy);

    let env_found = AgyDiscoveryEnv {
        path_dirs: vec![sandbox.path().join("bin")],
        home_dir: Some(sandbox.path().join("empty-home")),
        local_app_data: Some(sandbox.path().join("empty-localappdata")),
        unix_system_candidates: Vec::new(),
    };

    // Empty config (implicit `[coach].backend = "auto"`) picks AntigravityAcp with defaults.
    let loaded = load_coach_config_with_discovery(&coach_home, "", &env_found);
    assert!(loaded.config_warning.is_none());
    match loaded.backend {
        ResolvedBackend::AntigravityAcp(cfg) => {
            assert_eq!(cfg.name, "antigravity");
            assert_eq!(cfg.binary_path, fake_agy);
            assert_eq!(cfg.model, "gemini-helium");
            assert_eq!(cfg.thought_level, "low");
            assert_eq!(cfg.auth, AntigravityAuth::AgyLogin);
            assert_eq!(cfg.coach_home, coach_home);
        }
        other => panic!("expected AntigravityAcp for auto when agy exists, got {other:?}"),
    }

    // Explicit overrides under [backends.antigravity] apply cleanly.
    let custom_bin = sandbox.path().join("override").join(bin_name);
    touch_executable(&custom_bin);
    let toml_override = format!(
        r#"
[coach]
backend = "auto"

[backends.antigravity]
binary_path = {}
model = "gemini-4-hydrogen"
thought_level = "medium"
auth = "gemini-api-key"
"#,
        serde_json::to_string(&custom_bin.to_string_lossy().to_string()).unwrap()
    );
    let loaded_override =
        load_coach_config_with_discovery(&coach_home, &toml_override, &env_found);
    assert!(loaded_override.config_warning.is_none());
    match loaded_override.backend {
        ResolvedBackend::AntigravityAcp(cfg) => {
            assert_eq!(cfg.binary_path, custom_bin);
            assert_eq!(cfg.model, "gemini-4-hydrogen");
            assert_eq!(cfg.thought_level, "medium");
            assert_eq!(cfg.auth, AntigravityAuth::GeminiApiKey);
        }
        other => panic!("expected overridden AntigravityAcp, got {other:?}"),
    }

    // When agy is NOT found, `[coach].backend = "auto"` reports Unconfigured (setup_required).
    let env_missing = AgyDiscoveryEnv {
        path_dirs: vec![sandbox.path().join("empty-bin")],
        home_dir: Some(sandbox.path().join("empty-home")),
        local_app_data: Some(sandbox.path().join("empty-localappdata")),
        unix_system_candidates: Vec::new(),
    };
    let loaded_missing = load_coach_config_with_discovery(&coach_home, "", &env_missing);
    assert!(loaded_missing.config_warning.is_none());
    match loaded_missing.backend {
        ResolvedBackend::Unconfigured {
            backend,
            is_default_auto,
            reason,
            ..
        } => {
            assert_eq!(backend, "auto");
            assert!(!is_default_auto, "missing agy must report setup_required error health");
            assert!(reason.to_lowercase().contains("agy"), "reason={reason}");
        }
        other => panic!("expected Unconfigured setup_required when agy missing, got {other:?}"),
    }

    // Verify helper PathBuf import used
    let _ = PathBuf::new();
}

fn test_token() -> String {
    "0123456789abcdef".repeat(4)
}

fn compiled_fake_agy_template() -> &'static PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/fake_agy_acp.rs");
        let out_dir = std::env::current_exe()
            .expect("current test exe")
            .parent()
            .expect("deps dir")
            .to_path_buf();
        let out_bin = out_dir.join(format!(
            "fake-agy-acp-fixture-{}{}",
            std::process::id(),
            std::env::consts::EXE_SUFFIX
        ));
        let rustc = std::env::var_os("RUSTC")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("rustc"));
        let status = Command::new(&rustc)
            .arg("--edition=2021")
            .arg("-D")
            .arg("warnings")
            .arg("-O")
            .arg(&src)
            .arg("-o")
            .arg(&out_bin)
            .status()
            .expect("invoke rustc to compile fake_agy_acp.rs");
        assert!(status.success(), "fake_agy_acp.rs must compile cleanly");
        out_bin
    })
}

struct FakeAgyInstance {
    bin_path: PathBuf,
    audit_path: PathBuf,
    counter_path: PathBuf,
}

impl FakeAgyInstance {
    fn install(dir: &Path, scenario: Value) -> Self {
        let name = if cfg!(windows) { "fake-agy.exe" } else { "fake-agy" };
        let bin_path = dir.join(name);
        std::fs::copy(compiled_fake_agy_template(), &bin_path).expect("copy fake-agy fixture");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let scenario_path = sidecar(&bin_path, ".scenario.json");
        let audit_path = sidecar(&bin_path, ".audit.jsonl");
        let counter_path = sidecar(&bin_path, ".spawn_count");
        std::fs::write(&scenario_path, serde_json::to_string_pretty(&scenario).unwrap()).unwrap();
        Self {
            bin_path,
            audit_path,
            counter_path,
        }
    }

    fn audit_events(&self) -> Vec<Value> {
        let Ok(raw) = std::fs::read_to_string(&self.audit_path) else {
            return Vec::new();
        };
        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).expect("valid audit jsonl"))
            .collect()
    }

    fn spawn_count(&self) -> u64 {
        std::fs::read_to_string(&self.counter_path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    fn rx_methods(&self) -> Vec<Value> {
        self.audit_events()
            .into_iter()
            .filter(|e| e["event"] == "rx")
            .map(|e| e["msg"].clone())
            .collect()
    }
}

fn sidecar(bin: &Path, suffix: &str) -> PathBuf {
    let mut name = bin.file_name().unwrap().to_os_string();
    name.push(suffix);
    bin.with_file_name(name)
}

async fn connect_and_auth_with_status(
    addr: std::net::SocketAddr,
) -> (
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    herdr_coach::ws::protocol::DaemonStatus,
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
    let parsed: ServerFrame = serde_json::from_str(&reply.into_text().unwrap()).unwrap();
    match parsed {
        ServerFrame::AuthOk { status, .. } => (ws, status),
        other => panic!("expected AuthOk, got {other:?}"),
    }
}

async fn next_server_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> ServerFrame {
    let raw = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for server frame")
        .expect("stream closed unexpectedly")
        .expect("ws read error");
    serde_json::from_str(&raw.into_text().unwrap()).expect("valid ServerFrame JSON")
}

async fn wait_for_ready_status(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    initial: herdr_coach::ws::protocol::DaemonStatus,
) {
    if initial.health == DaemonHealth::Ready {
        return;
    }
    assert_eq!(initial.health, DaemonHealth::Warming, "unexpected initial health: {initial:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match next_server_frame(ws).await {
            ServerFrame::StatusUpdate {
                health: DaemonHealth::Ready,
                backend,
                model,
                ..
            } => {
                assert_eq!(backend, "antigravity");
                assert_eq!(model, "gemini-helium");
                return;
            }
            ServerFrame::StatusUpdate {
                health: DaemonHealth::Warming,
                ..
            } => continue,
            other => panic!("expected Ready status update after warmup, got {other:?}"),
        }
    }
    panic!("timed out waiting for AntigravityAcpAdapter warmup Ready status");
}

#[tokio::test]
async fn enforces_four_layer_zero_tool_isolation_and_streams_coaching_over_seam_1() {
    let sandbox = TempDir::new().unwrap();
    let coach_home = sandbox.path().join("coach-home");
    std::fs::create_dir_all(&coach_home).unwrap();

    let fake = FakeAgyInstance::install(sandbox.path(), serde_json::json!({ "mode": "normal" }));

    std::fs::write(
        coach_home.join("config.toml"),
        format!(
            "[coach]\nbackend = \"auto\"\n\n[backends.antigravity]\nbinary_path = {}\n",
            serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    let server = RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home: coach_home.clone(),
        auth_timeout: Duration::from_secs(5),
        idle_grace: Duration::from_secs(10),
    })
    .await
    .unwrap();

    let (mut ws, initial_status) = connect_and_auth_with_status(server.addr).await;
    assert_eq!(initial_status.backend, "antigravity");
    assert_eq!(initial_status.model, "gemini-helium");
    wait_for_ready_status(&mut ws, initial_status).await;

    // Trigger Prompt Coaching over Seam 1 WS
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::CoachRequest {
            request_id: 1,
            draft: "请帮我重构 重连逻辑".to_string(),
            bypass_cache: false,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    let mut deltas = Vec::new();
    let mut saw_status = false;
    let mut saw_chip = false;
    let mut saw_note = false;
    let done = loop {
        match next_server_frame(&mut ws).await {
            ServerFrame::StatusUpdate { .. } => continue,
            ServerFrame::CoachStatus {
                request_id: 1,
                status: CoachStatus::Rewrite,
            } => saw_status = true,
            ServerFrame::CoachRewriteDelta {
                request_id: 1,
                delta,
            } => deltas.push(delta),
            ServerFrame::CoachChip {
                request_id: 1,
                zh,
                en,
            } => {
                assert_eq!(zh, "重连逻辑");
                assert_eq!(en, "reconnection logic");
                saw_chip = true;
            }
            ServerFrame::CoachNote {
                request_id: 1,
                text,
            } => {
                assert_eq!(text, "表达更地道");
                saw_note = true;
            }
            frame @ ServerFrame::CoachDone { .. } => break frame,
            other => panic!("unexpected frame: {other:?}"),
        }
    };

    assert!(saw_status && saw_chip && saw_note);
    assert_eq!(deltas.concat(), "Refactor the reconnection logic cleanly.");
    match done {
        ServerFrame::CoachDone {
            request_id: 1,
            status: CoachStatus::Rewrite,
            final_rewrite,
            ..
        } => assert_eq!(final_rewrite, "Refactor the reconnection logic cleanly."),
        other => panic!("expected CoachDone, got {other:?}"),
    }

    // Layer 1 verification: acp-cwd/.agents/agents/herdr-coach.md (0700 dirs, 0600 file, exact frontmatter + SYSTEM_PROMPT_V1)
    let acp_cwd = coach_home.join("acp-cwd");
    let dot_agents = acp_cwd.join(".agents");
    let agents_dir = dot_agents.join("agents");
    let agent_file = agents_dir.join("herdr-coach.md");
    assert!(agent_file.is_file(), "herdr-coach.md must be written");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [&acp_cwd, &dot_agents, &agents_dir] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "dir {} must be 0700, got {:o}", dir.display(), mode);
        }
        let file_mode = std::fs::metadata(&agent_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "herdr-coach.md must be 0600, got {:o}", file_mode);
    }

    let md = std::fs::read_to_string(&agent_file).unwrap();
    assert!(md.starts_with("---\n"), "must start with YAML frontmatter");
    assert!(md.contains("excludeDefaultComponents: true\n"));
    assert!(md.contains("tools: []\n"));
    assert!(
        md.contains(SYSTEM_PROMPT_V1),
        "herdr-coach.md must embed byte-identical SYSTEM_PROMPT_V1"
    );

    // Layer 2, 3, 4 verification via fake-agy audit log
    assert_eq!(fake.spawn_count(), 1, "single persistent agy acp subprocess");
    let events = fake.audit_events();
    let spawn = events
        .iter()
        .find(|e| e["event"] == "spawn")
        .expect("spawn audit event");
    assert_eq!(
        spawn["args"],
        serde_json::json!([
            "acp",
            "--agent",
            "herdr-coach",
            "--include-default-customizations=false",
            "--disable-telemetry"
        ])
    );
    assert_eq!(spawn["cwd_entries"], serde_json::json!([".agents"]));

    let expected_cwd = {
        #[cfg(unix)]
        {
            std::fs::canonicalize(&acp_cwd)
                .unwrap()
                .to_string_lossy()
                .to_string()
        }
        #[cfg(not(unix))]
        {
            herdr_coach::herdr::install_js::strip_windows_verbatim(&acp_cwd.to_string_lossy())
        }
    };
    assert_eq!(spawn["cwd"].as_str(), Some(expected_cwd.as_str()));

    let rxs = fake.rx_methods();
    let init_req = rxs
        .iter()
        .find(|m| m["method"] == "initialize")
        .expect("initialize RPC");
    assert_eq!(init_req["params"]["clientCapabilities"], serde_json::json!({}));

    let new_req = rxs
        .iter()
        .find(|m| m["method"] == "session/new")
        .expect("session/new RPC");
    assert_eq!(new_req["params"]["cwd"].as_str(), Some(expected_cwd.as_str()));
    assert_eq!(new_req["params"]["mcpServers"], serde_json::json!([]));

    assert!(
        rxs.iter().any(|m| m["method"] == "session/set_config_option"
            && m["params"]["configId"] == "model"
            && m["params"]["value"] == "gemini-helium"),
        "must configure model=gemini-helium: {rxs:?}"
    );
    assert!(
        rxs.iter().any(|m| m["method"] == "session/set_config_option"
            && m["params"]["configId"] == "thought_level"
            && m["params"]["value"] == "low"),
        "must configure thought_level=low: {rxs:?}"
    );
    assert!(
        rxs.iter().any(|m| m["method"] == "session/close" && m["params"]["sessionId"] == "s1"),
        "must call session/close on turn completion: {rxs:?}"
    );

    let _ = server.shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
}

#[tokio::test]
async fn spawns_agy_lazily_only_when_antigravity_active_and_reports_setup_required_when_missing() {
    let sandbox = TempDir::new().unwrap();
    let fake = FakeAgyInstance::install(sandbox.path(), serde_json::json!({ "mode": "normal" }));

    // Part A: non-antigravity backend must NEVER spawn agy acp
    let ollama_home = sandbox.path().join("ollama-home");
    std::fs::create_dir_all(&ollama_home).unwrap();
    std::fs::write(
        ollama_home.join("config.toml"),
        format!(
            "[coach]\nbackend = \"ollama\"\n\n[backends.antigravity]\nbinary_path = {}\n",
            serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    let ollama_server = RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home: ollama_home,
        auth_timeout: Duration::from_secs(5),
        idle_grace: Duration::from_secs(10),
    })
    .await
    .unwrap();

    let (mut ws_ollama, st) = connect_and_auth_with_status(ollama_server.addr).await;
    assert_eq!(st.backend, "ollama");
    assert_eq!(st.health, DaemonHealth::Ready);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        fake.spawn_count(),
        0,
        "agy acp must NOT spawn when another backend is active"
    );
    let _ = ws_ollama.close(None).await;
    let _ = ollama_server.shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), ollama_server.handle).await;

    // Part B: backend = "auto" with missing agy reports setup_required
    let missing_home = sandbox.path().join("missing-home");
    std::fs::create_dir_all(&missing_home).unwrap();
    let nonexistent = sandbox.path().join("no-such-agy");
    std::fs::write(
        missing_home.join("config.toml"),
        format!(
            "[coach]\nbackend = \"auto\"\n\n[backends.antigravity]\nbinary_path = {}\n",
            serde_json::to_string(&nonexistent.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    let missing_server = RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home: missing_home,
        auth_timeout: Duration::from_secs(5),
        idle_grace: Duration::from_secs(10),
    })
    .await
    .unwrap();

    let (mut ws_missing, st_missing) = connect_and_auth_with_status(missing_server.addr).await;
    assert_eq!(st_missing.health, DaemonHealth::Error);

    ws_missing
        .send(Message::Text(
            serde_json::to_string(&ClientFrame::CoachRequest {
                request_id: 7,
                draft: "check my grammar".to_string(),
                bypass_cache: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    match next_server_frame(&mut ws_missing).await {
        ServerFrame::RequestError {
            lane: RequestLane::Coach,
            request_id: 7,
            error_class: ErrorClass::SetupRequired,
            ..
        } => {}
        other => panic!("expected SetupRequired error when agy missing, got {other:?}"),
    }

    let _ = missing_server.shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), missing_server.handle).await;
}

#[tokio::test]
async fn rejects_permission_requests_and_aborts_immediately_on_tool_call_update() {
    // Part A: session/request_permission is auto-rejected with outcome="cancelled"
    let sandbox_perm = TempDir::new().unwrap();
    let home_perm = sandbox_perm.path().join("coach-home");
    std::fs::create_dir_all(&home_perm).unwrap();
    let fake_perm = FakeAgyInstance::install(
        sandbox_perm.path(),
        serde_json::json!({ "mode": "permission_then_complete" }),
    );
    std::fs::write(
        home_perm.join("config.toml"),
        format!(
            "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\n",
            serde_json::to_string(&fake_perm.bin_path.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    let server_perm = RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home: home_perm,
        auth_timeout: Duration::from_secs(5),
        idle_grace: Duration::from_secs(10),
    })
    .await
    .unwrap();

    let (mut ws_perm, init_st) = connect_and_auth_with_status(server_perm.addr).await;
    wait_for_ready_status(&mut ws_perm, init_st).await;

    ws_perm
        .send(Message::Text(
            serde_json::to_string(&ClientFrame::CoachRequest {
                request_id: 10,
                draft: "read secret.txt please".to_string(),
                bypass_cache: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    loop {
        match next_server_frame(&mut ws_perm).await {
            ServerFrame::CoachDone { request_id: 10, .. } => break,
            ServerFrame::RequestError { message, .. } => {
                panic!("unexpected error when permission request auto-rejected: {message}");
            }
            _ => {}
        }
    }

    let perm_rxs = fake_perm.rx_methods();
    assert!(
        perm_rxs.iter().any(|m| m["id"] == 9001
            && m["result"]["outcome"]["outcome"] == "cancelled"),
        "must reply cancelled to session/request_permission: {perm_rxs:?}"
    );
    let _ = server_perm.shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), server_perm.handle).await;

    // Part B: tool_call session/update immediately aborts the turn with error & sends session/cancel
    let sandbox_tool = TempDir::new().unwrap();
    let home_tool = sandbox_tool.path().join("coach-home");
    std::fs::create_dir_all(&home_tool).unwrap();
    let fake_tool = FakeAgyInstance::install(
        sandbox_tool.path(),
        serde_json::json!({ "mode": "tool_call" }),
    );
    std::fs::write(
        home_tool.join("config.toml"),
        format!(
            "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\n",
            serde_json::to_string(&fake_tool.bin_path.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    let server_tool = RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home: home_tool,
        auth_timeout: Duration::from_secs(5),
        idle_grace: Duration::from_secs(10),
    })
    .await
    .unwrap();

    let (mut ws_tool, init_st) = connect_and_auth_with_status(server_tool.addr).await;
    wait_for_ready_status(&mut ws_tool, init_st).await;

    let t0 = Instant::now();
    ws_tool
        .send(Message::Text(
            serde_json::to_string(&ClientFrame::CoachRequest {
                request_id: 11,
                draft: "read secret.txt right now".to_string(),
                bypass_cache: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

    let err_frame = loop {
        match next_server_frame(&mut ws_tool).await {
            ServerFrame::StatusUpdate { .. } => continue,
            frame @ ServerFrame::RequestError { .. } => break frame,
            ServerFrame::CoachDone { .. } => {
                panic!("tool_call update must abort turn, not emit CoachDone");
            }
            _ => {}
        }
    };
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "tool_call must abort immediately without waiting 5s: {:?}",
        t0.elapsed()
    );
    match err_frame {
        ServerFrame::RequestError {
            lane: RequestLane::Coach,
            request_id: 11,
            error_class: ErrorClass::TransientOrProcessError,
            message,
            ..
        } => {
            assert!(
                message.to_lowercase().contains("tool"),
                "error message must explain tool_call violation: {message}"
            );
        }
        other => panic!("expected TransientOrProcessError on tool_call, got {other:?}"),
    }

    // Give fake-agy a moment to flush received cancel/close frames to audit log.
    tokio::time::sleep(Duration::from_millis(40)).await;
    let tool_rxs = fake_tool.rx_methods();
    assert!(
        tool_rxs.iter().any(|m| m["method"] == "session/cancel"),
        "must send session/cancel immediately on tool_call: {tool_rxs:?}"
    );
    assert!(
        tool_rxs.iter().any(|m| m["method"] == "session/close"),
        "must close session on tool_call abort: {tool_rxs:?}"
    );

    let _ = server_tool.shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), server_tool.handle).await;
}

struct EnvRestoreGuard {
    key: &'static str,
    prev: Option<std::ffi::OsString>,
}

impl EnvRestoreGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let prev = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, prev }
    }

    fn remove(key: &'static str) -> Self {
        let prev = std::env::var_os(key);
        std::env::remove_var(key);
        Self { key, prev }
    }
}

impl Drop for EnvRestoreGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

#[tokio::test]
async fn strips_ambient_gemini_api_key_by_default_and_passes_through_only_when_opted_in() {
    static GEMINI_ENV_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    let _env_guard = GEMINI_ENV_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;

    // 1. Default auth = "agy-login": ambient GEMINI_API_KEY MUST be stripped from child env.
    {
        let _restore = EnvRestoreGuard::set("GEMINI_API_KEY", "sk-ambient-must-be-stripped");
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let fake = FakeAgyInstance::install(sandbox.path(), serde_json::json!({ "mode": "normal" }));

        std::fs::write(
            coach_home.join("config.toml"),
            format!(
                "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\n",
                serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
            ),
        )
        .unwrap();

        let server = RunningWsServer::start(WsServerConfig {
            token: test_token(),
            coach_home,
            auth_timeout: Duration::from_secs(5),
            idle_grace: Duration::from_secs(10),
        })
        .await
        .unwrap();

        let (mut ws, init_st) = connect_and_auth_with_status(server.addr).await;
        wait_for_ready_status(&mut ws, init_st).await;

        let spawn = fake
            .audit_events()
            .into_iter()
            .find(|e| e["event"] == "spawn")
            .expect("spawn event");
        assert!(
            spawn["gemini_api_key"].is_null(),
            "ambient GEMINI_API_KEY must be stripped under default auth=agy-login, got {:?}",
            spawn["gemini_api_key"]
        );

        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }

    // 2. Explicit auth = "gemini-api-key": GEMINI_API_KEY IS passed through to child env.
    {
        let _restore = EnvRestoreGuard::set("GEMINI_API_KEY", "sk-explicit-opt-in-key");
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let fake = FakeAgyInstance::install(sandbox.path(), serde_json::json!({ "mode": "normal" }));

        std::fs::write(
            coach_home.join("config.toml"),
            format!(
                "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\nauth = \"gemini-api-key\"\n",
                serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
            ),
        )
        .unwrap();

        let server = RunningWsServer::start(WsServerConfig {
            token: test_token(),
            coach_home,
            auth_timeout: Duration::from_secs(5),
            idle_grace: Duration::from_secs(10),
        })
        .await
        .unwrap();

        let (mut ws, init_st) = connect_and_auth_with_status(server.addr).await;
        wait_for_ready_status(&mut ws, init_st).await;

        let spawn = fake
            .audit_events()
            .into_iter()
            .find(|e| e["event"] == "spawn")
            .expect("spawn event");
        assert_eq!(
            spawn["gemini_api_key"].as_str(),
            Some("sk-explicit-opt-in-key"),
            "GEMINI_API_KEY must be forwarded when auth=gemini-api-key"
        );

        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }

    // 3. Explicit auth = "gemini-api-key" without key present -> SetupRequired without spawning agy.
    {
        let _restore = EnvRestoreGuard::remove("GEMINI_API_KEY");
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let fake = FakeAgyInstance::install(sandbox.path(), serde_json::json!({ "mode": "normal" }));

        std::fs::write(
            coach_home.join("config.toml"),
            format!(
                "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\nauth = \"gemini-api-key\"\n",
                serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
            ),
        )
        .unwrap();

        let server = RunningWsServer::start(WsServerConfig {
            token: test_token(),
            coach_home,
            auth_timeout: Duration::from_secs(5),
            idle_grace: Duration::from_secs(10),
        })
        .await
        .unwrap();

        let (mut ws, _) = connect_and_auth_with_status(server.addr).await;
        ws.send(Message::Text(
            serde_json::to_string(&ClientFrame::CoachRequest {
                request_id: 21,
                draft: "check missing gemini key".to_string(),
                bypass_cache: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

        loop {
            match next_server_frame(&mut ws).await {
                ServerFrame::StatusUpdate { .. } => continue,
                ServerFrame::RequestError {
                    lane: RequestLane::Coach,
                    request_id: 21,
                    error_class: ErrorClass::SetupRequired,
                    message,
                    ..
                } => {
                    assert!(message.contains("GEMINI_API_KEY"), "message={message}");
                    break;
                }
                other => panic!("expected SetupRequired when GEMINI_API_KEY missing, got {other:?}"),
            }
        }
        assert_eq!(fake.spawn_count(), 0, "must not spawn agy when GEMINI_API_KEY missing");

        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }
}

#[tokio::test]
async fn reuses_standby_session_refills_asynchronously_and_closes_completed_turns() {
    let sandbox = TempDir::new().unwrap();
    let coach_home = sandbox.path().join("coach-home");
    std::fs::create_dir_all(&coach_home).unwrap();
    let fake = FakeAgyInstance::install(sandbox.path(), serde_json::json!({ "mode": "normal" }));

    std::fs::write(
        coach_home.join("config.toml"),
        format!(
            "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\n",
            serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    let server = RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home,
        auth_timeout: Duration::from_secs(5),
        idle_grace: Duration::from_secs(10),
    })
    .await
    .unwrap();

    let (mut ws, init_st) = connect_and_auth_with_status(server.addr).await;
    wait_for_ready_status(&mut ws, init_st).await;

    // Before any request: warmup already created & configured standby session s1.
    let pre_rxs = fake.rx_methods();
    assert_eq!(
        pre_rxs.iter().filter(|m| m["method"] == "session/new").count(),
        1,
        "warmup must create exactly 1 standby session: {pre_rxs:?}"
    );
    assert_eq!(
        pre_rxs
            .iter()
            .filter(|m| m["method"] == "session/set_config_option"
                && m["params"]["sessionId"] == "s1")
            .count(),
        2,
        "standby s1 must be configured with model + thought_level before first turn"
    );

    // Turn 1 consumes pre-warmed standby s1 and asynchronously refills s2.
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::CoachRequest {
            request_id: 1,
            draft: "turn one draft".to_string(),
            bypass_cache: false,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    loop {
        match next_server_frame(&mut ws).await {
            ServerFrame::CoachDone { request_id: 1, .. } => break,
            ServerFrame::RequestError { message, .. } => panic!("turn 1 failed: {message}"),
            _ => {}
        }
    }

    // Wait for async refill to finish creating & configuring standby s2 before Turn 2.
    let refill_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < refill_deadline {
        let rxs = fake.rx_methods();
        let s2_configs = rxs
            .iter()
            .filter(|m| {
                m["method"] == "session/set_config_option" && m["params"]["sessionId"] == "s2"
            })
            .count();
        if s2_configs >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let mid_rxs = fake.rx_methods();
    assert_eq!(
        mid_rxs
            .iter()
            .filter(|m| m["method"] == "session/new")
            .count(),
        2,
        "async refill must have prepared standby s2 after Turn 1 consumed s1: {mid_rxs:?}"
    );

    // Turn 2 consumes asynchronously refilled standby s2 and refills s3.
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::CoachRequest {
            request_id: 2,
            draft: "turn two draft".to_string(),
            bypass_cache: false,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    loop {
        match next_server_frame(&mut ws).await {
            ServerFrame::CoachDone { request_id: 2, .. } => break,
            ServerFrame::RequestError { message, .. } => panic!("turn 2 failed: {message}"),
            _ => {}
        }
    }

    // Wait for async refill to create standby s3.
    let refill3_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < refill3_deadline {
        let rxs = fake.rx_methods();
        if rxs.iter().filter(|m| m["method"] == "session/new").count() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let final_rxs = fake.rx_methods();
    let prompt_sids: Vec<&str> = final_rxs
        .iter()
        .filter(|m| m["method"] == "session/prompt")
        .filter_map(|m| m["params"]["sessionId"].as_str())
        .collect();
    assert_eq!(
        prompt_sids,
        vec!["s1", "s2"],
        "Turn 1 must reuse standby s1 and Turn 2 must reuse refilled standby s2"
    );

    let closed_sids: Vec<&str> = final_rxs
        .iter()
        .filter(|m| m["method"] == "session/close")
        .filter_map(|m| m["params"]["sessionId"].as_str())
        .collect();
    assert!(closed_sids.contains(&"s1") && closed_sids.contains(&"s2"));
    assert_eq!(fake.spawn_count(), 1, "both turns share 1 persistent agy acp process");
    assert!(
        final_rxs
            .iter()
            .filter(|m| m["method"] == "session/new")
            .count()
            >= 3,
        "standby s3 must refill asynchronously after Turn 2"
    );

    let _ = server.shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
}

#[tokio::test]
async fn supports_concurrent_coach_and_lookup_sessions_on_single_acp_process() {
    use herdr_coach::config::coach_config::{AntigravityAcpConfig, TimeoutConfig};
    use herdr_coach::provider::acp::AntigravityAcpAdapter;
    use herdr_coach::provider::{CoachProvider, CoachTask, CompletionRequest};
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    let sandbox = TempDir::new().unwrap();
    let coach_home = sandbox.path().join("coach-home");
    std::fs::create_dir_all(&coach_home).unwrap();
    let fake = FakeAgyInstance::install(
        sandbox.path(),
        serde_json::json!({
            "mode": "concurrent_interleaved",
            "chunk_delay_ms": 20,
            "chunks": ["{\"status\":\"rewrite\",", "\"rewrite\":\"Coach output\",", "\"chips\":[],\"notes\":[]}"],
            "lookup_chunks": ["{\"kind\":\"word\",\"headword\":\"idempotent\",", "\"ipa\":\"\",\"pos\":\"adj.\",", "\"meaning\":\"幂等的\",\"note\":\"\",\"glosses\":[]}"]
        }),
    );

    let adapter = Arc::new(AntigravityAcpAdapter::new(AntigravityAcpConfig {
        name: "antigravity".to_string(),
        binary_path: fake.bin_path.clone(),
        model: "gemini-helium".to_string(),
        thought_level: "low".to_string(),
        auth: AntigravityAuth::AgyLogin,
        secrets_api_key: None,
        coach_home,
        timeouts: TimeoutConfig {
            warmup_ms: 5_000,
            ttft_ms: 5_000,
            chunk_idle_ms: 5_000,
            total_ms: 10_000,
        },
    }));
    adapter.warmup().await.expect("warmup");

    let t0 = Instant::now();

    let a_coach = Arc::clone(&adapter);
    let coach_fut = tokio::spawn(async move {
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let req = CompletionRequest {
            task: CoachTask::PromptCoaching,
            system_prompt: SYSTEM_PROMPT_V1.to_string(),
            user_prompt: "<task>prompt_coaching</task>\n<prompt_draft>fix bug</prompt_draft>"
                .to_string(),
            temperature: 0.2,
            max_tokens: 256,
            json_schema_name: "prompt_coaching_v1",
            json_schema: serde_json::json!({}),
        };
        let handle = tokio::spawn(async move {
            a_coach
                .stream_completion(req, tx, CancellationToken::new())
                .await
        });
        let mut out = String::new();
        while let Some(c) = rx.recv().await {
            out.push_str(&c);
        }
        handle.await.unwrap().expect("coach completion");
        out
    });

    let a_lookup = Arc::clone(&adapter);
    let lookup_fut = tokio::spawn(async move {
        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let req = CompletionRequest {
            task: CoachTask::SelectionLookup,
            system_prompt: SYSTEM_PROMPT_V1.to_string(),
            user_prompt:
                "<task>selection_lookup</task>\n<selection>idempotent</selection>".to_string(),
            temperature: 0.1,
            max_tokens: 200,
            json_schema_name: "selection_lookup_v1",
            json_schema: serde_json::json!({}),
        };
        let handle = tokio::spawn(async move {
            a_lookup
                .stream_completion(req, tx, CancellationToken::new())
                .await
        });
        let mut out = String::new();
        while let Some(c) = rx.recv().await {
            out.push_str(&c);
        }
        handle.await.unwrap().expect("lookup completion");
        out
    });

    let (coach_out, lookup_out) = tokio::join!(coach_fut, lookup_fut);
    let coach_out = coach_out.unwrap();
    let lookup_out = lookup_out.unwrap();

    // Fake binary holds a 2-party Condvar barrier for 3s if serialized; concurrent execution passes well under 1.5s.
    assert!(
        t0.elapsed() < Duration::from_millis(1_500),
        "coach and lookup sessions must execute concurrently, elapsed={:?}",
        t0.elapsed()
    );
    assert!(coach_out.contains("\"Coach output\""), "coach_out={coach_out}");
    assert!(lookup_out.contains("\"idempotent\""), "lookup_out={lookup_out}");

    assert_eq!(fake.spawn_count(), 1, "concurrent sessions must multiplex on 1 agy acp process");
    let rxs = fake.rx_methods();
    let prompt_sids: std::collections::HashSet<&str> = rxs
        .iter()
        .filter(|m| m["method"] == "session/prompt")
        .filter_map(|m| m["params"]["sessionId"].as_str())
        .collect();
    assert_eq!(
        prompt_sids.len(),
        2,
        "coach and lookup must use distinct ACP sessionIds: {prompt_sids:?}"
    );

    let closed_sids: std::collections::HashSet<&str> = rxs
        .iter()
        .filter(|m| m["method"] == "session/close")
        .filter_map(|m| m["params"]["sessionId"].as_str())
        .collect();
    for sid in &prompt_sids {
        assert!(closed_sids.contains(sid), "session {sid} must be closed");
    }

    adapter.shutdown().await;
}

#[tokio::test]
async fn sends_session_cancel_on_latest_wins_and_explicit_request_cancel_over_seam_1() {
    let sandbox = TempDir::new().unwrap();
    let coach_home = sandbox.path().join("coach-home");
    std::fs::create_dir_all(&coach_home).unwrap();
    let fake = FakeAgyInstance::install(
        sandbox.path(),
        serde_json::json!({
            "mode": "normal",
            "chunk_delay_ms": 2500,
            "slow_prompt_match": "SLOW_DRAFT",
            "chunks": [
                "{\"status\":\"rewrite\",\"rewrite\":\"First ",
                "part completed.\",\"chips\":[],\"notes\":[]}"
            ]
        }),
    );

    std::fs::write(
        coach_home.join("config.toml"),
        format!(
            "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\n",
            serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    let server = RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home,
        auth_timeout: Duration::from_secs(5),
        idle_grace: Duration::from_secs(10),
    })
    .await
    .unwrap();

    let (mut ws, init_st) = connect_and_auth_with_status(server.addr).await;
    wait_for_ready_status(&mut ws, init_st).await;

    // Part A: Latest-wins implicit cancellation -> sends session/cancel for superseded session
    let t0 = Instant::now();
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::CoachRequest {
            request_id: 1,
            draft: "SLOW_DRAFT superseded".to_string(),
            bypass_cache: false,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    // Wait for req 1 to start streaming
    loop {
        match next_server_frame(&mut ws).await {
            ServerFrame::CoachStatus { request_id: 1, .. } => break,
            ServerFrame::StatusUpdate { .. } => continue,
            other => panic!("expected CoachStatus for req 1, got {other:?}"),
        }
    }

    // Supersede immediately with fast req 2
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::CoachRequest {
            request_id: 2,
            draft: "fast replacement draft".to_string(),
            bypass_cache: false,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    loop {
        match next_server_frame(&mut ws).await {
            ServerFrame::CoachDone { request_id: 1, .. } => {
                panic!("superseded req 1 must not complete");
            }
            ServerFrame::CoachDone { request_id: 2, .. } => break,
            _ => {}
        }
    }
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "latest-wins must not wait for 2.5s stalled req 1: {:?}",
        t0.elapsed()
    );

    // Part B: Explicit request.cancel -> sends session/cancel and confirms request.cancelled
    let t1 = Instant::now();
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::CoachRequest {
            request_id: 3,
            draft: "SLOW_DRAFT explicit cancel".to_string(),
            bypass_cache: false,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    loop {
        match next_server_frame(&mut ws).await {
            ServerFrame::CoachStatus { request_id: 3, .. } => break,
            ServerFrame::StatusUpdate { .. } => continue,
            other => panic!("expected CoachStatus for req 3, got {other:?}"),
        }
    }

    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::RequestCancel {
            lane: RequestLane::Coach,
            request_id: 3,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    loop {
        match next_server_frame(&mut ws).await {
            ServerFrame::RequestCancelled {
                lane: RequestLane::Coach,
                request_id: 3,
            } => break,
            ServerFrame::CoachRewriteDelta { request_id: 3, .. }
            | ServerFrame::StatusUpdate { .. } => continue,
            other => panic!("expected RequestCancelled for req 3, got {other:?}"),
        }
    }
    assert!(
        t1.elapsed() < Duration::from_secs(1),
        "explicit cancel must return immediately: {:?}",
        t1.elapsed()
    );

    // Verify both cancellations dispatched ACP `session/cancel`
    tokio::time::sleep(Duration::from_millis(50)).await;
    let cancel_count = fake
        .rx_methods()
        .iter()
        .filter(|m| m["method"] == "session/cancel")
        .count();
    assert!(
        cancel_count >= 2,
        "both latest-wins and explicit cancel must send session/cancel, got {cancel_count}"
    );

    let _ = server.shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
}

#[tokio::test]
async fn maps_acp_auth_32000_and_resource_exhausted_without_retrying() {
    // Part A: -32000 -> auth_failed hinting `agy login`, zero retries
    {
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let fake = FakeAgyInstance::install(
            sandbox.path(),
            serde_json::json!({
                "mode": "auth_error",
                "auth_error_on_prompt": true
            }),
        );

        std::fs::write(
            coach_home.join("config.toml"),
            format!(
                "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\n",
                serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
            ),
        )
        .unwrap();

        let server = RunningWsServer::start(WsServerConfig {
            token: test_token(),
            coach_home,
            auth_timeout: Duration::from_secs(5),
            idle_grace: Duration::from_secs(10),
        })
        .await
        .unwrap();

        let (mut ws, init_st) = connect_and_auth_with_status(server.addr).await;
        wait_for_ready_status(&mut ws, init_st).await;

        ws.send(Message::Text(
            serde_json::to_string(&ClientFrame::CoachRequest {
                request_id: 50,
                draft: "check auth error mapping".to_string(),
                bypass_cache: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

        loop {
            match next_server_frame(&mut ws).await {
                ServerFrame::StatusUpdate { .. } => continue,
                ServerFrame::RequestError {
                    lane: RequestLane::Coach,
                    request_id: 50,
                    error_class: ErrorClass::AuthFailed,
                    hint,
                    retryable,
                    ..
                } => {
                    assert!(
                        hint.contains("agy login"),
                        "auth_failed hint must mention `agy login`, got: {hint}"
                    );
                    assert!(!retryable);
                    break;
                }
                other => panic!("expected AuthFailed for -32000, got {other:?}"),
            }
        }

        assert_eq!(fake.spawn_count(), 1, "auth error must not trigger restart");
        assert_eq!(
            fake.rx_methods()
                .iter()
                .filter(|m| m["method"] == "session/prompt")
                .count(),
            1,
            "auth error must never auto-retry"
        );

        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }

    // Part A2: -32000 on session/new during warmup transitions status to Error and maps turn to auth_failed
    {
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let fake = FakeAgyInstance::install(
            sandbox.path(),
            serde_json::json!({
                "mode": "auth_error",
                "auth_error_on_prompt": false
            }),
        );

        std::fs::write(
            coach_home.join("config.toml"),
            format!(
                "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\n",
                serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
            ),
        )
        .unwrap();

        let server = RunningWsServer::start(WsServerConfig {
            token: test_token(),
            coach_home,
            auth_timeout: Duration::from_secs(5),
            idle_grace: Duration::from_secs(10),
        })
        .await
        .unwrap();

        let (mut ws, _) = connect_and_auth_with_status(server.addr).await;
        ws.send(Message::Text(
            serde_json::to_string(&ClientFrame::CoachRequest {
                request_id: 52,
                draft: "check warmup session/new auth error".to_string(),
                bypass_cache: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

        loop {
            match next_server_frame(&mut ws).await {
                ServerFrame::StatusUpdate { .. } => continue,
                ServerFrame::RequestError {
                    lane: RequestLane::Coach,
                    request_id: 52,
                    error_class: ErrorClass::AuthFailed,
                    hint,
                    ..
                } => {
                    assert!(hint.contains("agy login"), "hint={hint}");
                    break;
                }
                other => panic!("expected AuthFailed for session/new -32000, got {other:?}"),
            }
        }

        assert_eq!(fake.spawn_count(), 1);
        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }

    // Part B: RESOURCE_EXHAUSTED -> quota_or_rate_limited with 5m cooldown, zero retries
    {
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let fake = FakeAgyInstance::install(
            sandbox.path(),
            serde_json::json!({ "mode": "quota_error" }),
        );

        std::fs::write(
            coach_home.join("config.toml"),
            format!(
                "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\n",
                serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
            ),
        )
        .unwrap();

        let server = RunningWsServer::start(WsServerConfig {
            token: test_token(),
            coach_home,
            auth_timeout: Duration::from_secs(5),
            idle_grace: Duration::from_secs(10),
        })
        .await
        .unwrap();

        let (mut ws, init_st) = connect_and_auth_with_status(server.addr).await;
        wait_for_ready_status(&mut ws, init_st).await;

        ws.send(Message::Text(
            serde_json::to_string(&ClientFrame::CoachRequest {
                request_id: 51,
                draft: "check quota error mapping".to_string(),
                bypass_cache: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

        loop {
            match next_server_frame(&mut ws).await {
                ServerFrame::StatusUpdate { .. } => continue,
                ServerFrame::RequestError {
                    lane: RequestLane::Coach,
                    request_id: 51,
                    error_class: ErrorClass::QuotaOrRateLimited,
                    cooldown_ms,
                    retryable,
                    ..
                } => {
                    assert_eq!(cooldown_ms, Some(5 * 60 * 1000));
                    assert!(!retryable);
                    break;
                }
                other => panic!("expected QuotaOrRateLimited for RESOURCE_EXHAUSTED, got {other:?}"),
            }
        }

        assert_eq!(fake.spawn_count(), 1, "quota error must not trigger restart");
        assert_eq!(
            fake.rx_methods()
                .iter()
                .filter(|m| m["method"] == "session/prompt")
                .count(),
            1,
            "quota error must never auto-retry"
        );

        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }
}

#[tokio::test]
async fn auto_restarts_once_on_pre_first_token_crash_but_never_retries_mid_stream_crash() {
    // Part A: Pre-first-token crash #1 silently restarts with backoff and succeeds seamlessly
    {
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let fake = FakeAgyInstance::install(
            sandbox.path(),
            serde_json::json!({
                "mode": "normal",
                "crash_before_first_chunk_spawns": 1
            }),
        );

        std::fs::write(
            coach_home.join("config.toml"),
            format!(
                "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\n",
                serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
            ),
        )
        .unwrap();

        let server = RunningWsServer::start(WsServerConfig {
            token: test_token(),
            coach_home,
            auth_timeout: Duration::from_secs(5),
            idle_grace: Duration::from_secs(10),
        })
        .await
        .unwrap();

        let (mut ws, init_st) = connect_and_auth_with_status(server.addr).await;
        wait_for_ready_status(&mut ws, init_st).await;

        ws.send(Message::Text(
            serde_json::to_string(&ClientFrame::CoachRequest {
                request_id: 60,
                draft: "recover silently from pre-first-token crash".to_string(),
                bypass_cache: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

        loop {
            match next_server_frame(&mut ws).await {
                ServerFrame::CoachDone {
                    request_id: 60,
                    final_rewrite,
                    ..
                } => {
                    assert_eq!(final_rewrite, "Refactor the reconnection logic cleanly.");
                    break;
                }
                ServerFrame::RequestError { message, .. } => {
                    panic!("pre-first-token crash #1 must auto-restart and succeed, got: {message}")
                }
                _ => {}
            }
        }
        assert_eq!(fake.spawn_count(), 2, "must restart crashed agy acp once");

        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }

    // Part B: Mid-stream crash (after first chunk) must NOT auto-retry
    {
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let fake = FakeAgyInstance::install(
            sandbox.path(),
            serde_json::json!({
                "mode": "normal",
                "crash_after_first_chunk_spawns": 1
            }),
        );

        std::fs::write(
            coach_home.join("config.toml"),
            format!(
                "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\n",
                serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
            ),
        )
        .unwrap();

        let server = RunningWsServer::start(WsServerConfig {
            token: test_token(),
            coach_home,
            auth_timeout: Duration::from_secs(5),
            idle_grace: Duration::from_secs(10),
        })
        .await
        .unwrap();

        let (mut ws, init_st) = connect_and_auth_with_status(server.addr).await;
        wait_for_ready_status(&mut ws, init_st).await;

        ws.send(Message::Text(
            serde_json::to_string(&ClientFrame::CoachRequest {
                request_id: 61,
                draft: "do not auto-retry after partial output".to_string(),
                bypass_cache: false,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();

        loop {
            match next_server_frame(&mut ws).await {
                ServerFrame::RequestError {
                    lane: RequestLane::Coach,
                    request_id: 61,
                    error_class: ErrorClass::TransientOrProcessError,
                    ..
                } => break,
                ServerFrame::CoachDone { .. } => {
                    panic!("mid-stream crash must not silently retry into CoachDone");
                }
                _ => {}
            }
        }
        assert_eq!(fake.spawn_count(), 1, "mid-stream crash must not auto-restart");

        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }
}

#[tokio::test]
async fn opens_circuit_breaker_after_3_crashes_in_60s_and_resets_on_manual_retry() {
    let sandbox = TempDir::new().unwrap();
    let coach_home = sandbox.path().join("coach-home");
    std::fs::create_dir_all(&coach_home).unwrap();
    let fake = FakeAgyInstance::install(
        sandbox.path(),
        serde_json::json!({
            "mode": "normal",
            "crash_before_first_chunk_spawns": 3
        }),
    );

    std::fs::write(
        coach_home.join("config.toml"),
        format!(
            "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\n",
            serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    let server = RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home,
        auth_timeout: Duration::from_secs(5),
        idle_grace: Duration::from_secs(10),
    })
    .await
    .unwrap();

    let (mut ws, init_st) = connect_and_auth_with_status(server.addr).await;
    wait_for_ready_status(&mut ws, init_st).await;
    assert_eq!(fake.spawn_count(), 1);

    // Request 1: spawn #1 crashes (crash 1) -> silent retry -> spawn #2 crashes (crash 2) -> error
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::CoachRequest {
            request_id: 70,
            draft: "trigger crashes 1 and 2".to_string(),
            bypass_cache: false,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    loop {
        match next_server_frame(&mut ws).await {
            ServerFrame::RequestError {
                request_id: 70,
                error_class: ErrorClass::TransientOrProcessError,
                ..
            } => break,
            ServerFrame::StatusUpdate { .. } => continue,
            other => panic!("expected transient crash error for req 70, got {other:?}"),
        }
    }
    assert_eq!(fake.spawn_count(), 2);

    // Request 2: spawn #3 crashes (crash 3 in 60s -> OPENS circuit breaker, broadcasts Error health)
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::CoachRequest {
            request_id: 71,
            draft: "trigger crash 3 to open circuit breaker".to_string(),
            bypass_cache: false,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    let mut saw_error_health = false;
    loop {
        match next_server_frame(&mut ws).await {
            ServerFrame::StatusUpdate {
                health: DaemonHealth::Error,
                ..
            } => saw_error_health = true,
            ServerFrame::StatusUpdate { .. } => continue,
            ServerFrame::RequestError {
                request_id: 71,
                error_class: ErrorClass::TransientOrProcessError,
                message,
                ..
            } => {
                assert!(
                    message.to_lowercase().contains("circuit breaker"),
                    "3rd crash error must report circuit breaker open: {message}"
                );
                break;
            }
            other => panic!("expected circuit breaker error for req 71, got {other:?}"),
        }
    }
    assert_eq!(fake.spawn_count(), 3, "3rd crash must not auto-retry past open breaker");

    // Request 3 (non-manual, bypass_cache=false): fails fast WITHOUT spawning agy acp!
    let t_fast = Instant::now();
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::CoachRequest {
            request_id: 72,
            draft: "must fail fast while circuit open".to_string(),
            bypass_cache: false,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    loop {
        match next_server_frame(&mut ws).await {
            ServerFrame::StatusUpdate {
                health: DaemonHealth::Error,
                ..
            } => saw_error_health = true,
            ServerFrame::StatusUpdate { .. } => continue,
            ServerFrame::RequestError {
                request_id: 72,
                error_class: ErrorClass::TransientOrProcessError,
                message,
                ..
            } => {
                assert!(
                    message.to_lowercase().contains("circuit breaker"),
                    "open breaker must fail fast with circuit breaker message: {message}"
                );
                break;
            }
            other => panic!("expected fast-fail circuit breaker error for req 72, got {other:?}"),
        }
    }
    assert!(t_fast.elapsed() < Duration::from_millis(250));
    assert_eq!(
        fake.spawn_count(),
        3,
        "must NOT spawn agy acp while circuit breaker is open"
    );
    assert!(saw_error_health, "open circuit breaker must broadcast Error health");

    // Request 4 (manual Retry with bypass_cache=true): resets circuit breaker -> spawns #4 -> succeeds & restores Ready!
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::CoachRequest {
            request_id: 73,
            draft: "manual retry resets circuit breaker".to_string(),
            bypass_cache: true,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    let mut saw_recovered_ready = false;
    loop {
        match next_server_frame(&mut ws).await {
            ServerFrame::StatusUpdate {
                health: DaemonHealth::Ready,
                ..
            } => saw_recovered_ready = true,
            ServerFrame::CoachDone {
                request_id: 73,
                final_rewrite,
                ..
            } => {
                assert_eq!(final_rewrite, "Refactor the reconnection logic cleanly.");
                break;
            }
            ServerFrame::RequestError { message, .. } => {
                panic!("manual retry must reset circuit breaker and succeed, got: {message}")
            }
            _ => {}
        }
    }
    assert_eq!(fake.spawn_count(), 4, "manual retry must spawn fresh agy acp");
    assert!(saw_recovered_ready, "recovery after manual retry must broadcast Ready health");

    let _ = server.shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
}

#[test]
fn circuit_breaker_tracks_exact_3_in_60s_window_and_stays_open_until_reset() {
    use herdr_coach::provider::acp::circuit_breaker::{
        CircuitBreaker, DEFAULT_CRASH_WINDOW, DEFAULT_MAX_CRASHES,
    };

    let mut cb = CircuitBreaker::new(DEFAULT_MAX_CRASHES, DEFAULT_CRASH_WINDOW);
    let t0 = Instant::now();

    // 2 crashes within window -> not tripped, increasing backoff
    let c1 = cb.record_crash(t0, "crash 1");
    assert!(!c1.tripped && c1.recent_crashes == 1 && c1.restart_backoff.is_some());
    let c2 = cb.record_crash(t0 + Duration::from_secs(20), "crash 2");
    assert!(!c2.tripped && c2.recent_crashes == 2 && c2.restart_backoff > c1.restart_backoff);
    assert!(!cb.is_open());

    // After 61s from crash 1 (and >60s from crash 2 at t0+85s), window expires -> does NOT trip
    let c3_expired = cb.record_crash(t0 + Duration::from_secs(85), "crash 3 after window");
    assert!(!c3_expired.tripped);
    assert_eq!(c3_expired.recent_crashes, 1);
    assert!(!cb.is_open());

    // 3 crashes within 60s -> trips open
    let _ = cb.record_crash(t0 + Duration::from_secs(100), "w2 crash 2");
    let tripped = cb.record_crash(t0 + Duration::from_secs(144), "w2 crash 3");
    assert!(tripped.tripped);
    assert_eq!(tripped.recent_crashes, 3);
    assert!(tripped.restart_backoff.is_none());
    assert!(cb.is_open());

    // Stays open until explicit reset (manual retry / config reload / doctor)
    assert!(cb.is_open());
    cb.reset();
    assert!(!cb.is_open());
    assert_eq!(cb.recent_crash_count(t0 + Duration::from_secs(145)), 0);
}
