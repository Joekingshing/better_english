use futures_util::{SinkExt, StreamExt};
use herdr_coach::assets::PROTOCOL_VERSION;
use herdr_coach::engine::prompt::SYSTEM_PROMPT_V1;
use herdr_coach::ws::protocol::{ClientFrame, CoachStatus, ServerFrame};
use herdr_coach::ws::{RunningWsServer, WsServerConfig};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

fn test_token() -> String {
    "fedcba9876543210".repeat(4)
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct CapturedHttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Value,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
enum StubResponse {
    Sse { chunks: Vec<(u64, String)> },
    Status { code: u16, body: String },
}

struct LoopbackHttpStub {
    addr: std::net::SocketAddr,
    captured: Arc<Mutex<Vec<CapturedHttpRequest>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl LoopbackHttpStub {
    async fn start(responses: Vec<StubResponse>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let cap = Arc::clone(&captured_clone);
                let q = Arc::clone(&queue);
                tokio::spawn(async move {
                    let Some(req) = read_http_request(&mut stream).await else {
                        return;
                    };
                    cap.lock().unwrap().push(req);
                    let resp = q.lock().unwrap().pop_front().unwrap_or(StubResponse::Status {
                        code: 500,
                        body: "No stub response left".to_string(),
                    });
                    match resp {
                        StubResponse::Status { code, body } => {
                            let header = format!(
                                "HTTP/1.1 {code} ERR\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes()).await;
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

    fn requests(&self) -> Vec<CapturedHttpRequest> {
        self.captured.lock().unwrap().clone()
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
        "id": "chatcmpl-prot",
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

async fn start_server_with_stub(base_url: &str) -> (TempDir, RunningWsServer) {
    let coach_home = TempDir::new().unwrap();
    std::fs::write(
        coach_home.path().join("config.toml"),
        format!(
            r#"
[coach]
backend = "ollama"

[backends.ollama]
base_url = "{base_url}"
"#,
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

    (coach_home, server)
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

async fn send_coach_and_collect(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    request_id: u64,
    draft: &str,
) -> Vec<ServerFrame> {
    ws.send(Message::Text(
        serde_json::to_string(&ClientFrame::CoachRequest {
            request_id,
            draft: draft.to_string(),
            bypass_cache: false,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    let mut frames = Vec::new();
    loop {
        let frame = next_server_frame(ws).await;
        let terminal = matches!(
            frame,
            ServerFrame::CoachDone { .. } | ServerFrame::RequestError { .. }
        );
        frames.push(frame);
        if terminal {
            break;
        }
    }
    frames
}

#[tokio::test]
async fn tier1_short_circuits_non_prose_drafts_with_passthrough_and_zero_backend_calls() {
    let stub = LoopbackHttpStub::start(vec![
        // 5 responses for the 5 negative cases that MUST NOT short-circuit
        StubResponse::Sse {
            chunks: vec![
                (0, sse_delta(r#"{"status":"rewrite","rewrite":"/plan refactor the login module","chips":[{"zh":"重构","en":"refactor"}],"notes":[]}"#)),
                (0, sse_done()),
            ],
        },
        StubResponse::Sse {
            chunks: vec![
                (0, sse_delta(r#"{"status":"natural","rewrite":"","chips":[],"notes":[]}"#)),
                (0, sse_done()),
            ],
        },
        StubResponse::Sse {
            chunks: vec![
                (0, sse_delta(r#"{"status":"natural","rewrite":"","chips":[],"notes":[]}"#)),
                (0, sse_done()),
            ],
        },
        StubResponse::Sse {
            chunks: vec![
                (0, sse_delta(r#"{"status":"natural","rewrite":"","chips":[],"notes":[]}"#)),
                (0, sse_done()),
            ],
        },
        StubResponse::Sse {
            chunks: vec![
                (0, sse_delta(r#"{"status":"natural","rewrite":"","chips":[],"notes":[]}"#)),
                (0, sse_done()),
            ],
        },
    ])
    .await;

    let (_home, server) = start_server_with_stub(&stub.base_url()).await;
    let mut ws = connect_and_auth(server.addr).await;

    let tier1_cases: &[(&str, &str)] = &[
        ("whitespace", "   \n\t  "),
        ("bare slash 1-tok", "/compact"),
        ("bare slash clear", "/clear"),
        ("bare slash 2-tok", "/review src/main.rs"),
        ("bare slash colon", "/mcp:reload"),
        ("leading bang", "!git status"),
        ("leading bang multiline", "!cat <<EOF\nhello\nEOF"),
        ("standalone https url", "https://github.com/Joekingshing/better_english/issues/18"),
        ("standalone http url", "http://127.0.0.1:8080/health"),
        ("unix abs path", "/usr/local/bin/agy"),
        ("tilde path", "~/projects/herdr-coach/Cargo.toml"),
        ("dot-relative path", "./src/engine/mod.rs"),
        ("parent-relative path", "../docs/spec/mvp.md"),
        ("windows drive path", r"C:\Users\dev\config.toml"),
        ("pure fenced code", "```rust\nfn main() {\n    println!(\"hi\");\n}\n```"),
        ("pure js trace", "TypeError: Cannot read properties of undefined\n    at handleRequest (/app/server.js:42:13)\n    at Server.emit (node:events:519:28)"),
        ("pure python traceback", "Traceback (most recent call last):\n  File \"/app/main.py\", line 42, in run\n    result = process(data)\nKeyError: 'missing'"),
        ("pure rust panic", "thread 'main' panicked at src/engine/mod.rs:42:9:\nstack backtrace:\n   0: rust_begin_unwind\n             at /rustc/abc/library/std/src/panicking.rs:645:5"),
        ("pure go trace", "panic: runtime error: invalid memory address\ngoroutine 1 [running]:\nmain.handleRequest(0xc000010240)\n\t/app/main.go:42 +0x1a4"),
        ("pure java trace", "Exception in thread \"main\" java.lang.NullPointerException\n\tat com.example.App.main(App.java:42)\nCaused by: java.io.IOException: closed\n\t... 4 more"),
        ("pure log paste", "2026-12-23T07:39:37Z ERROR ws_server: handshake rejected\n2026-12-23T07:39:38Z WARN retry: attempt 1 failed\n2026-12-23T07:39:39Z INFO daemon: shutting down"),
        ("confirm y", "y"),
        ("confirm YES", "YES"),
        ("confirm n", "n"),
        ("confirm No", "No"),
        ("confirm ok", "ok"),
        ("confirm Okay", "Okay"),
        ("confirm k", "K"),
        ("confirm done", "DONE"),
        ("confirm lgtm", "LGTM"),
        ("confirm continue", "Continue"),
        ("confirm proceed", "proceed"),
    ];

    let mut req_id = 1u64;
    for (label, draft) in tier1_cases {
        let frames = send_coach_and_collect(&mut ws, req_id, draft).await;
        assert_eq!(
            frames.len(),
            2,
            "case `{label}` must emit coach.status + coach.done, got {frames:?}"
        );
        assert!(
            matches!(
                &frames[0],
                ServerFrame::CoachStatus {
                    request_id,
                    status: CoachStatus::Passthrough
                } if *request_id == req_id
            ),
            "case `{label}` must emit coach.status: passthrough, got {:?}",
            frames[0]
        );
        match &frames[1] {
            ServerFrame::CoachDone {
                request_id,
                status,
                final_rewrite,
                token_warnings,
                ..
            } => {
                assert_eq!(*request_id, req_id);
                assert_eq!(*status, CoachStatus::Passthrough, "case `{label}`");
                if draft.trim().is_empty() {
                    assert!(final_rewrite.is_empty());
                } else {
                    assert_eq!(final_rewrite, draft, "case `{label}` must preserve draft verbatim");
                }
                assert!(token_warnings.is_empty());
            }
            other => panic!("case `{label}` expected CoachDone, got {other:?}"),
        }
        req_id += 1;
    }

    assert_eq!(
        stub.requests().len(),
        0,
        "all Tier-1 drafts must make ZERO Coach Backend calls"
    );

    // Negative cases: MUST call the Coach Backend
    let non_tier1_cases = [
        "/plan 重构登录模块",
        "/plan fix the auth timeout",
        "```rust\nlet a = 1;\n```\ncompare these two\n```rust\nlet b = 2;\n```",
        "yes please update the tests",
        "Please check https://example.com",
    ];
    for draft in non_tier1_cases {
        let frames = send_coach_and_collect(&mut ws, req_id, draft).await;
        assert!(
            !matches!(
                frames.last(),
                Some(ServerFrame::CoachDone {
                    status: CoachStatus::Passthrough,
                    ..
                })
            ),
            "draft `{draft}` must NOT Tier-1 short-circuit: {frames:?}"
        );
        req_id += 1;
    }

    assert_eq!(
        stub.requests().len(),
        non_tier1_cases.len(),
        "non-Tier-1 drafts must call the Coach Backend"
    );

    server.handle.abort();
}

#[tokio::test]
async fn tier2_masks_code_and_trace_streams_preview_pills_with_lookahead_and_restores_losslessly() {
    let stub = LoopbackHttpStub::start(vec![
        // Draft 1: fenced code block + Python 6-line traceback, split across tiny `{` / `{{` chunks
        StubResponse::Sse {
            chunks: vec![
                (0, sse_delta("{\"status\":\"rewrite\",\"rewrite\":\"Please refactor this function:\\n{")),
                (0, sse_delta("{CO")),
                (0, sse_delta("DE_0}")),
                (0, sse_delta("}\\nand investigate this error:\\n{")),
                (0, sse_delta("{TRA")),
                (0, sse_delta("CE_0}")),
                (0, sse_delta("}\\nPlease check.\",\"chips\":[],\"notes\":[\"表达更自然\"]}")),
                (0, sse_done()),
            ],
        },
        // Draft 2: Rust, Go, Java, JS, and log traces (>= 3 lines each)
        StubResponse::Sse {
            chunks: vec![
                (0, sse_delta(r#"{"status":"rewrite","rewrite":"Investigate {{TRACE_0}} and {{TRACE_1}} and {{TRACE_2}} and {{TRACE_3}}.","chips":[],"notes":[]}"#)),
                (0, sse_done()),
            ],
        },
    ])
    .await;

    let (_home, server) = start_server_with_stub(&stub.base_url()).await;
    let mut ws = connect_and_auth(server.addr).await;

    let raw_code = "```rust\nfn reconnect(attempt: u32) -> u64 {\r\n    // preserve exact bytes: {{TRACE_0}} & `raw`\r\n    1 << attempt.min(6)\r\n}\n```";
    let raw_trace = "Traceback (most recent call last):\n  File \"/app/main.py\", line 42, in run\n    result = process(data)\n  File \"/app/worker.py\", line 18, in process\n    return data[\"missing\"]\nKeyError: 'missing'";
    let draft = format!(
        "please refactor this function:\n{raw_code}\nand fix this error:\n{raw_trace}\nplease check."
    );

    let frames = send_coach_and_collect(&mut ws, 10, &draft).await;

    let mut deltas = Vec::new();
    for f in &frames {
        if let ServerFrame::CoachRewriteDelta {
            request_id: 10,
            delta,
        } = f
        {
            assert!(
                !delta.ends_with('{') && !delta.ends_with("{{"),
                "lookahead must never flicker partial brace prefix: {delta:?}"
            );
            assert!(
                !delta.contains("{{CODE_0}}") && !delta.contains("{{TRACE_0}}"),
                "raw Tier-2 placeholders must never leak to UI deltas: {delta:?}"
            );
            deltas.push(delta.clone());
        }
    }

    let expected_preview = "Please refactor this function:\n[code · 6 lines]\nand investigate this error:\n[trace · 6 lines]\nPlease check.";
    let expected_final = format!(
        "Please refactor this function:\n{raw_code}\nand investigate this error:\n{raw_trace}\nPlease check."
    );

    assert_eq!(deltas.concat(), expected_preview);

    match frames.last().unwrap() {
        ServerFrame::CoachDone {
            request_id: 10,
            status,
            preview_rewrite,
            final_rewrite,
            rewrite_segments,
            token_warnings,
            ..
        } => {
            assert_eq!(*status, CoachStatus::Rewrite);
            assert_eq!(preview_rewrite, expected_preview);
            assert_eq!(final_rewrite, &expected_final);
            assert!(token_warnings.is_empty(), "got warnings: {token_warnings:?}");

            // Pure-English diff keeps preview pills unchanged and highlights only edited words
            let joined: String = rewrite_segments.iter().map(|s| s.text.as_str()).collect();
            assert_eq!(joined, expected_preview);
            assert!(
                rewrite_segments
                    .iter()
                    .any(|s| !s.changed && s.text.contains("[code · 6 lines]")),
                "code pill must stay unchanged in rewrite_segments: {rewrite_segments:?}"
            );
            assert!(
                rewrite_segments
                    .iter()
                    .any(|s| !s.changed && s.text.contains("[trace · 6 lines]")),
                "trace pill must stay unchanged in rewrite_segments: {rewrite_segments:?}"
            );
            assert!(
                rewrite_segments
                    .iter()
                    .any(|s| s.changed && s.text.contains("investigate")),
                "changed English prose word must be highlighted: {rewrite_segments:?}"
            );
        }
        other => panic!("expected CoachDone, got {other:?}"),
    }

    // Verify outgoing prompt sent masked placeholders and static system prompt
    let reqs = stub.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].body["messages"][0]["content"], SYSTEM_PROMPT_V1);
    let user_msg = reqs[0].body["messages"][1]["content"].as_str().unwrap();
    assert!(user_msg.contains("{{CODE_0}}"), "user_msg={user_msg}");
    assert!(user_msg.contains("{{TRACE_0}}"), "user_msg={user_msg}");
    assert!(!user_msg.contains("fn reconnect"), "raw code must be masked");
    assert!(!user_msg.contains("KeyError"), "raw trace must be masked");

    // Draft 2: verify JS, Rust, Go, and Java trace blocks (>= 3 lines) all mask & restore losslessly
    let js_trace = "TypeError: boom\n    at foo (/app/a.js:10:2)\n    at bar (/app/b.js:20:4)";
    let rust_trace = "thread 'main' panicked at src/lib.rs:9:5:\nexplicit panic\nstack backtrace:\n   0: rust_begin_unwind";
    let go_trace = "panic: nil pointer\ngoroutine 1 [running]:\nmain.run()\n\t/app/main.go:12 +0x20";
    let java_trace = "Exception in thread \"main\" java.lang.RuntimeException: fail\n\tat com.app.Main.run(Main.java:9)\n\tat com.app.Main.main(Main.java:3)";
    let multi_draft = format!(
        "check these:\n{js_trace}\nand\n{rust_trace}\nand\n{go_trace}\nand\n{java_trace}"
    );
    let frames2 = send_coach_and_collect(&mut ws, 11, &multi_draft).await;
    match frames2.last().unwrap() {
        ServerFrame::CoachDone {
            request_id: 11,
            preview_rewrite,
            final_rewrite,
            token_warnings,
            ..
        } => {
            assert!(token_warnings.is_empty(), "warnings={token_warnings:?}");
            assert_eq!(
                preview_rewrite,
                "Investigate [trace · 3 lines] and [trace · 4 lines] and [trace · 4 lines] and [trace · 3 lines]."
            );
            assert_eq!(
                final_rewrite,
                &format!("Investigate {js_trace} and {rust_trace} and {go_trace} and {java_trace}.")
            );
        }
        other => panic!("expected CoachDone, got {other:?}"),
    }

    server.handle.abort();
}

#[tokio::test]
async fn tier2_retries_once_with_repair_hint_on_drop_or_duplicate_and_falls_back_deterministically() {
    let stub = LoopbackHttpStub::start(vec![
        // Scenario A, attempt 1: drops {{CODE_0}}
        StubResponse::Sse {
            chunks: vec![
                (0, sse_delta(r#"{"status":"rewrite","rewrite":"Please refactor this code.","chips":[],"notes":[]}"#)),
                (0, sse_done()),
            ],
        },
        // Scenario A, attempt 2: repaired with {{CODE_0}}
        StubResponse::Sse {
            chunks: vec![
                (0, sse_delta(r#"{"status":"rewrite","rewrite":"Please refactor this code:\n{{CODE_0}}","chips":[],"notes":[]}"#)),
                (0, sse_done()),
            ],
        },
        // Scenario B, attempt 1: duplicates {{TRACE_0}}
        StubResponse::Sse {
            chunks: vec![
                (0, sse_delta(r#"{"status":"rewrite","rewrite":"Fix {{TRACE_0}} because {{TRACE_0}} failed.","chips":[],"notes":[]}"#)),
                (0, sse_done()),
            ],
        },
        // Scenario B, attempt 2: repaired with single {{TRACE_0}}
        StubResponse::Sse {
            chunks: vec![
                (0, sse_delta(r#"{"status":"rewrite","rewrite":"Fix {{TRACE_0}}.","chips":[],"notes":[]}"#)),
                (0, sse_done()),
            ],
        },
        // Scenario C, attempt 1: drops {{CODE_0}} and duplicates {{TRACE_0}}
        StubResponse::Sse {
            chunks: vec![
                (0, sse_delta(r#"{"status":"rewrite","rewrite":"Fix {{TRACE_0}} and {{TRACE_0}}.","chips":[],"notes":[]}"#)),
                (0, sse_done()),
            ],
        },
        // Scenario C, attempt 2: STILL drops {{CODE_0}} and duplicates {{TRACE_0}} -> must NOT retry again
        StubResponse::Sse {
            chunks: vec![
                (0, sse_delta(r#"{"status":"rewrite","rewrite":"Fix {{TRACE_0}} again {{TRACE_0}}.","chips":[],"notes":[]}"#)),
                (0, sse_done()),
            ],
        },
    ])
    .await;

    let (_home, server) = start_server_with_stub(&stub.base_url()).await;
    let mut ws = connect_and_auth(server.addr).await;

    let raw_code = "```ts\nconst x = 1;\n```";
    let raw_trace = "TypeError: failed\n    at a (/app/a.ts:1:1)\n    at b (/app/b.ts:2:2)";

    // Scenario A: dropped placeholder fixed on silent retry
    let frames_a = send_coach_and_collect(&mut ws, 20, &format!("refactor:\n{raw_code}")).await;
    let deltas_a: String = frames_a
        .iter()
        .filter_map(|f| match f {
            ServerFrame::CoachRewriteDelta {
                request_id: 20,
                delta,
            } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    // Silent retry must NOT concatenate Attempt 2 deltas onto Attempt 1 deltas
    assert_eq!(deltas_a, "Please refactor this code.");
    match frames_a.last().unwrap() {
        ServerFrame::CoachDone {
            request_id: 20,
            preview_rewrite,
            final_rewrite,
            token_warnings,
            ..
        } => {
            assert_eq!(preview_rewrite, "Please refactor this code:\n[code · 3 lines]");
            assert_eq!(final_rewrite, &format!("Please refactor this code:\n{raw_code}"));
            assert!(token_warnings.is_empty(), "repaired retry should emit 0 warnings: {token_warnings:?}");
        }
        other => panic!("expected CoachDone for Scenario A, got {other:?}"),
    }

    // Scenario B: duplicated placeholder fixed on silent retry
    let frames_b = send_coach_and_collect(&mut ws, 21, &format!("fix:\n{raw_trace}")).await;
    match frames_b.last().unwrap() {
        ServerFrame::CoachDone {
            request_id: 21,
            preview_rewrite,
            final_rewrite,
            token_warnings,
            ..
        } => {
            assert_eq!(preview_rewrite, "Fix [trace · 3 lines].");
            assert_eq!(final_rewrite, &format!("Fix {raw_trace}."));
            assert!(token_warnings.is_empty(), "repaired retry should emit 0 warnings: {token_warnings:?}");
        }
        other => panic!("expected CoachDone for Scenario B, got {other:?}"),
    }

    // Scenario C: still broken after 1 retry -> deterministic fallback append & dedup + token_warnings
    let frames_c = send_coach_and_collect(
        &mut ws,
        22,
        &format!("check code and trace:\n{raw_code}\n{raw_trace}"),
    )
    .await;
    match frames_c.last().unwrap() {
        ServerFrame::CoachDone {
            request_id: 22,
            preview_rewrite,
            final_rewrite,
            token_warnings,
            ..
        } => {
            assert_eq!(
                final_rewrite.matches(raw_code).count(),
                1,
                "omitted code block must be deterministically appended once: {final_rewrite:?}"
            );
            assert!(
                final_rewrite.ends_with(raw_code),
                "omitted code block must be appended at the end: {final_rewrite:?}"
            );
            assert_eq!(
                final_rewrite.matches(raw_trace).count(),
                1,
                "duplicated trace block must be deduplicated to 1 copy: {final_rewrite:?}"
            );
            assert!(
                preview_rewrite.contains("[code · 3 lines]")
                    && preview_rewrite.contains("[trace · 3 lines]"),
                "preview must reflect restored pills: {preview_rewrite:?}"
            );
            assert!(
                token_warnings.len() >= 2,
                "must warn about both omitted code and duplicated trace: {token_warnings:?}"
            );
            assert!(token_warnings.iter().any(|w| w.contains("{{CODE_0}}")));
            assert!(token_warnings.iter().any(|w| w.contains("{{TRACE_0}}")));
        }
        other => panic!("expected CoachDone for Scenario C, got {other:?}"),
    }

    // Verify exact retry count (2 + 2 + 2 = 6 total) and explicit repair hints on retry requests
    let reqs = stub.requests();
    assert_eq!(reqs.len(), 6, "each scenario must spend at most 1 silent retry");

    // Request 2 (Scenario A retry)
    assert_eq!(reqs[1].body["messages"][0]["content"], SYSTEM_PROMPT_V1);
    let hint_a = reqs[1].body["messages"][1]["content"].as_str().unwrap();
    assert!(hint_a.contains("<repair_hint>") && hint_a.contains("{{CODE_0}}"), "hint_a={hint_a}");

    // Request 4 (Scenario B retry)
    let hint_b = reqs[3].body["messages"][1]["content"].as_str().unwrap();
    assert!(hint_b.contains("<repair_hint>") && hint_b.contains("{{TRACE_0}}"), "hint_b={hint_b}");

    // Request 6 (Scenario C retry)
    let hint_c = reqs[5].body["messages"][1]["content"].as_str().unwrap();
    assert!(
        hint_c.contains("<repair_hint>")
            && hint_c.contains("{{CODE_0}}")
            && hint_c.contains("{{TRACE_0}}"),
        "hint_c={hint_c}"
    );

    server.handle.abort();
}

#[tokio::test]
async fn tier3_keeps_inline_tokens_visible_and_warns_without_retrying_when_altered_or_dropped() {
    let stub = LoopbackHttpStub::start(vec![
        // Case 1: All Tier-3 tokens preserved intact (prose `read/write` & `$50` changed cleanly)
        StubResponse::Sse {
            chunks: vec![
                (
                    0,
                    sse_delta(
                        r#"{"status":"rewrite","rewrite":"/plan Please inspect @src/engine/mod.rs with @verifier using $tdd, run !git status, check `CoachEngine`, and review ./docs/spec/mvp.md, C:\\Users\\dev\\config.toml, and https://example.com/spec for reading and writing clarity (email bob@example.com, cost fifty dollars).","chips":[],"notes":[]}"#,
                    ),
                ),
                (0, sse_done()),
            ],
        },
        // Case 2: Multiple Tier-3 tokens mutated/dropped -> must NOT trigger a retry!
        StubResponse::Sse {
            chunks: vec![
                (
                    0,
                    sse_delta(
                        r#"{"status":"rewrite","rewrite":"/planner check src/auth.rs, run cargo test, and update CoachEngine in ~/config/app.yaml and https://example.com/v2/docs.","chips":[],"notes":[]}"#,
                    ),
                ),
                (0, sse_done()),
            ],
        },
        // Case 3: Token inside Tier-2 fenced block is verified via Tier-2, not double-warned
        StubResponse::Sse {
            chunks: vec![
                (
                    0,
                    sse_delta(
                        r#"{"status":"rewrite","rewrite":"Please review this code:\n{{CODE_0}}","chips":[],"notes":[]}"#,
                    ),
                ),
                (0, sse_done()),
            ],
        },
    ])
    .await;

    let (_home, server) = start_server_with_stub(&stub.base_url()).await;
    let mut ws = connect_and_auth(server.addr).await;

    // Case 1: Intact Tier-3 tokens
    let intact_draft = r"/plan inspect @src/engine/mod.rs with @verifier using $tdd, run !git status, check `CoachEngine`, review ./docs/spec/mvp.md and C:\Users\dev\config.toml and https://example.com/spec for read/write clarity (email alice@example.com, cost $50)";
    let frames1 = send_coach_and_collect(&mut ws, 30, intact_draft).await;
    match frames1.last().unwrap() {
        ServerFrame::CoachDone {
            request_id: 30,
            token_warnings,
            ..
        } => {
            assert!(
                token_warnings.is_empty(),
                "intact Tier-3 tokens and non-token prose must produce 0 warnings: {token_warnings:?}"
            );
        }
        other => panic!("expected CoachDone for Case 1, got {other:?}"),
    }

    // Verify all Tier-3 tokens remained visible in <prompt_draft> (not masked)
    let req1 = &stub.requests()[0];
    let user1 = req1.body["messages"][1]["content"].as_str().unwrap();
    for expected in [
        "/plan",
        "@src/engine/mod.rs",
        "@verifier",
        "$tdd",
        "!git",
        "`CoachEngine`",
        "./docs/spec/mvp.md",
        r"C:\Users\dev\config.toml",
        "https://example.com/spec",
    ] {
        assert!(
            user1.contains(expected),
            "Tier-3 token `{expected}` must stay visible in <prompt_draft>: {user1}"
        );
    }

    // Case 2: Altered / dropped Tier-3 tokens -> emits token_warnings, NEVER burns a 2nd turn
    let drifted_draft = "/plan check @src/auth.rs with $herdr-coach-dev, run !cargo test, update `CoachEngine` in ~/config/app.toml and https://example.com/v1/docs";
    let frames2 = send_coach_and_collect(&mut ws, 31, drifted_draft).await;
    match frames2.last().unwrap() {
        ServerFrame::CoachDone {
            request_id: 31,
            token_warnings,
            ..
        } => {
            for expected_missing in [
                "/plan",
                "@src/auth.rs",
                "$herdr-coach-dev",
                "!cargo",
                "`CoachEngine`",
                "~/config/app.toml",
                "https://example.com/v1/docs",
            ] {
                assert!(
                    token_warnings.iter().any(|w| w.contains(expected_missing)),
                    "expected warning mentioning `{expected_missing}`, got {token_warnings:?}"
                );
            }
        }
        other => panic!("expected CoachDone for Case 2, got {other:?}"),
    }

    // Case 3: Tier-2 code block containing URL does not cause spurious Tier-3 warnings
    let code_with_url = "please review this code:\n```rust\nlet url = \"https://internal.local/x\";\n```";
    let frames3 = send_coach_and_collect(&mut ws, 32, code_with_url).await;
    match frames3.last().unwrap() {
        ServerFrame::CoachDone {
            request_id: 32,
            final_rewrite,
            token_warnings,
            ..
        } => {
            assert!(final_rewrite.contains("https://internal.local/x"));
            assert!(token_warnings.is_empty(), "got warnings: {token_warnings:?}");
        }
        other => panic!("expected CoachDone for Case 3, got {other:?}"),
    }

    // Strictly 3 HTTP requests total (1 per case — zero retries burned on Tier-3 drift!)
    assert_eq!(stub.requests().len(), 3, "Tier-3 drift must never burn a 2nd backend call");

    server.handle.abort();
}
