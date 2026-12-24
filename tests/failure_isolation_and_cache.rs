use futures_util::{SinkExt, StreamExt};
use herdr_coach::assets::PROTOCOL_VERSION;
use herdr_coach::config::coach_config::{
    load_coach_config_from_str, ResolvedBackend, DEFAULT_CHUNK_IDLE_MS, DEFAULT_LOCAL_TTFT_MS,
    DEFAULT_TOTAL_MS, DEFAULT_TTFT_MS, DEFAULT_WARMUP_MS,
};
use herdr_coach::provider::ErrorClass;
use herdr_coach::ws::protocol::{
    ClientFrame, CoachStatus, DaemonHealth, LookupKind, RequestLane, ServerFrame,
};
use herdr_coach::ws::{RunningWsServer, WsServerConfig};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

fn test_token() -> String {
    "0123456789abcdef".repeat(4)
}

#[derive(Debug, Clone)]
struct CapturedHttpRequest {
    #[allow(dead_code)]
    method: String,
    #[allow(dead_code)]
    path: String,
    #[allow(dead_code)]
    headers: HashMap<String, String>,
    body: Value,
}

#[derive(Debug, Clone)]
enum StubResponse {
    Sse {
        chunks: Vec<(u64, String)>,
    },
    Status {
        code: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    #[allow(dead_code)]
    DropBeforeHeaders,
    #[allow(dead_code)]
    DropAfterChunks {
        chunks: Vec<(u64, String)>,
    },
}

type DynamicHandler = Arc<dyn Fn(&CapturedHttpRequest, usize) -> StubResponse + Send + Sync>;

struct LoopbackHttpStub {
    addr: std::net::SocketAddr,
    captured: Arc<Mutex<Vec<CapturedHttpRequest>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl LoopbackHttpStub {
    async fn start(responses: Vec<StubResponse>) -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        Self::start_with_handler(Arc::new(move |_req, _idx| {
            queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(StubResponse::Status {
                    code: 500,
                    headers: Vec::new(),
                    body: "No stub response left".to_string(),
                })
        }))
        .await
    }

    async fn start_with_handler(handler: DynamicHandler) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let cap = Arc::clone(&captured_clone);
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let Some(req) = read_http_request(&mut stream).await else {
                        return;
                    };
                    let idx = {
                        let mut guard = cap.lock().unwrap();
                        let i = guard.len();
                        guard.push(req.clone());
                        i
                    };
                    let resp = h(&req, idx);
                    match resp {
                        StubResponse::DropBeforeHeaders => {
                            drop(stream);
                        }
                        StubResponse::Status {
                            code,
                            headers,
                            body,
                        } => {
                            let mut head = format!(
                                "HTTP/1.1 {code} ERR\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                                body.len()
                            );
                            for (k, v) in headers {
                                head.push_str(&format!("{k}: {v}\r\n"));
                            }
                            head.push_str("\r\n");
                            let _ = stream.write_all(head.as_bytes()).await;
                            let _ = stream.write_all(body.as_bytes()).await;
                            let _ = stream.flush().await;
                        }
                        StubResponse::Sse { chunks } => {
                            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                            if stream.write_all(header.as_bytes()).await.is_err() {
                                return;
                            }
                            let _ = stream.flush().await;
                            for (delay_ms, payload) in chunks {
                                if delay_ms > 0 {
                                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                                }
                                if stream.write_all(payload.as_bytes()).await.is_err() {
                                    return;
                                }
                                if stream.flush().await.is_err() {
                                    return;
                                }
                            }
                        }
                        StubResponse::DropAfterChunks { chunks } => {
                            let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                            if stream.write_all(header.as_bytes()).await.is_err() {
                                return;
                            }
                            let _ = stream.flush().await;
                            for (delay_ms, payload) in chunks {
                                if delay_ms > 0 {
                                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                                }
                                let frame = format!("{:x}\r\n{}\r\n", payload.len(), payload);
                                if stream.write_all(frame.as_bytes()).await.is_err() {
                                    return;
                                }
                                if stream.flush().await.is_err() {
                                    return;
                                }
                            }
                            // Close abruptly WITHOUT sending terminating `0\r\n\r\n` chunk so HTTP client sees an incomplete stream error!
                            drop(stream);
                        }
                    }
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

    fn request_count(&self) -> usize {
        self.captured.lock().unwrap().len()
    }
}

impl Drop for LoopbackHttpStub {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<CapturedHttpRequest> {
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
    let head_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head_str.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut headers = HashMap::new();
    let mut content_len: usize = 0;
    for line in lines {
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

    Some(CapturedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn sse_delta(content: &str) -> String {
    let chunk = serde_json::json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": { "content": content },
            "finish_reason": null
        }]
    });
    format!("data: {chunk}\n\n")
}

fn sse_done() -> String {
    "data: [DONE]\n\n".to_string()
}

fn sse_json(payload: Value) -> StubResponse {
    StubResponse::Sse {
        chunks: vec![(0, sse_delta(&payload.to_string())), (0, sse_done())],
    }
}

async fn connect_and_auth(
    addr: std::net::SocketAddr,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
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
    assert!(matches!(parsed, ServerFrame::AuthOk { .. }), "got {parsed:?}");
    ws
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

async fn run_coach_until_done(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    request_id: u64,
    draft: &str,
    bypass_cache: bool,
) -> ServerFrame {
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::CoachRequest {
            request_id,
            draft: draft.to_string(),
            bypass_cache,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    loop {
        let frame = next_server_frame(ws).await;
        match &frame {
            ServerFrame::CoachDone { request_id: id, .. }
            | ServerFrame::RequestError { request_id: id, .. }
                if *id == request_id =>
            {
                return frame;
            }
            _ => {}
        }
    }
}

async fn run_lookup_until_done(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    request_id: u64,
    selection: &str,
    context_before: &str,
    context_after: &str,
    bypass_cache: bool,
) -> ServerFrame {
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::LookupRequest {
            request_id,
            selection: selection.to_string(),
            context_before: context_before.to_string(),
            context_after: context_after.to_string(),
            bypass_cache,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    loop {
        let frame = next_server_frame(ws).await;
        match &frame {
            ServerFrame::LookupDone { request_id: id, .. }
            | ServerFrame::RequestError { request_id: id, .. }
                if *id == request_id =>
            {
                return frame;
            }
            _ => {}
        }
    }
}

fn list_files_recursive(dir: &std::path::Path) -> Vec<String> {
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                files.extend(list_files_recursive(&p));
            } else {
                files.push(p.file_name().unwrap().to_string_lossy().to_string());
            }
        }
    }
    files.sort();
    files
}

// ============================================================================
// Slice 1: Zero-Quota In-Memory LRU Caches (Seam 1)
// ============================================================================

#[tokio::test]
async fn coach_lru_caches_by_masked_draft_restores_tier2_supports_bypass_evicts_at_64_and_writes_zero_disk() {
    let stub = LoopbackHttpStub::start_with_handler(Arc::new(|req, idx| {
        let user_msg = req.body["messages"][1]["content"]
            .as_str()
            .unwrap_or_default();
        if user_msg.contains("{{CODE_0}}") {
            sse_json(serde_json::json!({
                "status": "rewrite",
                "rewrite": format!("Please debug this snippet (rev {idx}):\n{{{{CODE_0}}}}"),
                "chips": [],
                "notes": ["代码占位符保持原样"]
            }))
        } else {
            sse_json(serde_json::json!({
                "status": "rewrite",
                "rewrite": format!("Refined draft (rev {idx})."),
                "chips": [],
                "notes": []
            }))
        }
    }))
    .await;

    let coach_home = TempDir::new().unwrap();
    std::fs::write(
        coach_home.path().join("config.toml"),
        format!(
            "[coach]\nbackend = \"ollama\"\n\n[backends.ollama]\nbase_url = \"{}\"\nmodel = \"qwen3:4b\"\n",
            stub.base_url()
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

    let mut ws = connect_and_auth(server.addr).await;

    // 1. First request with Tier-2 code block A -> miss (cached: false)
    let draft_a = "help debug this\n```rust\nlet alpha = 1;\n```";
    match run_coach_until_done(&mut ws, 1, draft_a, false).await {
        ServerFrame::CoachDone {
            status: CoachStatus::Rewrite,
            final_rewrite,
            cached,
            ..
        } => {
            assert!(!cached);
            assert!(final_rewrite.contains("let alpha = 1;"));
            assert!(final_rewrite.contains("(rev 0)"));
        }
        other => panic!("expected CoachDone, got {other:?}"),
    }
    assert_eq!(stub.request_count(), 1);

    // 2. Second request with SAME masked_draft but DIFFERENT Tier-2 code block B -> CACHE HIT!
    // Must hit zero-quota cache (0 new HTTP calls) AND restore code block B (not A)!
    let draft_b = "help debug this\n```rust\nlet beta = 2;\n```";
    match run_coach_until_done(&mut ws, 2, draft_b, false).await {
        ServerFrame::CoachDone {
            status: CoachStatus::Rewrite,
            final_rewrite,
            preview_rewrite,
            cached,
            timing_ms,
            ..
        } => {
            assert!(cached, "same masked_draft must hit Prompt Coaching LRU cache");
            assert!(
                final_rewrite.contains("let beta = 2;") && !final_rewrite.contains("let alpha = 1;"),
                "cache hit must restore current draft's Tier-2 block, got: {final_rewrite}"
            );
            assert!(
                preview_rewrite.contains("[code · 3 lines]"),
                "preview must render Tier-2 pill, got: {preview_rewrite}"
            );
            assert!(timing_ms.total < 500);
        }
        other => panic!("expected cached CoachDone, got {other:?}"),
    }
    assert_eq!(stub.request_count(), 1, "cache hit must make zero backend calls");

    // 3. Explicit Retry with bypass_cache=true -> calls backend fresh and updates cache
    match run_coach_until_done(&mut ws, 3, draft_a, true).await {
        ServerFrame::CoachDone {
            final_rewrite,
            cached,
            ..
        } => {
            assert!(!cached, "bypass_cache=true must bypass LRU cache");
            assert!(final_rewrite.contains("(rev 1)"));
            assert!(final_rewrite.contains("let alpha = 1;"));
        }
        other => panic!("expected fresh CoachDone on bypass_cache, got {other:?}"),
    }
    assert_eq!(stub.request_count(), 2);

    // Subsequent normal request sees the refreshed entry (rev 1) from cache
    match run_coach_until_done(&mut ws, 4, draft_a, false).await {
        ServerFrame::CoachDone {
            final_rewrite,
            cached,
            ..
        } => {
            assert!(cached);
            assert!(final_rewrite.contains("(rev 1)"));
        }
        other => panic!("expected refreshed cached CoachDone, got {other:?}"),
    }
    assert_eq!(stub.request_count(), 2);

    // 4. Capacity 64 + true LRU eviction (touching oldest entry promotes it to MRU)
    let mut req_id = 100u64;
    for i in 0..64 {
        let draft = format!("please polish unique prompt number {i}");
        match run_coach_until_done(&mut ws, req_id, &draft, false).await {
            ServerFrame::CoachDone { cached, .. } => assert!(!cached, "seed {i} should miss"),
            other => panic!("seed {i} failed: {other:?}"),
        }
        req_id += 1;
    }
    let count_after_seed = stub.request_count();
    assert_eq!(count_after_seed, 2 + 64);

    // Touch entry 0 -> promotes entry 0 to MRU so entry 1 becomes LRU!
    match run_coach_until_done(&mut ws, req_id, "please polish unique prompt number 0", false).await
    {
        ServerFrame::CoachDone { cached, .. } => {
            assert!(cached, "entry 0 must still be in 64-entry cache")
        }
        other => panic!("expected cached entry 0, got {other:?}"),
    }
    req_id += 1;
    assert_eq!(stub.request_count(), count_after_seed);

    // Insert 65th entry -> evicts entry 1 (LRU), keeping entry 0 (MRU)
    match run_coach_until_done(&mut ws, req_id, "please polish unique prompt number 64", false)
        .await
    {
        ServerFrame::CoachDone { cached, .. } => assert!(!cached),
        other => panic!("expected miss for entry 64, got {other:?}"),
    }
    req_id += 1;
    assert_eq!(stub.request_count(), count_after_seed + 1);

    // Entry 0 MUST still hit; Entry 1 MUST miss (evicted)
    match run_coach_until_done(&mut ws, req_id, "please polish unique prompt number 0", false).await
    {
        ServerFrame::CoachDone { cached, .. } => {
            assert!(cached, "touched entry 0 must survive LRU eviction")
        }
        other => panic!("expected entry 0 hit, got {other:?}"),
    }
    req_id += 1;
    assert_eq!(stub.request_count(), count_after_seed + 1);

    match run_coach_until_done(&mut ws, req_id, "please polish unique prompt number 1", false).await
    {
        ServerFrame::CoachDone { cached, .. } => {
            assert!(!cached, "least-recently-used entry 1 must be evicted at capacity 64")
        }
        other => panic!("expected entry 1 miss, got {other:?}"),
    }
    assert_eq!(stub.request_count(), count_after_seed + 2);

    // 5. Strictly in-memory: zero cache files persisted under coach_home
    assert_eq!(
        list_files_recursive(coach_home.path()),
        vec!["config.toml".to_string()],
        "LRU caches must have zero disk persistence"
    );

    server.handle.abort();
}

#[tokio::test]
async fn lookup_lru_separates_context_fingerprint_supports_bypass_evicts_at_256_and_writes_zero_disk() {
    let stub = LoopbackHttpStub::start_with_handler(Arc::new(|req, idx| {
        let user_msg = req.body["messages"][1]["content"]
            .as_str()
            .unwrap_or_default();
        let meaning = if user_msg.contains("git") {
            format!("提交（代码变更 #{idx}）")
        } else if user_msg.contains("deadline") {
            format!("承诺（履行截止时间 #{idx}）")
        } else {
            format!("通用释义 #{idx}")
        };
        sse_json(serde_json::json!({
            "kind": "word",
            "headword": "term",
            "ipa": "",
            "pos": "v.",
            "meaning": meaning,
            "note": "",
            "glosses": []
        }))
    }))
    .await;

    let coach_home = TempDir::new().unwrap();
    std::fs::write(
        coach_home.path().join("config.toml"),
        format!(
            "[coach]\nbackend = \"ollama\"\n\n[backends.ollama]\nbase_url = \"{}\"\nmodel = \"qwen3:4b\"\n",
            stub.base_url()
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

    let mut ws = connect_and_auth(server.addr).await;

    // 1. "commit" in git context -> miss
    match run_lookup_until_done(
        &mut ws,
        1,
        "commit",
        "Run git",
        "to record staged changes.",
        false,
    )
    .await
    {
        ServerFrame::LookupDone {
            kind: LookupKind::Word,
            meaning,
            cached,
            ..
        } => {
            assert!(!cached);
            assert!(meaning.contains("提交"));
        }
        other => panic!("expected LookupDone, got {other:?}"),
    }
    assert_eq!(stub.request_count(), 1);

    // 2. Normalized selection & whitespace-normalized context -> CACHE HIT
    match run_lookup_until_done(
        &mut ws,
        2,
        "  Commit  ",
        "  Run   git ",
        "to  record   staged changes.",
        false,
    )
    .await
    {
        ServerFrame::LookupDone {
            meaning,
            cached,
            timing_ms,
            ..
        } => {
            assert!(cached, "normalized selection + context must hit lookup LRU cache");
            assert!(meaning.contains("提交"));
            assert!(timing_ms.total < 500);
        }
        other => panic!("expected cached LookupDone, got {other:?}"),
    }
    assert_eq!(stub.request_count(), 1);

    // 3. Same word "commit" in DIFFERENT context -> MISS (distinct context_fingerprint!)
    match run_lookup_until_done(
        &mut ws,
        3,
        "commit",
        "We must",
        "to the release deadline.",
        false,
    )
    .await
    {
        ServerFrame::LookupDone {
            meaning, cached, ..
        } => {
            assert!(!cached, "different context_fingerprint must miss cache");
            assert!(meaning.contains("承诺"));
        }
        other => panic!("expected LookupDone for deadline context, got {other:?}"),
    }
    assert_eq!(stub.request_count(), 2);

    // 4. Original git context STILL cached with git sense
    match run_lookup_until_done(
        &mut ws,
        4,
        "commit",
        "Run git",
        "to record staged changes.",
        false,
    )
    .await
    {
        ServerFrame::LookupDone {
            meaning, cached, ..
        } => {
            assert!(cached);
            assert!(meaning.contains("提交"));
        }
        other => panic!("expected cached git sense, got {other:?}"),
    }
    assert_eq!(stub.request_count(), 2);

    // 5. Explicit bypass_cache=true fetches fresh result and updates cache
    match run_lookup_until_done(
        &mut ws,
        5,
        "commit",
        "Run git",
        "to record staged changes.",
        true,
    )
    .await
    {
        ServerFrame::LookupDone {
            meaning, cached, ..
        } => {
            assert!(!cached);
            assert!(meaning.contains("#2"));
        }
        other => panic!("expected fresh bypass LookupDone, got {other:?}"),
    }
    assert_eq!(stub.request_count(), 3);

    match run_lookup_until_done(
        &mut ws,
        6,
        "commit",
        "Run git",
        "to record staged changes.",
        false,
    )
    .await
    {
        ServerFrame::LookupDone {
            meaning, cached, ..
        } => {
            assert!(cached);
            assert!(meaning.contains("#2"));
        }
        other => panic!("expected refreshed cached LookupDone, got {other:?}"),
    }
    assert_eq!(stub.request_count(), 3);

    // 6. Capacity 256 + true LRU eviction
    let mut req_id = 1000u64;
    for i in 0..256 {
        let sel = format!("word{i}");
        match run_lookup_until_done(&mut ws, req_id, &sel, "ctx", "after", false).await {
            ServerFrame::LookupDone { cached, .. } => assert!(!cached, "seed {i} must miss"),
            other => panic!("seed {i} failed: {other:?}"),
        }
        req_id += 1;
    }
    let count_after_256 = stub.request_count();
    assert_eq!(count_after_256, 3 + 256);

    // Touch word0 to make it MRU (word1 becomes LRU)
    match run_lookup_until_done(&mut ws, req_id, "word0", "ctx", "after", false).await {
        ServerFrame::LookupDone { cached, .. } => assert!(cached, "word0 must still be cached"),
        other => panic!("expected word0 hit, got {other:?}"),
    }
    req_id += 1;
    assert_eq!(stub.request_count(), count_after_256);

    // Insert 257th entry -> evicts word1, keeps word0
    match run_lookup_until_done(&mut ws, req_id, "word256", "ctx", "after", false).await {
        ServerFrame::LookupDone { cached, .. } => assert!(!cached),
        other => panic!("expected word256 miss, got {other:?}"),
    }
    req_id += 1;
    assert_eq!(stub.request_count(), count_after_256 + 1);

    match run_lookup_until_done(&mut ws, req_id, "word0", "ctx", "after", false).await {
        ServerFrame::LookupDone { cached, .. } => {
            assert!(cached, "touched word0 must survive 256-entry LRU eviction")
        }
        other => panic!("expected word0 hit, got {other:?}"),
    }
    req_id += 1;
    assert_eq!(stub.request_count(), count_after_256 + 1);

    match run_lookup_until_done(&mut ws, req_id, "word1", "ctx", "after", false).await {
        ServerFrame::LookupDone { cached, .. } => {
            assert!(!cached, "LRU word1 must be evicted at capacity 256")
        }
        other => panic!("expected word1 miss, got {other:?}"),
    }
    assert_eq!(stub.request_count(), count_after_256 + 2);

    // Zero disk persistence
    assert_eq!(
        list_files_recursive(coach_home.path()),
        vec!["config.toml".to_string()]
    );

    server.handle.abort();
}

#[tokio::test]
async fn lru_caches_clear_on_backend_switch_config_hot_reload_and_daemon_restart() {
    let stub = LoopbackHttpStub::start_with_handler(Arc::new(|req, idx| {
        let user_msg = req.body["messages"][1]["content"]
            .as_str()
            .unwrap_or_default();
        if user_msg.contains("<task>selection_lookup</task>") {
            sse_json(serde_json::json!({
                "kind": "word",
                "headword": "backoff",
                "ipa": "",
                "pos": "n.",
                "meaning": format!("退避 #{idx}"),
                "note": "",
                "glosses": []
            }))
        } else {
            sse_json(serde_json::json!({
                "status": "rewrite",
                "rewrite": format!("Improve backoff handling (#{idx})."),
                "chips": [],
                "notes": []
            }))
        }
    }))
    .await;

    let coach_home = TempDir::new().unwrap();
    let base_url = stub.base_url();
    let cfg_path = coach_home.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
[coach]
backend = "gw-a"

[backends.gw-a]
adapter = "openai-compat"
base_url = "{base_url}"
model = "model-a"

[backends.gw-b]
adapter = "openai-compat"
base_url = "{base_url}"
model = "model-b"
"#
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

    let mut ws = connect_and_auth(server.addr).await;

    // Seed & confirm cache hits for both coach and lookup on gw-a
    match run_coach_until_done(&mut ws, 1, "fix backoff", false).await {
        ServerFrame::CoachDone { cached, .. } => assert!(!cached),
        other => panic!("got {other:?}"),
    }
    match run_coach_until_done(&mut ws, 2, "fix backoff", false).await {
        ServerFrame::CoachDone { cached, .. } => assert!(cached),
        other => panic!("got {other:?}"),
    }
    match run_lookup_until_done(&mut ws, 3, "backoff", "retry", "window", false).await {
        ServerFrame::LookupDone { cached, .. } => assert!(!cached),
        other => panic!("got {other:?}"),
    }
    match run_lookup_until_done(&mut ws, 4, "backoff", "retry", "window", false).await {
        ServerFrame::LookupDone { cached, .. } => assert!(cached),
        other => panic!("got {other:?}"),
    }
    assert_eq!(stub.request_count(), 2);

    // 1. Switch backend to gw-b -> clears cache
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::BackendSwitch {
            backend: "gw-b".to_string(),
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    loop {
        if let ServerFrame::StatusUpdate {
            backend,
            health: DaemonHealth::Ready,
            ..
        } = next_server_frame(&mut ws).await
        {
            if backend == "gw-b" {
                break;
            }
        }
    }

    match run_coach_until_done(&mut ws, 5, "fix backoff", false).await {
        ServerFrame::CoachDone { cached, .. } => {
            assert!(!cached, "backend switch must clear coach cache")
        }
        other => panic!("got {other:?}"),
    }
    match run_lookup_until_done(&mut ws, 6, "backoff", "retry", "window", false).await {
        ServerFrame::LookupDone { cached, .. } => {
            assert!(!cached, "backend switch must clear lookup cache")
        }
        other => panic!("got {other:?}"),
    }
    assert_eq!(stub.request_count(), 4);

    // Confirm warm on gw-b
    match run_coach_until_done(&mut ws, 7, "fix backoff", false).await {
        ServerFrame::CoachDone { cached, .. } => assert!(cached),
        other => panic!("got {other:?}"),
    }

    // 2. Config hot-reload changing model on gw-b -> clears cache
    std::fs::write(
        &cfg_path,
        format!(
            r#"
[coach]
backend = "gw-b"

[backends.gw-a]
adapter = "openai-compat"
base_url = "{base_url}"
model = "model-a"

[backends.gw-b]
adapter = "openai-compat"
base_url = "{base_url}"
model = "model-b-v2"
"#
        ),
    )
    .unwrap();
    loop {
        if let ServerFrame::StatusUpdate {
            backend, model, ..
        } = next_server_frame(&mut ws).await
        {
            if backend == "gw-b" && model == "model-b-v2" {
                break;
            }
        }
    }

    match run_coach_until_done(&mut ws, 8, "fix backoff", false).await {
        ServerFrame::CoachDone { cached, .. } => {
            assert!(!cached, "model change via config hot-reload must clear coach cache")
        }
        other => panic!("got {other:?}"),
    }
    match run_lookup_until_done(&mut ws, 9, "backoff", "retry", "window", false).await {
        ServerFrame::LookupDone { cached, .. } => {
            assert!(!cached, "model change via config hot-reload must clear lookup cache")
        }
        other => panic!("got {other:?}"),
    }
    assert_eq!(stub.request_count(), 6);

    // 3. Daemon exit + restart on same coach_home -> cache starts empty (zero disk persistence)
    let _ = server.shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;

    let server2 = RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home: coach_home.path().to_path_buf(),
        auth_timeout: Duration::from_secs(5),
        idle_grace: Duration::from_secs(10),
    })
    .await
    .unwrap();

    let mut ws2 = connect_and_auth(server2.addr).await;
    match run_coach_until_done(&mut ws2, 10, "fix backoff", false).await {
        ServerFrame::CoachDone { cached, .. } => {
            assert!(!cached, "daemon restart must start with empty in-memory coach cache")
        }
        other => panic!("got {other:?}"),
    }
    match run_lookup_until_done(&mut ws2, 11, "backoff", "retry", "window", false).await {
        ServerFrame::LookupDone { cached, .. } => {
            assert!(!cached, "daemon restart must start with empty in-memory lookup cache")
        }
        other => panic!("got {other:?}"),
    }
    assert_eq!(stub.request_count(), 8);

    assert_eq!(
        list_files_recursive(coach_home.path()),
        vec!["config.toml".to_string()]
    );

    server2.handle.abort();
}

// ============================================================================
// Slice 2: Split Timeouts & Bounded Safe Retries over Loopback HTTP (Seam 1)
// ============================================================================

#[tokio::test]
async fn enforces_split_timeouts_ttft_chunk_idle_and_total_without_auto_retry() {
    // 0. Verify configurable [timeouts] defaults (10000ms remote vs 15000ms for 127.0.0.1 local presets)
    let remote_cfg = load_coach_config_from_str("[coach]\nbackend = \"openai\"\n");
    assert_eq!(remote_cfg.timeouts.warmup_ms, DEFAULT_WARMUP_MS);
    assert_eq!(remote_cfg.timeouts.ttft_ms, DEFAULT_TTFT_MS);
    assert_eq!(remote_cfg.timeouts.chunk_idle_ms, DEFAULT_CHUNK_IDLE_MS);
    assert_eq!(remote_cfg.timeouts.total_ms, DEFAULT_TOTAL_MS);

    let local_ollama = load_coach_config_from_str("[coach]\nbackend = \"ollama\"\n");
    assert_eq!(local_ollama.timeouts.ttft_ms, DEFAULT_LOCAL_TTFT_MS);

    let local_llama = load_coach_config_from_str("[coach]\nbackend = \"llama-server\"\n");
    assert_eq!(local_llama.timeouts.ttft_ms, DEFAULT_LOCAL_TTFT_MS);

    let custom_local = load_coach_config_from_str(
        r#"
[coach]
backend = "local-gw"

[backends.local-gw]
adapter = "openai-compat"
base_url = "http://127.0.0.1:9999/v1"
model = "qwen3"
"#,
    );
    match custom_local.backend {
        ResolvedBackend::OpenAiCompat(cfg) => {
            assert_eq!(cfg.timeouts.ttft_ms, 15_000);
        }
        other => panic!("expected OpenAiCompat, got {other:?}"),
    }

    // 1. TTFT timeout MUST cover headers + pre-content SSE comments (cannot reset on non-content frames)
    {
        let stub = LoopbackHttpStub::start(vec![StubResponse::Sse {
            chunks: vec![
                (110, ": keepalive-comment\n\n".to_string()),
                (160, sse_delta(r#"{"status":"natural","rewrite":"","chips":[],"notes":[]}"#)),
                (0, sse_done()),
            ],
        }])
        .await;

        let coach_home = TempDir::new().unwrap();
        std::fs::write(
            coach_home.path().join("config.toml"),
            format!(
                r#"
[coach]
backend = "ollama"

[timeouts]
ttft_ms = 200
chunk_idle_ms = 1000
total_ms = 2000

[backends.ollama]
base_url = "{}"
"#,
                stub.base_url()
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
        let mut ws = connect_and_auth(server.addr).await;

        let t0 = Instant::now();
        match run_coach_until_done(&mut ws, 1, "test ttft timeout", false).await {
            ServerFrame::RequestError {
                lane: RequestLane::Coach,
                error_class: ErrorClass::TransientOrProcessError,
                message,
                ..
            } => {
                assert!(
                    message.to_lowercase().contains("timed out")
                        || message.to_lowercase().contains("timeout"),
                    "expected timeout message, got: {message}"
                );
            }
            other => panic!("expected TTFT timeout RequestError, got {other:?}"),
        }
        assert!(
            t0.elapsed() < Duration::from_millis(600),
            "TTFT timeout took too long: {:?}",
            t0.elapsed()
        );
        assert_eq!(stub.request_count(), 1, "TTFT timeout must NEVER auto-retry");
        server.handle.abort();
    }

    // 2. chunk_idle_ms timeout aborts stalled stream after first token with zero auto-retries
    {
        let stub = LoopbackHttpStub::start(vec![StubResponse::Sse {
            chunks: vec![
                (0, sse_delta("{\"status\":\"rewrite\",\"rewrite\":\"Start ")),
                (450, sse_delta("stalled\",\"chips\":[],\"notes\":[]}")),
                (0, sse_done()),
            ],
        }])
        .await;

        let coach_home = TempDir::new().unwrap();
        std::fs::write(
            coach_home.path().join("config.toml"),
            format!(
                r#"
[coach]
backend = "ollama"

[timeouts]
ttft_ms = 500
chunk_idle_ms = 180
total_ms = 2000

[backends.ollama]
base_url = "{}"
"#,
                stub.base_url()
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
        let mut ws = connect_and_auth(server.addr).await;

        let t0 = Instant::now();
        match run_coach_until_done(&mut ws, 2, "test chunk idle timeout", false).await {
            ServerFrame::RequestError {
                lane: RequestLane::Coach,
                error_class: ErrorClass::TransientOrProcessError,
                ..
            } => {}
            other => panic!("expected chunk_idle timeout RequestError, got {other:?}"),
        }
        assert!(
            t0.elapsed() < Duration::from_millis(450),
            "chunk_idle_ms should trigger before slow second chunk: {:?}",
            t0.elapsed()
        );
        assert_eq!(
            stub.request_count(),
            1,
            "chunk_idle timeout must NEVER auto-retry"
        );
        server.handle.abort();
    }

    // 3. total_ms timeout aborts slow trickle even when each inter-chunk gap < chunk_idle_ms
    {
        let stub = LoopbackHttpStub::start(vec![StubResponse::Sse {
            chunks: vec![
                (0, sse_delta("{\"status\":\"rewrite\",\"rewrite\":\"one ")),
                (110, sse_delta("two ")),
                (110, sse_delta("three ")),
                (110, sse_delta("four ")),
                (110, sse_delta("five ")),
                (110, sse_delta("six\",\"chips\":[],\"notes\":[]}")),
                (0, sse_done()),
            ],
        }])
        .await;

        let coach_home = TempDir::new().unwrap();
        std::fs::write(
            coach_home.path().join("config.toml"),
            format!(
                r#"
[coach]
backend = "ollama"

[timeouts]
ttft_ms = 500
chunk_idle_ms = 300
total_ms = 320

[backends.ollama]
base_url = "{}"
"#,
                stub.base_url()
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
        let mut ws = connect_and_auth(server.addr).await;

        let t0 = Instant::now();
        match run_coach_until_done(&mut ws, 3, "test total timeout", false).await {
            ServerFrame::RequestError {
                lane: RequestLane::Coach,
                error_class: ErrorClass::TransientOrProcessError,
                ..
            } => {}
            other => panic!("expected total_ms timeout RequestError, got {other:?}"),
        }
        assert!(
            t0.elapsed() < Duration::from_millis(550),
            "total_ms should abort before 660ms trickle completes: {:?}",
            t0.elapsed()
        );
        assert_eq!(stub.request_count(), 1, "total_ms timeout must NEVER auto-retry");
        server.handle.abort();
    }
}

#[tokio::test]
async fn retries_at_most_once_with_300_to_500ms_backoff_on_pre_first_token_5xx_and_network_drop_never_mid_stream() {
    // 1. Pre-first-token HTTP 503 -> 1 silent retry with 300-500ms backoff -> succeeds!
    {
        let stub = LoopbackHttpStub::start(vec![
            StubResponse::Status {
                code: 503,
                headers: Vec::new(),
                body: r#"{"error":"service temporarily unavailable"}"#.to_string(),
            },
            sse_json(serde_json::json!({
                "status": "rewrite",
                "rewrite": "Recovered cleanly after transient 503.",
                "chips": [],
                "notes": []
            })),
        ])
        .await;

        let coach_home = TempDir::new().unwrap();
        std::fs::write(
            coach_home.path().join("config.toml"),
            format!(
                "[coach]\nbackend = \"ollama\"\n[backends.ollama]\nbase_url = \"{}\"\n",
                stub.base_url()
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
        let mut ws = connect_and_auth(server.addr).await;

        let t0 = Instant::now();
        match run_coach_until_done(&mut ws, 10, "fix 503 retry", false).await {
            ServerFrame::CoachDone {
                final_rewrite,
                cached,
                ..
            } => {
                assert!(!cached);
                assert_eq!(final_rewrite, "Recovered cleanly after transient 503.");
            }
            other => panic!("expected recovery after 1 retry on 503, got {other:?}"),
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(290),
            "5xx retry must apply 300-500ms backoff, elapsed={elapsed:?}"
        );
        assert_eq!(stub.request_count(), 2, "must retry exactly once on 503");
        server.handle.abort();
    }

    // 2. Repeated HTTP 502 -> strictly capped at max 1 auto-retry (2 total requests, never 3)
    {
        let stub = LoopbackHttpStub::start(vec![
            StubResponse::Status {
                code: 502,
                headers: Vec::new(),
                body: "bad gateway 1".to_string(),
            },
            StubResponse::Status {
                code: 502,
                headers: Vec::new(),
                body: "bad gateway 2".to_string(),
            },
            sse_json(serde_json::json!({
                "status": "natural",
                "rewrite": "",
                "chips": [],
                "notes": []
            })),
        ])
        .await;

        let coach_home = TempDir::new().unwrap();
        std::fs::write(
            coach_home.path().join("config.toml"),
            format!(
                "[coach]\nbackend = \"ollama\"\n[backends.ollama]\nbase_url = \"{}\"\n",
                stub.base_url()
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
        let mut ws = connect_and_auth(server.addr).await;

        match run_coach_until_done(&mut ws, 11, "fix repeated 502", false).await {
            ServerFrame::RequestError {
                lane: RequestLane::Coach,
                error_class: ErrorClass::TransientOrProcessError,
                ..
            } => {}
            other => panic!("expected TransientOrProcessError after 1 retry, got {other:?}"),
        }
        assert_eq!(
            stub.request_count(),
            2,
            "5xx auto-retry must stop at 1 retry (2 total calls)"
        );
        server.handle.abort();
    }

    // 3. Selection Lookup pre-first-token TCP drop before headers -> 1 retry with 300-500ms backoff -> succeeds!
    {
        let stub = LoopbackHttpStub::start(vec![
            StubResponse::DropBeforeHeaders,
            sse_json(serde_json::json!({
                "kind": "word",
                "headword": "resilient",
                "ipa": "/rɪˈzɪl.jənt/",
                "pos": "adj.",
                "meaning": "有弹性的；容错能力强的",
                "note": "",
                "glosses": []
            })),
        ])
        .await;

        let coach_home = TempDir::new().unwrap();
        std::fs::write(
            coach_home.path().join("config.toml"),
            format!(
                "[coach]\nbackend = \"ollama\"\n[backends.ollama]\nbase_url = \"{}\"\n",
                stub.base_url()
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
        let mut ws = connect_and_auth(server.addr).await;

        let t0 = Instant::now();
        match run_lookup_until_done(&mut ws, 12, "resilient", "build a", "daemon", false).await {
            ServerFrame::LookupDone {
                meaning, cached, ..
            } => {
                assert!(!cached);
                assert_eq!(meaning, "有弹性的；容错能力强的");
            }
            other => panic!("expected lookup recovery after pre-first-token drop, got {other:?}"),
        }
        assert!(
            t0.elapsed() >= Duration::from_millis(290),
            "network drop retry must apply 300-500ms backoff"
        );
        assert_eq!(stub.request_count(), 2);
        server.handle.abort();
    }

    // 4. Mid-stream TCP drop AFTER first content token -> NEVER auto-retries!
    {
        let stub = LoopbackHttpStub::start(vec![
            StubResponse::DropAfterChunks {
                chunks: vec![(0, sse_delta("{\"status\":\"rewrite\",\"rewrite\":\"Partial "))],
            },
            sse_json(serde_json::json!({
                "status": "rewrite",
                "rewrite": "MUST NOT BE CALLED",
                "chips": [],
                "notes": []
            })),
        ])
        .await;

        let coach_home = TempDir::new().unwrap();
        std::fs::write(
            coach_home.path().join("config.toml"),
            format!(
                "[coach]\nbackend = \"ollama\"\n[backends.ollama]\nbase_url = \"{}\"\n",
                stub.base_url()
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
        let mut ws = connect_and_auth(server.addr).await;

        match run_coach_until_done(&mut ws, 13, "mid-stream drop check", false).await {
            ServerFrame::RequestError {
                lane: RequestLane::Coach,
                error_class: ErrorClass::TransientOrProcessError,
                ..
            } => {}
            other => panic!("expected RequestError on mid-stream drop, got {other:?}"),
        }
        assert_eq!(
            stub.request_count(),
            1,
            "mid-stream network failure after first token must NEVER auto-retry"
        );
        server.handle.abort();
    }

    // 5. Retry backoff never exceeds remaining total_ms budget
    {
        let stub = LoopbackHttpStub::start(vec![
            StubResponse::Status {
                code: 503,
                headers: Vec::new(),
                body: "busy".to_string(),
            },
            sse_json(serde_json::json!({
                "status": "natural",
                "rewrite": "",
                "chips": [],
                "notes": []
            })),
        ])
        .await;

        let coach_home = TempDir::new().unwrap();
        std::fs::write(
            coach_home.path().join("config.toml"),
            format!(
                r#"
[coach]
backend = "ollama"

[timeouts]
ttft_ms = 200
chunk_idle_ms = 200
total_ms = 200

[backends.ollama]
base_url = "{}"
"#,
                stub.base_url()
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
        let mut ws = connect_and_auth(server.addr).await;

        let t0 = Instant::now();
        match run_coach_until_done(&mut ws, 14, "budget cap check", false).await {
            ServerFrame::RequestError {
                error_class: ErrorClass::TransientOrProcessError,
                ..
            } => {}
            other => panic!("expected error when backoff exceeds total_ms, got {other:?}"),
        }
        assert!(
            t0.elapsed() < Duration::from_millis(250),
            "must not sleep past total_ms budget"
        );
        assert_eq!(stub.request_count(), 1);
        server.handle.abort();
    }
}

#[tokio::test]
async fn never_auto_retries_auth_quota_404_or_loopback_conn_refused_and_emits_4_class_status_updates() {
    // 1. HTTP 401/403 (auth_failed), 404 (setup_required), 429 w/ Retry-After & default 5-min (quota_or_rate_limited),
    //    and recovery to Ready on successful manual retry.
    {
        let stub = LoopbackHttpStub::start(vec![
            StubResponse::Status {
                code: 401,
                headers: Vec::new(),
                body: r#"{"error":"invalid api key"}"#.to_string(),
            },
            StubResponse::Status {
                code: 403,
                headers: Vec::new(),
                body: r#"{"error":"forbidden"}"#.to_string(),
            },
            StubResponse::Status {
                code: 404,
                headers: Vec::new(),
                body: r#"{"error":"model qwen3:missing not found"}"#.to_string(),
            },
            StubResponse::Status {
                code: 429,
                headers: vec![("Retry-After".to_string(), "42".to_string())],
                body: r#"{"error":"rate limited"}"#.to_string(),
            },
            StubResponse::Status {
                code: 429,
                headers: Vec::new(),
                body: r#"{"error":"quota exceeded"}"#.to_string(),
            },
            sse_json(serde_json::json!({
                "status": "rewrite",
                "rewrite": "Manual retry recovered cleanly.",
                "chips": [],
                "notes": []
            })),
        ])
        .await;

        let coach_home = TempDir::new().unwrap();
        std::fs::write(
            coach_home.path().join("config.toml"),
            format!(
                "[coach]\nbackend = \"ollama\"\n[backends.ollama]\nbase_url = \"{}\"\n",
                stub.base_url()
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
        let mut ws = connect_and_auth(server.addr).await;

        // 401 -> AuthFailed, 0 retries, broadcasts Red rail dot (DaemonHealth::Error)
        match run_coach_until_done(&mut ws, 1, "check 401", false).await {
            ServerFrame::RequestError {
                error_class: ErrorClass::AuthFailed,
                retryable,
                ..
            } => assert!(!retryable),
            other => panic!("expected AuthFailed for 401, got {other:?}"),
        }
        assert_eq!(stub.request_count(), 1);
        match next_server_frame(&mut ws).await {
            ServerFrame::StatusUpdate {
                health: DaemonHealth::Error,
                detail: Some(d),
                ..
            } => assert!(!d.is_empty()),
            other => panic!("expected Error StatusUpdate after 401, got {other:?}"),
        }

        // 403 -> AuthFailed, 0 retries
        match run_coach_until_done(&mut ws, 2, "check 403", false).await {
            ServerFrame::RequestError {
                error_class: ErrorClass::AuthFailed,
                retryable,
                ..
            } => assert!(!retryable),
            other => panic!("expected AuthFailed for 403, got {other:?}"),
        }
        assert_eq!(stub.request_count(), 2);

        // 404 -> SetupRequired, 0 retries
        match run_coach_until_done(&mut ws, 3, "check 404", false).await {
            ServerFrame::RequestError {
                error_class: ErrorClass::SetupRequired,
                retryable,
                ..
            } => assert!(!retryable),
            other => panic!("expected SetupRequired for 404, got {other:?}"),
        }
        assert_eq!(stub.request_count(), 3);

        // 429 with Retry-After: 42 -> QuotaOrRateLimited, cooldown_ms = 42000, Amber rail dot + lookup_suppressed_until_ms
        match run_coach_until_done(&mut ws, 4, "check 429 retry-after", false).await {
            ServerFrame::RequestError {
                error_class: ErrorClass::QuotaOrRateLimited,
                cooldown_ms,
                retryable,
                ..
            } => {
                assert!(!retryable);
                assert_eq!(cooldown_ms, Some(42_000));
            }
            other => panic!("expected QuotaOrRateLimited for 429, got {other:?}"),
        }
        assert_eq!(stub.request_count(), 4);
        match next_server_frame(&mut ws).await {
            ServerFrame::StatusUpdate {
                health: DaemonHealth::Warning,
                lookup_suppressed_until_ms: Some(until),
                ..
            } => assert!(until > 0),
            other => panic!("expected Warning StatusUpdate w/ cooldown after 429, got {other:?}"),
        }

        // 429 without Retry-After -> default 5-minute (300000ms) cooldown, 0 retries
        match run_lookup_until_done(&mut ws, 5, "quota", "hit", "limit", false).await {
            ServerFrame::RequestError {
                lane: RequestLane::Lookup,
                error_class: ErrorClass::QuotaOrRateLimited,
                cooldown_ms,
                retryable,
                ..
            } => {
                assert!(!retryable);
                assert_eq!(cooldown_ms, Some(5 * 60 * 1000));
            }
            other => panic!("expected QuotaOrRateLimited default 5m, got {other:?}"),
        }
        assert_eq!(stub.request_count(), 5);

        // Manual retry succeeds -> restores DaemonHealth::Ready & clears lookup_suppressed_until_ms
        match run_coach_until_done(&mut ws, 6, "manual retry recovery", true).await {
            ServerFrame::CoachDone { final_rewrite, .. } => {
                assert_eq!(final_rewrite, "Manual retry recovered cleanly.");
            }
            other => panic!("expected CoachDone on recovery, got {other:?}"),
        }
        assert_eq!(stub.request_count(), 6);
        let recovered = loop {
            match next_server_frame(&mut ws).await {
                ServerFrame::StatusUpdate {
                    health: DaemonHealth::Ready,
                    lookup_suppressed_until_ms: None,
                    ..
                } => break true,
                ServerFrame::StatusUpdate { .. } => continue,
                other => panic!("expected Ready StatusUpdate on recovery, got {other:?}"),
            }
        };
        assert!(recovered);

        server.handle.abort();
    }

    // 2. 127.0.0.1 connection refused -> distinct "local server not running" message, 0 auto-retries, rail stays Green
    {
        // Bind and immediately drop a loopback listener to obtain a guaranteed closed port.
        let closed_port = {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            listener.local_addr().unwrap().port()
        };

        let coach_home = TempDir::new().unwrap();
        std::fs::write(
            coach_home.path().join("config.toml"),
            format!(
                "[coach]\nbackend = \"ollama\"\n[backends.ollama]\nbase_url = \"http://127.0.0.1:{closed_port}/v1\"\n"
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
        let mut ws = connect_and_auth(server.addr).await;

        let t0 = Instant::now();
        match run_coach_until_done(&mut ws, 20, "check local server refused", false).await {
            ServerFrame::RequestError {
                error_class: ErrorClass::TransientOrProcessError,
                message,
                hint,
                ..
            } => {
                assert!(
                    message.to_lowercase().contains("local server not running"),
                    "127.0.0.1 connection refused must say 'local server not running', got: {message}"
                );
                assert!(
                    hint.to_lowercase().contains("ollama"),
                    "hint should reference local backend, got: {hint}"
                );
            }
            other => panic!("expected local server not running error, got {other:?}"),
        }
        // Must fail fast without 300-500ms retry sleep.
        // Windows loopback TCP SYN retries take ~2s before returning WSAECONNREFUSED (10061),
        // whereas an auto-retry would take >4s.
        let max_elapsed = if cfg!(windows) {
            Duration::from_millis(2800)
        } else {
            Duration::from_millis(250)
        };
        assert!(
            t0.elapsed() < max_elapsed,
            "connection refused on 127.0.0.1 should fail fast without auto-retry: {:?}",
            t0.elapsed()
        );
        // Ordinary transient error must NOT turn the rail red (no StatusUpdate flipping health to Error)
        let unexpected_status = tokio::time::timeout(Duration::from_millis(80), ws.next()).await;
        assert!(
            unexpected_status.is_err(),
            "ordinary transient error must keep rail Green without Error status broadcast"
        );

        server.handle.abort();
    }

    // 3. DeepSeek malformed JSON -> bounded at max 1 silent retry (2 total requests, never 3)
    {
        let stub = LoopbackHttpStub::start(vec![
            StubResponse::Sse {
                chunks: vec![(0, sse_delta("{broken json 1")), (0, sse_done())],
            },
            StubResponse::Sse {
                chunks: vec![(0, sse_delta("{broken json 2")), (0, sse_done())],
            },
            sse_json(serde_json::json!({
                "status": "natural",
                "rewrite": "",
                "chips": [],
                "notes": []
            })),
        ])
        .await;

        let coach_home = TempDir::new().unwrap();
        std::fs::write(
            coach_home.path().join("config.toml"),
            format!(
                r#"
[coach]
backend = "deepseek"

[backends.deepseek]
base_url = "{}"
api_key_env = ""
"#,
                stub.base_url()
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
        let mut ws = connect_and_auth(server.addr).await;

        match run_coach_until_done(&mut ws, 30, "check deepseek malformed retry cap", false).await {
            ServerFrame::RequestError {
                error_class: ErrorClass::TransientOrProcessError,
                ..
            } => {}
            other => panic!("expected TransientOrProcessError after 1 malformed JSON retry, got {other:?}"),
        }
        assert_eq!(
            stub.request_count(),
            2,
            "DeepSeek malformed JSON retry must be strictly bounded to 1 retry (2 total calls)"
        );
        server.handle.abort();
    }
}

// ============================================================================
// Slice 3: Fake `agy` ACP Warm-up TTFT Await, Fault Injection & Cache (Seam 1)
// ============================================================================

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
            "fake-agy-resilience-{}{}",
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
            .expect("compile fake_agy_acp.rs");
        assert!(status.success(), "fake_agy_acp.rs must compile cleanly");
        out_bin
    })
}

fn sidecar(bin: &Path, suffix: &str) -> PathBuf {
    let mut name = bin.file_name().unwrap().to_os_string();
    name.push(suffix);
    bin.with_file_name(name)
}

struct FakeAgyFixture {
    bin_path: PathBuf,
    audit_path: PathBuf,
    counter_path: PathBuf,
}

impl FakeAgyFixture {
    fn install(dir: &Path, scenario: Value) -> Self {
        let name = if cfg!(windows) {
            "fake-agy.exe"
        } else {
            "fake-agy"
        };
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
        std::fs::write(
            &scenario_path,
            serde_json::to_string_pretty(&scenario).unwrap(),
        )
        .unwrap();
        Self {
            bin_path,
            audit_path,
            counter_path,
        }
    }

    fn spawn_count(&self) -> u64 {
        std::fs::read_to_string(&self.counter_path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    fn prompt_rpc_count(&self) -> usize {
        let Ok(raw) = std::fs::read_to_string(&self.audit_path) else {
            return 0;
        };
        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|e| e["event"] == "rx" && e["msg"]["method"] == "session/prompt")
            .count()
    }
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

#[tokio::test]
async fn early_request_during_acp_warmup_awaits_within_ttft_and_times_out_cleanly_without_killing_warmup() {
    // Part A: Early request arrives during warm-up (init_delay_ms=220 < ttft_ms=2000) ->
    // client sees Warming hint, early request awaits warm-up within TTFT and succeeds!
    {
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let fake = FakeAgyFixture::install(
            sandbox.path(),
            serde_json::json!({
                "mode": "normal",
                "init_delay_ms": 220
            }),
        );
        std::fs::write(
            coach_home.join("config.toml"),
            format!(
                "[coach]\nbackend = \"antigravity\"\n\n[timeouts]\nwarmup_ms = 5000\nttft_ms = 2000\n\n[backends.antigravity]\nbinary_path = {}\n",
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

        let (mut ws, init_status) = connect_and_auth_with_status(server.addr).await;
        assert_eq!(init_status.health, DaemonHealth::Warming);
        assert!(
            init_status
                .detail
                .as_deref()
                .unwrap_or("")
                .to_lowercase()
                .contains("warming"),
            "initial status during ACP warmup must include warming hint: {init_status:?}"
        );

        // Immediately send request while warm-up is still in progress
        match run_coach_until_done(&mut ws, 1, "early request during warmup", false).await {
            ServerFrame::CoachDone {
                final_rewrite,
                cached,
                ..
            } => {
                assert!(!cached);
                assert_eq!(final_rewrite, "Refactor the reconnection logic cleanly.");
            }
            other => panic!("early request within TTFT must await warmup and succeed, got {other:?}"),
        }
        assert_eq!(fake.spawn_count(), 1);

        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }

    // Part B: Warm-up exceeds ttft_ms (init_delay_ms=750 > ttft_ms=200, warmup_ms=5000) ->
    // early request fails cleanly at ttft_ms WITHOUT auto-retry AND WITHOUT killing background warm-up!
    {
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let fake = FakeAgyFixture::install(
            sandbox.path(),
            serde_json::json!({
                "mode": "normal",
                "init_delay_ms": 750
            }),
        );
        std::fs::write(
            coach_home.join("config.toml"),
            format!(
                "[coach]\nbackend = \"antigravity\"\n\n[timeouts]\nwarmup_ms = 5000\nttft_ms = 200\ntotal_ms = 5000\n\n[backends.antigravity]\nbinary_path = {}\n",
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

        let (mut ws, init_status) = connect_and_auth_with_status(server.addr).await;
        assert_eq!(init_status.health, DaemonHealth::Warming);

        let t0 = Instant::now();
        match run_coach_until_done(&mut ws, 2, "early request exceeding ttft", false).await {
            ServerFrame::RequestError {
                error_class: ErrorClass::TransientOrProcessError,
                message,
                ..
            } => {
                assert!(
                    message.to_lowercase().contains("timed out")
                        || message.to_lowercase().contains("warming"),
                    "expected TTFT/warmup timeout message, got: {message}"
                );
            }
            other => panic!("expected TTFT timeout while waiting on slow warmup, got {other:?}"),
        }
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "early request must time out at ttft_ms (~200ms), not wait 750ms for warmup: {:?}",
            t0.elapsed()
        );

        // Background warm-up MUST finish cleanly and transition to Ready on the same single spawn!
        loop {
            match next_server_frame(&mut ws).await {
                ServerFrame::StatusUpdate {
                    health: DaemonHealth::Ready,
                    ..
                } => break,
                ServerFrame::StatusUpdate { .. } => continue,
                other => panic!("expected background warmup to finish Ready, got {other:?}"),
            }
        }
        assert_eq!(fake.spawn_count(), 1, "background warmup must not be killed or respawned");

        // Now subsequent request succeeds immediately within 200ms TTFT!
        match run_coach_until_done(&mut ws, 3, "post-warmup request", false).await {
            ServerFrame::CoachDone { final_rewrite, .. } => {
                assert_eq!(final_rewrite, "Refactor the reconnection logic cleanly.");
            }
            other => panic!("post-warmup request should succeed, got {other:?}"),
        }
        assert_eq!(fake.spawn_count(), 1);

        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }
}

#[tokio::test]
async fn fake_agy_fault_injection_covers_all_4_classes_timeouts_and_zero_quota_lru_cache() {
    // 1. setup_required: missing agy binary_path -> Error health + SetupRequired
    {
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let missing_bin = sandbox.path().join("nonexistent-agy");
        std::fs::write(
            coach_home.join("config.toml"),
            format!(
                "[coach]\nbackend = \"antigravity\"\n\n[backends.antigravity]\nbinary_path = {}\n",
                serde_json::to_string(&missing_bin.to_string_lossy().to_string()).unwrap()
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

        let (mut ws, init_status) = connect_and_auth_with_status(server.addr).await;
        assert_eq!(init_status.health, DaemonHealth::Error);

        match run_coach_until_done(&mut ws, 1, "test setup_required", false).await {
            ServerFrame::RequestError {
                error_class: ErrorClass::SetupRequired,
                retryable,
                ..
            } => assert!(!retryable),
            other => panic!("expected SetupRequired, got {other:?}"),
        }

        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }

    // 2. ACP TTFT timeout & chunk_idle timeout -> transient_or_process_error, ZERO auto-retries
    {
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let fake = FakeAgyFixture::install(
            sandbox.path(),
            serde_json::json!({
                "mode": "normal",
                "first_chunk_delay_ms": 600
            }),
        );
        std::fs::write(
            coach_home.join("config.toml"),
            format!(
                "[coach]\nbackend = \"antigravity\"\n\n[timeouts]\nwarmup_ms = 5000\nttft_ms = 180\nchunk_idle_ms = 500\ntotal_ms = 2000\n\n[backends.antigravity]\nbinary_path = {}\n",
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

        let (mut ws, init_status) = connect_and_auth_with_status(server.addr).await;
        if init_status.health != DaemonHealth::Ready {
            loop {
                if let ServerFrame::StatusUpdate {
                    health: DaemonHealth::Ready,
                    ..
                } = next_server_frame(&mut ws).await
                {
                    break;
                }
            }
        }

        let t0 = Instant::now();
        match run_coach_until_done(&mut ws, 10, "acp ttft timeout", false).await {
            ServerFrame::RequestError {
                error_class: ErrorClass::TransientOrProcessError,
                ..
            } => {}
            other => panic!("expected ACP TTFT timeout error, got {other:?}"),
        }
        assert!(t0.elapsed() < Duration::from_millis(500));
        assert_eq!(fake.prompt_rpc_count(), 1, "ACP TTFT timeout must NEVER auto-retry");

        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }

    // 3. ACP quota_or_rate_limited (RESOURCE_EXHAUSTED) -> Amber Warning StatusUpdate + 5m cooldown + 0 retries
    {
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let fake = FakeAgyFixture::install(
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

        let (mut ws, init_status) = connect_and_auth_with_status(server.addr).await;
        if init_status.health != DaemonHealth::Ready {
            loop {
                if let ServerFrame::StatusUpdate {
                    health: DaemonHealth::Ready,
                    ..
                } = next_server_frame(&mut ws).await
                {
                    break;
                }
            }
        }

        match run_coach_until_done(&mut ws, 20, "acp quota check", false).await {
            ServerFrame::RequestError {
                error_class: ErrorClass::QuotaOrRateLimited,
                cooldown_ms: Some(300_000),
                retryable: false,
                ..
            } => {}
            other => panic!("expected ACP QuotaOrRateLimited, got {other:?}"),
        }
        assert_eq!(fake.prompt_rpc_count(), 1, "RESOURCE_EXHAUSTED must NEVER auto-retry");
        match next_server_frame(&mut ws).await {
            ServerFrame::StatusUpdate {
                health: DaemonHealth::Warning,
                lookup_suppressed_until_ms: Some(until),
                ..
            } => assert!(until > 0),
            other => panic!("expected Amber Warning StatusUpdate after ACP quota error, got {other:?}"),
        }

        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }

    // 4. ACP zero-quota in-memory LRU cache hits + bypass_cache=true (zero extra session/prompt RPCs)
    {
        let sandbox = TempDir::new().unwrap();
        let coach_home = sandbox.path().join("coach-home");
        std::fs::create_dir_all(&coach_home).unwrap();
        let fake = FakeAgyFixture::install(
            sandbox.path(),
            serde_json::json!({ "mode": "normal" }),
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
            coach_home: coach_home.clone(),
            auth_timeout: Duration::from_secs(5),
            idle_grace: Duration::from_secs(10),
        })
        .await
        .unwrap();

        let (mut ws, init_status) = connect_and_auth_with_status(server.addr).await;
        if init_status.health != DaemonHealth::Ready {
            loop {
                if let ServerFrame::StatusUpdate {
                    health: DaemonHealth::Ready,
                    ..
                } = next_server_frame(&mut ws).await
                {
                    break;
                }
            }
        }

        // Coach miss -> hit -> bypass
        match run_coach_until_done(&mut ws, 30, "refactor reconnect logic", false).await {
            ServerFrame::CoachDone { cached, .. } => assert!(!cached),
            other => panic!("got {other:?}"),
        }
        assert_eq!(fake.prompt_rpc_count(), 1);

        match run_coach_until_done(&mut ws, 31, "refactor reconnect logic", false).await {
            ServerFrame::CoachDone { cached, .. } => assert!(cached),
            other => panic!("got {other:?}"),
        }
        assert_eq!(
            fake.prompt_rpc_count(),
            1,
            "ACP coach cache hit must spend zero session/prompt RPCs"
        );

        match run_coach_until_done(&mut ws, 32, "refactor reconnect logic", true).await {
            ServerFrame::CoachDone { cached, .. } => assert!(!cached),
            other => panic!("got {other:?}"),
        }
        assert_eq!(fake.prompt_rpc_count(), 2);

        // Lookup miss -> hit
        match run_lookup_until_done(&mut ws, 33, "idempotent", "retries are", "safe", false).await {
            ServerFrame::LookupDone { cached, .. } => assert!(!cached),
            other => panic!("got {other:?}"),
        }
        assert_eq!(fake.prompt_rpc_count(), 3);

        match run_lookup_until_done(&mut ws, 34, "  IDEMPOTENT ", "retries  are", "safe", false)
            .await
        {
            ServerFrame::LookupDone { cached, .. } => assert!(cached),
            other => panic!("got {other:?}"),
        }
        assert_eq!(
            fake.prompt_rpc_count(),
            3,
            "ACP lookup cache hit must spend zero session/prompt RPCs"
        );

        let _ = server.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
    }
}

#[tokio::test]
async fn shared_retry_budget_caps_acp_crash_plus_tier2_placeholder_repair_at_one_silent_retry() {
    // Regression test for ADR-0004: automatic silent retries across CoachEngine + AntigravityAcpAdapter
    // are strictly bounded to 1 total silent retry per user request.
    // Spawn 1 crashes before first token (consuming the single retry slot); Spawn 2 returns valid
    // JSON that omits `{{CODE_0}}`. CoachEngine must NOT issue a 2nd silent retry for Tier-2 repair
    // (total session/prompt RPCs == 2, never 3) and must deterministically restore the code block.
    let sandbox = TempDir::new().unwrap();
    let coach_home = sandbox.path().join("coach-home");
    std::fs::create_dir_all(&coach_home).unwrap();
    let fake = FakeAgyFixture::install(
        sandbox.path(),
        serde_json::json!({
            "mode": "normal",
            "crash_before_first_chunk_spawns": 1,
            "chunks": [
                r#"{"status":"rewrite","rewrite":"Please fix the bug cleanly.","chips":[],"notes":[]}"#
            ]
        }),
    );
    std::fs::write(
        coach_home.join("config.toml"),
        format!(
            "[coach]\nbackend = \"antigravity\"\n\n[timeouts]\nwarmup_ms = 5000\nttft_ms = 5000\nchunk_idle_ms = 5000\ntotal_ms = 10000\n\n[backends.antigravity]\nbinary_path = {}\n",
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

    let (mut ws, init_status) = connect_and_auth_with_status(server.addr).await;
    if init_status.health != DaemonHealth::Ready {
        loop {
            if let ServerFrame::StatusUpdate {
                health: DaemonHealth::Ready,
                ..
            } = next_server_frame(&mut ws).await
            {
                break;
            }
        }
    }

    let draft = "please fix bug in this code:\n```rust\nfn main() { println!(\"hi\"); }\n```";
    match run_coach_until_done(&mut ws, 99, draft, false).await {
        ServerFrame::CoachDone {
            final_rewrite,
            token_warnings,
            ..
        } => {
            assert!(
                final_rewrite.contains("fn main() { println!(\"hi\"); }"),
                "omitted Tier-2 block must still be deterministically restored: {final_rewrite}"
            );
            assert!(
                !token_warnings.is_empty(),
                "deterministic restoration of omitted Tier-2 block should emit a warning"
            );
        }
        other => panic!(
            "expected CoachDone after 1 crash retry + deterministic Tier-2 fallback, got {other:?}"
        ),
    }

    assert_eq!(
        fake.prompt_rpc_count(),
        2,
        "total attempts across ACP crash retry + Tier-2 placeholder repair must be capped at 1 silent retry (2 total session/prompt RPCs)"
    );

    let _ = server.shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
}

#[cfg(unix)]
#[tokio::test]
async fn doctor_resets_open_acp_circuit_breaker_on_live_daemon() {
    use herdr_coach::daemon::runtime::{now_unix_secs, write_runtime_private, RuntimeInfo};
    use std::os::unix::fs::PermissionsExt;

    let sandbox = TempDir::new().unwrap();
    let app_home = sandbox.path().join("herdr-app");
    let coach_home = sandbox.path().join("herdr-coach");
    let fake_bin_dir = sandbox.path().join("fake-bin");
    std::fs::create_dir_all(app_home.join("layouts")).unwrap();
    std::fs::create_dir_all(&coach_home).unwrap();
    std::fs::create_dir_all(&fake_bin_dir).unwrap();

    std::fs::write(
        app_home.join("layouts/main.json"),
        r#"{"id":"root","type":"row","children":[{"id":"main","type":"block","content":{"tab":"active"}}]}"#,
    )
    .unwrap();
    let fake_herdr = fake_bin_dir.join("herdr-app");
    std::fs::write(
        &fake_herdr,
        "#!/bin/sh\ncase \"$1\" in\n  --version) echo \"herdr-app 0.1.21\"; exit 0 ;;\n  check) exit 0 ;;\n  *) exit 1 ;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake_herdr, std::fs::Permissions::from_mode(0o755)).unwrap();

    let coach_bin = PathBuf::from(env!("CARGO_BIN_EXE_herdr-coach"));
    let install_out = Command::new(&coach_bin)
        .args(["install", "--no-keys"])
        .env("HERDR_APP_HOME", &app_home)
        .env("HERDR_COACH_HOME", &coach_home)
        .env("HERDR_APP_BIN", &fake_herdr)
        .output()
        .expect("run install");
    assert!(install_out.status.success());

    // First 3 spawns crash pre-first-token to trip the ACP circuit breaker; spawn 4 succeeds.
    let fake = FakeAgyFixture::install(
        sandbox.path(),
        serde_json::json!({
            "mode": "normal",
            "crash_before_first_chunk_spawns": 3
        }),
    );
    std::fs::write(
        coach_home.join("config.toml"),
        format!(
            "[coach]\nbackend = \"antigravity\"\n\n[timeouts]\nwarmup_ms = 5000\nttft_ms = 5000\nchunk_idle_ms = 5000\ntotal_ms = 10000\n\n[backends.antigravity]\nbinary_path = {}\n",
            serde_json::to_string(&fake.bin_path.to_string_lossy().to_string()).unwrap()
        ),
    )
    .unwrap();

    let server = RunningWsServer::start(WsServerConfig {
        token: test_token(),
        coach_home: coach_home.clone(),
        auth_timeout: Duration::from_secs(5),
        idle_grace: Duration::from_secs(30),
    })
    .await
    .unwrap();

    write_runtime_private(
        &coach_home,
        &RuntimeInfo {
            pid: std::process::id(),
            port: server.addr.port(),
            token: test_token(),
            protocol_version: PROTOCOL_VERSION,
            started_at: now_unix_secs(),
            daemon_version: None,
        },
    )
    .unwrap();

    let (mut ws, init_status) = connect_and_auth_with_status(server.addr).await;
    if init_status.health != DaemonHealth::Ready {
        loop {
            if let ServerFrame::StatusUpdate {
                health: DaemonHealth::Ready,
                ..
            } = next_server_frame(&mut ws).await
            {
                break;
            }
        }
    }

    // Turn 1: crashes on spawn 1 (retried) and spawn 2 -> 2 crashes recorded
    match run_coach_until_done(&mut ws, 101, "trip breaker 1", false).await {
        ServerFrame::RequestError {
            error_class: ErrorClass::TransientOrProcessError,
            ..
        } => {}
        other => panic!("expected crash error on turn 1, got {other:?}"),
    }
    // Turn 2: crashes on spawn 3 -> 3rd crash trips the circuit breaker!
    match run_coach_until_done(&mut ws, 102, "trip breaker 2", false).await {
        ServerFrame::RequestError { message, .. } => {
            assert!(
                message.to_lowercase().contains("circuit breaker"),
                "expected circuit breaker open error, got: {message}"
            );
        }
        other => panic!("expected circuit breaker open error on turn 2, got {other:?}"),
    }
    // Confirm turn 3 is rejected immediately without spawning while breaker is open
    assert_eq!(fake.spawn_count(), 3);
    match run_coach_until_done(&mut ws, 103, "blocked while open", false).await {
        ServerFrame::RequestError { message, .. } => {
            assert!(message.to_lowercase().contains("circuit breaker"));
        }
        other => panic!("expected circuit breaker open rejection, got {other:?}"),
    }
    assert_eq!(fake.spawn_count(), 3);

    // Run `herdr-coach doctor` against the live daemon: must reset the open circuit breaker!
    let doc_out = tokio::task::spawn_blocking({
        let coach_bin = coach_bin.clone();
        let app_home = app_home.clone();
        let coach_home = coach_home.clone();
        let fake_herdr = fake_herdr.clone();
        move || {
            Command::new(&coach_bin)
                .args(["doctor"])
                .env("HERDR_APP_HOME", &app_home)
                .env("HERDR_COACH_HOME", &coach_home)
                .env("HERDR_APP_BIN", &fake_herdr)
                .output()
                .expect("run doctor")
        }
    })
    .await
    .unwrap();
    let doc_stdout = String::from_utf8_lossy(&doc_out.stdout);
    let doc_stderr = String::from_utf8_lossy(&doc_out.stderr);
    assert!(
        doc_out.status.success(),
        "doctor should pass and reset breaker:\nstdout={doc_stdout}\nstderr={doc_stderr}"
    );
    assert!(
        doc_stdout.to_lowercase().contains("circuit breaker"),
        "doctor output must report resetting the open ACP circuit breaker, got:\n{doc_stdout}"
    );

    // Connected WS client must receive Ready status broadcast after doctor resets the breaker
    let mut saw_ready = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(300), ws.next()).await {
            Ok(Some(Ok(msg))) => {
                let frame: ServerFrame = serde_json::from_str(&msg.into_text().unwrap()).unwrap();
                if matches!(
                    frame,
                    ServerFrame::StatusUpdate {
                        health: DaemonHealth::Ready,
                        ..
                    }
                ) {
                    saw_ready = true;
                    break;
                }
            }
            _ => continue,
        }
    }
    assert!(
        saw_ready,
        "resetting open circuit breaker via doctor must broadcast Ready status.update"
    );

    // Subsequent ordinary request (bypass_cache: false) MUST now succeed on spawn 4!
    match run_coach_until_done(&mut ws, 104, "recovered after doctor", false).await {
        ServerFrame::CoachDone { final_rewrite, .. } => {
            assert_eq!(final_rewrite, "Refactor the reconnection logic cleanly.");
        }
        other => panic!("expected CoachDone after doctor reset breaker, got {other:?}"),
    }
    assert_eq!(fake.spawn_count(), 4);

    let _ = server.shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
}


