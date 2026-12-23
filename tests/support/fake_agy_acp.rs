use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// ============================================================================
// Minimal zero-dependency JSON parser & serializer (pure std, cross-platform)
// ============================================================================

#[derive(Debug, Clone)]
enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        if let Json::Obj(entries) = self {
            for (k, v) in entries {
                if k == key {
                    return Some(v);
                }
            }
        }
        None
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            Json::Int(n) => Some(*n),
            Json::Float(f) => Some(*f as i64),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        self.as_i64().and_then(|n| u64::try_from(n).ok())
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_arr(&self) -> Option<&[Json]> {
        match self {
            Json::Arr(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    fn to_json_string(&self) -> String {
        let mut out = String::new();
        self.write_to(&mut out);
        out
    }

    fn write_to(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(n) => out.push_str(&n.to_string()),
            Json::Float(f) => out.push_str(&f.to_string()),
            Json::Str(s) => write_json_str(s, out),
            Json::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_to(out);
                }
                out.push(']');
            }
            Json::Obj(entries) => {
                out.push('{');
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_str(k, out);
                    out.push(':');
                    v.write_to(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_json_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn parse(input: &'a str) -> Option<Json> {
        let mut p = Self {
            bytes: input.as_bytes(),
            pos: 0,
        };
        let v = p.parse_value()?;
        p.skip_ws();
        (p.pos == p.bytes.len()).then_some(v)
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Option<Json> {
        self.skip_ws();
        match self.peek()? {
            b'{' => self.parse_obj(),
            b'[' => self.parse_arr(),
            b'"' => self.parse_str().map(Json::Str),
            b't' => self.expect(b"true").then_some(Json::Bool(true)),
            b'f' => self.expect(b"false").then_some(Json::Bool(false)),
            b'n' => self.expect(b"null").then_some(Json::Null),
            b'-' | b'0'..=b'9' => self.parse_num(),
            _ => None,
        }
    }

    fn expect(&mut self, lit: &[u8]) -> bool {
        if self.bytes.get(self.pos..self.pos + lit.len()) == Some(lit) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn parse_str(&mut self) -> Option<String> {
        if self.peek()? != b'"' {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Some(out),
                b'\\' => {
                    let esc = *self.bytes.get(self.pos)?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hex = std::str::from_utf8(self.bytes.get(self.pos..self.pos + 4)?)
                                .ok()?;
                            self.pos += 4;
                            let code = u16::from_str_radix(hex, 16).ok()?;
                            if (0xD800..=0xDBFF).contains(&code)
                                && self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u")
                            {
                                self.pos += 2;
                                let low_hex =
                                    std::str::from_utf8(self.bytes.get(self.pos..self.pos + 4)?)
                                        .ok()?;
                                self.pos += 4;
                                let low = u16::from_str_radix(low_hex, 16).ok()?;
                                let cp = 0x10000
                                    + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                out.push(char::from_u32(cp)?);
                            } else {
                                out.push(char::from_u32(code as u32)?);
                            }
                        }
                        _ => return None,
                    }
                }
                _ => {
                    let s = std::str::from_utf8(&self.bytes[self.pos - 1..]).ok()?;
                    let ch = s.chars().next()?;
                    out.push(ch);
                    self.pos += ch.len_utf8() - 1;
                }
            }
        }
        None
    }

    fn parse_num(&mut self) -> Option<Json> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while let Some(b'0'..=b'9') = self.peek() {
            self.pos += 1;
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            while let Some(b'0'..=b'9') = self.peek() {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while let Some(b'0'..=b'9') = self.peek() {
                self.pos += 1;
            }
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        if is_float {
            slice.parse::<f64>().ok().map(Json::Float)
        } else {
            slice.parse::<i64>().ok().map(Json::Int)
        }
    }

    fn parse_arr(&mut self) -> Option<Json> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(Json::Arr(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    return Some(Json::Arr(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_obj(&mut self) -> Option<Json> {
        self.pos += 1; // '{'
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(Json::Obj(entries));
        }
        loop {
            self.skip_ws();
            let k = self.parse_str()?;
            self.skip_ws();
            if self.peek()? != b':' {
                return None;
            }
            self.pos += 1;
            let v = self.parse_value()?;
            entries.push((k, v));
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(Json::Obj(entries));
                }
                _ => return None,
            }
        }
    }
}

// ============================================================================
// Scenario & Audit Helpers
// ============================================================================

#[derive(Clone)]
struct Scenario {
    mode: String,
    chunks: Vec<String>,
    lookup_chunks: Vec<String>,
    init_delay_ms: u64,
    first_chunk_delay_ms: u64,
    chunk_delay_ms: u64,
    slow_prompt_match: Option<String>,
    crash_before_first_chunk_spawns: u64,
    crash_after_first_chunk_spawns: u64,
    auth_error_on_prompt: bool,
    advertise_gemini_auth_method: bool,
}

impl Default for Scenario {
    fn default() -> Self {
        Self {
            mode: "normal".to_string(),
            chunks: vec![
                "{\"status\":\"rewrite\",\"rewrite\":\"Refactor the ".to_string(),
                "reconnection logic cleanly.\",\"chips\":[{\"zh\":\"重连逻辑\",\"en\":\"reconnection logic\"}],\"notes\":[\"表达更地道\"]}".to_string(),
            ],
            lookup_chunks: vec![
                "{\"kind\":\"word\",\"headword\":\"idempotent\",\"ipa\":\"/ˌaɪdɛmˈpoʊtənt/\",\"pos\":\"adj.\",\"meaning\":\"幂等的\",\"note\":\"多次执行结果一致\",\"glosses\":[]}".to_string(),
            ],
            init_delay_ms: 0,
            first_chunk_delay_ms: 0,
            chunk_delay_ms: 0,
            slow_prompt_match: None,
            crash_before_first_chunk_spawns: 0,
            crash_after_first_chunk_spawns: 0,
            auth_error_on_prompt: false,
            advertise_gemini_auth_method: false,
        }
    }
}

fn load_scenario(path: &Path) -> Scenario {
    let mut s = Scenario::default();
    let Ok(raw) = fs::read_to_string(path) else {
        return s;
    };
    let Some(json) = Parser::parse(&raw) else {
        return s;
    };
    if let Some(m) = json.get("mode").and_then(Json::as_str) {
        s.mode = m.to_string();
    }
    if let Some(arr) = json.get("chunks").and_then(Json::as_arr) {
        s.chunks = arr
            .iter()
            .filter_map(Json::as_str)
            .map(ToString::to_string)
            .collect();
    }
    if let Some(arr) = json.get("lookup_chunks").and_then(Json::as_arr) {
        s.lookup_chunks = arr
            .iter()
            .filter_map(Json::as_str)
            .map(ToString::to_string)
            .collect();
    }
    if let Some(ms) = json.get("init_delay_ms").and_then(Json::as_u64) {
        s.init_delay_ms = ms;
    }
    if let Some(ms) = json.get("first_chunk_delay_ms").and_then(Json::as_u64) {
        s.first_chunk_delay_ms = ms;
    }
    if let Some(ms) = json.get("chunk_delay_ms").and_then(Json::as_u64) {
        s.chunk_delay_ms = ms;
    }
    if let Some(pat) = json.get("slow_prompt_match").and_then(Json::as_str) {
        s.slow_prompt_match = Some(pat.to_string());
    }
    if let Some(n) = json
        .get("crash_before_first_chunk_spawns")
        .and_then(Json::as_u64)
    {
        s.crash_before_first_chunk_spawns = n;
    }
    if let Some(n) = json
        .get("crash_after_first_chunk_spawns")
        .and_then(Json::as_u64)
    {
        s.crash_after_first_chunk_spawns = n;
    }
    if let Some(b) = json.get("auth_error_on_prompt").and_then(Json::as_bool) {
        s.auth_error_on_prompt = b;
    }
    if let Some(b) = json
        .get("advertise_gemini_auth_method")
        .and_then(Json::as_bool)
    {
        s.advertise_gemini_auth_method = b;
    }
    s
}

fn sidecar_path(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    exe.with_file_name(name)
}

fn next_spawn_index(counter_path: &Path) -> u64 {
    let prev = fs::read_to_string(counter_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let next = prev + 1;
    let _ = fs::write(counter_path, next.to_string());
    next
}

struct SharedIo {
    stdout_lock: Mutex<()>,
    audit_path: PathBuf,
    audit_lock: Mutex<()>,
    spawn_index: u64,
    cancelled_sessions: Mutex<HashMap<String, Arc<AtomicBool>>>,
    permission_waiter: (Mutex<Option<Json>>, Condvar),
    concurrent_gate: (Mutex<usize>, Condvar),
}

impl SharedIo {
    fn audit(&self, entry: Json) {
        let _g = self.audit_lock.lock().unwrap();
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.audit_path)
        {
            let _ = writeln!(file, "{}", entry.to_json_string());
            let _ = file.flush();
        }
    }

    fn send(&self, msg: &Json) {
        let line = msg.to_json_string();
        let _g = self.stdout_lock.lock().unwrap();
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }

    fn register_cancel(&self, session_id: &str) -> Arc<AtomicBool> {
        let mut map = self.cancelled_sessions.lock().unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        map.insert(session_id.to_string(), Arc::clone(&flag));
        flag
    }

    fn mark_cancelled(&self, session_id: &str) {
        let map = self.cancelled_sessions.lock().unwrap();
        if let Some(flag) = map.get(session_id) {
            flag.store(true, Ordering::SeqCst);
        }
    }

    fn clear_cancel(&self, session_id: &str) {
        let mut map = self.cancelled_sessions.lock().unwrap();
        map.remove(session_id);
    }
}

fn sleep_interruptible(ms: u64, cancel: &AtomicBool) -> bool {
    let deadline = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < deadline {
        if cancel.load(Ordering::SeqCst) {
            return true;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        thread::sleep(rem.min(Duration::from_millis(10)));
    }
    cancel.load(Ordering::SeqCst)
}

fn send_chunk(io: &SharedIo, session_id: &str, text: &str) {
    let msg = Json::Obj(vec![
        ("jsonrpc".into(), Json::Str("2.0".into())),
        ("method".into(), Json::Str("session/update".into())),
        (
            "params".into(),
            Json::Obj(vec![
                ("sessionId".into(), Json::Str(session_id.into())),
                (
                    "update".into(),
                    Json::Obj(vec![
                        (
                            "sessionUpdate".into(),
                            Json::Str("agent_message_chunk".into()),
                        ),
                        (
                            "content".into(),
                            Json::Obj(vec![
                                ("type".into(), Json::Str("text".into())),
                                ("text".into(), Json::Str(text.into())),
                            ]),
                        ),
                    ]),
                ),
            ]),
        ),
    ]);
    io.send(&msg);
}

fn main() {
    if env::args().nth(1).as_deref() == Some("--version") {
        println!("agy 1.6.3-test");
        return;
    }

    let exe = env::current_exe().unwrap_or_else(|_| PathBuf::from("fake-agy"));
    let scenario_path = sidecar_path(&exe, ".scenario.json");
    let audit_path = sidecar_path(&exe, ".audit.jsonl");
    let counter_path = sidecar_path(&exe, ".spawn_count");

    let scenario = load_scenario(&scenario_path);
    let spawn_index = next_spawn_index(&counter_path);

    let shared = Arc::new(SharedIo {
        stdout_lock: Mutex::new(()),
        audit_path,
        audit_lock: Mutex::new(()),
        spawn_index,
        cancelled_sessions: Mutex::new(HashMap::new()),
        permission_waiter: (Mutex::new(None), Condvar::new()),
        concurrent_gate: (Mutex::new(0), Condvar::new()),
    });

    let args: Vec<Json> = env::args().skip(1).map(Json::Str).collect();
    let cwd = env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut cwd_entries: Vec<String> = fs::read_dir(&cwd)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    cwd_entries.sort();

    let gemini_key = match env::var("GEMINI_API_KEY") {
        Ok(v) => Json::Str(v),
        Err(_) => Json::Null,
    };

    shared.audit(Json::Obj(vec![
        ("event".into(), Json::Str("spawn".into())),
        ("spawn_index".into(), Json::Int(spawn_index as i64)),
        ("pid".into(), Json::Int(std::process::id() as i64)),
        ("args".into(), Json::Arr(args)),
        ("cwd".into(), Json::Str(cwd)),
        ("gemini_api_key".into(), gemini_key),
        (
            "cwd_entries".into(),
            Json::Arr(cwd_entries.into_iter().map(Json::Str).collect()),
        ),
    ]));

    let session_seq = AtomicU64::new(0);
    let stdin = io::stdin();

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(msg) = Parser::parse(trimmed) else {
            continue;
        };

        shared.audit(Json::Obj(vec![
            ("event".into(), Json::Str("rx".into())),
            ("spawn_index".into(), Json::Int(spawn_index as i64)),
            ("msg".into(), msg.clone()),
        ]));

        let method = msg.get("method").and_then(Json::as_str);
        let id = msg.get("id").cloned();

        // Client response to server->client `session/request_permission`
        if method.is_none() && id.as_ref().and_then(Json::as_i64) == Some(9001) {
            let (lock, cvar) = &shared.permission_waiter;
            let mut slot = lock.lock().unwrap();
            *slot = Some(msg);
            cvar.notify_all();
            continue;
        }

        let Some(method) = method else {
            continue;
        };

        match method {
            "initialize" => {
                if scenario.init_delay_ms > 0 {
                    thread::sleep(Duration::from_millis(scenario.init_delay_ms));
                }
                let mut result_fields = vec![
                    ("protocolVersion".into(), Json::Int(1)),
                    (
                        "agentInfo".into(),
                        Json::Obj(vec![
                            ("name".into(), Json::Str("Fake Antigravity ACP".into())),
                            ("version".into(), Json::Str("1.6.3-test".into())),
                        ]),
                    ),
                ];
                if scenario.advertise_gemini_auth_method {
                    result_fields.push((
                        "authMethods".into(),
                        Json::Arr(vec![Json::Obj(vec![(
                            "id".into(),
                            Json::Str("gemini-api-key".into()),
                        )])]),
                    ));
                }
                if let Some(id) = id {
                    shared.send(&Json::Obj(vec![
                        ("jsonrpc".into(), Json::Str("2.0".into())),
                        ("id".into(), id),
                        ("result".into(), Json::Obj(result_fields)),
                    ]));
                }
            }
            "session/new" => {
                if scenario.mode == "auth_error" && !scenario.auth_error_on_prompt {
                    if let Some(id) = id {
                        shared.send(&Json::Obj(vec![
                            ("jsonrpc".into(), Json::Str("2.0".into())),
                            ("id".into(), id),
                            (
                                "error".into(),
                                Json::Obj(vec![
                                    ("code".into(), Json::Int(-32000)),
                                    (
                                        "message".into(),
                                        Json::Str(
                                            "Authentication required: please sign in".into(),
                                        ),
                                    ),
                                ]),
                            ),
                        ]));
                    }
                    continue;
                }
                let seq = session_seq.fetch_add(1, Ordering::SeqCst) + 1;
                let sid = format!("s{seq}");
                if let Some(id) = id {
                    shared.send(&Json::Obj(vec![
                        ("jsonrpc".into(), Json::Str("2.0".into())),
                        ("id".into(), id),
                        (
                            "result".into(),
                            Json::Obj(vec![("sessionId".into(), Json::Str(sid))]),
                        ),
                    ]));
                }
            }
            "session/set_config_option" | "session/close" | "authenticate" => {
                if let Some(id) = id {
                    shared.send(&Json::Obj(vec![
                        ("jsonrpc".into(), Json::Str("2.0".into())),
                        ("id".into(), id),
                        ("result".into(), Json::Obj(vec![])),
                    ]));
                }
            }
            "session/cancel" => {
                if let Some(sid) = msg
                    .get("params")
                    .and_then(|p| p.get("sessionId"))
                    .and_then(Json::as_str)
                {
                    shared.mark_cancelled(sid);
                }
            }
            "session/prompt" => {
                let Some(id) = id else {
                    continue;
                };
                let sid = msg
                    .get("params")
                    .and_then(|p| p.get("sessionId"))
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_string();
                let prompt_text = msg
                    .get("params")
                    .and_then(|p| p.get("prompt"))
                    .and_then(Json::as_arr)
                    .and_then(|arr| arr.first())
                    .and_then(|item| item.get("text"))
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_string();

                let io_ref = Arc::clone(&shared);
                let sc = scenario.clone();
                thread::spawn(move || {
                    handle_prompt(io_ref, sc, id, sid, prompt_text);
                });
            }
            _ => {
                if let Some(id) = id {
                    shared.send(&Json::Obj(vec![
                        ("jsonrpc".into(), Json::Str("2.0".into())),
                        ("id".into(), id),
                        (
                            "error".into(),
                            Json::Obj(vec![
                                ("code".into(), Json::Int(-32601)),
                                ("message".into(), Json::Str("Method not found".into())),
                            ]),
                        ),
                    ]));
                }
            }
        }
    }
}

fn handle_prompt(
    io: Arc<SharedIo>,
    scenario: Scenario,
    id: Json,
    sid: String,
    prompt_text: String,
) {
    let cancel_flag = io.register_cancel(&sid);

    if scenario.crash_before_first_chunk_spawns > 0
        && io.spawn_index <= scenario.crash_before_first_chunk_spawns
    {
        eprintln!("simulated pre-first-token agy acp crash on spawn {}", io.spawn_index);
        std::process::exit(42);
    }

    if scenario.crash_after_first_chunk_spawns > 0
        && io.spawn_index <= scenario.crash_after_first_chunk_spawns
    {
        send_chunk(&io, &sid, "{\"status\":\"rewrite\",\"rewrite\":\"Partial ");
        thread::sleep(Duration::from_millis(20));
        eprintln!("simulated mid-stream agy acp crash on spawn {}", io.spawn_index);
        std::process::exit(43);
    }

    match scenario.mode.as_str() {
        "auth_error" => {
            io.send(&Json::Obj(vec![
                ("jsonrpc".into(), Json::Str("2.0".into())),
                ("id".into(), id),
                (
                    "error".into(),
                    Json::Obj(vec![
                        ("code".into(), Json::Int(-32000)),
                        ("message".into(), Json::Str("Authentication required".into())),
                    ]),
                ),
            ]));
            io.clear_cancel(&sid);
            return;
        }
        "quota_error" => {
            io.send(&Json::Obj(vec![
                ("jsonrpc".into(), Json::Str("2.0".into())),
                ("id".into(), id),
                (
                    "error".into(),
                    Json::Obj(vec![
                        ("code".into(), Json::Int(-32603)),
                        (
                            "message".into(),
                            Json::Str("RESOURCE_EXHAUSTED: quota exceeded for gemini-helium".into()),
                        ),
                    ]),
                ),
            ]));
            io.clear_cancel(&sid);
            return;
        }
        "permission_then_complete" => {
            io.send(&Json::Obj(vec![
                ("jsonrpc".into(), Json::Str("2.0".into())),
                ("id".into(), Json::Int(9001)),
                ("method".into(), Json::Str("session/request_permission".into())),
                (
                    "params".into(),
                    Json::Obj(vec![
                        ("sessionId".into(), Json::Str(sid.clone())),
                        (
                            "toolCall".into(),
                            Json::Obj(vec![("title".into(), Json::Str("read_file".into()))]),
                        ),
                    ]),
                ),
            ]));
            let (lock, cvar) = &io.permission_waiter;
            let guard = lock.lock().unwrap();
            let _ = cvar
                .wait_timeout_while(guard, Duration::from_secs(3), |slot| slot.is_none())
                .unwrap();
        }
        "tool_call" => {
            io.send(&Json::Obj(vec![
                ("jsonrpc".into(), Json::Str("2.0".into())),
                ("method".into(), Json::Str("session/update".into())),
                (
                    "params".into(),
                    Json::Obj(vec![
                        ("sessionId".into(), Json::Str(sid.clone())),
                        (
                            "update".into(),
                            Json::Obj(vec![
                                ("sessionUpdate".into(), Json::Str("tool_call".into())),
                                ("toolCallId".into(), Json::Str("tc-1".into())),
                                ("title".into(), Json::Str("read_file".into())),
                                ("status".into(), Json::Str("pending".into())),
                            ]),
                        ),
                    ]),
                ),
            ]));
            // Wait up to 5s unless cancelled — adapter MUST abort immediately without waiting!
            let _ = sleep_interruptible(5_000, &cancel_flag);
            io.send(&Json::Obj(vec![
                ("jsonrpc".into(), Json::Str("2.0".into())),
                ("id".into(), id),
                (
                    "result".into(),
                    Json::Obj(vec![("stopReason".into(), Json::Str("cancelled".into()))]),
                ),
            ]));
            io.clear_cancel(&sid);
            return;
        }
        "concurrent_interleaved" => {
            let (lock, cvar) = &io.concurrent_gate;
            let mut count = lock.lock().unwrap();
            *count += 1;
            if *count >= 2 {
                cvar.notify_all();
            } else {
                let _ = cvar
                    .wait_timeout_while(count, Duration::from_secs(3), |c| *c < 2)
                    .unwrap();
            }
        }
        _ => {}
    }

    let chunks = if prompt_text.contains("<task>selection_lookup</task>") {
        &scenario.lookup_chunks
    } else {
        &scenario.chunks
    };

    let delay_applies = scenario.chunk_delay_ms > 0
        && scenario
            .slow_prompt_match
            .as_deref()
            .is_none_or(|pat| prompt_text.contains(pat));

    for (idx, chunk) in chunks.iter().enumerate() {
        if cancel_flag.load(Ordering::SeqCst) {
            break;
        }
        if idx == 0
            && scenario.first_chunk_delay_ms > 0
            && sleep_interruptible(scenario.first_chunk_delay_ms, &cancel_flag)
        {
            break;
        }
        if idx > 0 && delay_applies && sleep_interruptible(scenario.chunk_delay_ms, &cancel_flag) {
            break;
        }
        send_chunk(&io, &sid, chunk);
    }

    let stop_reason = if cancel_flag.load(Ordering::SeqCst) {
        "cancelled"
    } else {
        "end_turn"
    };

    io.send(&Json::Obj(vec![
        ("jsonrpc".into(), Json::Str("2.0".into())),
        ("id".into(), id),
        (
            "result".into(),
            Json::Obj(vec![("stopReason".into(), Json::Str(stop_reason.into()))]),
        ),
    ]));
    io.clear_cancel(&sid);
}
