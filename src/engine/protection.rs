//! Non-prose token protection for Prompt Coaching (docs/spec/mvp.md §3.4):
//! - Tier 1: deterministic short-circuit pass-through (zero Coach Backend calls)
//! - Tier 2: deterministic placeholder masking, preview pills, retry & fallback
//! - Tier 3: inline token extraction & verification

const TRIVIAL_CONFIRMATIONS: &[&str] = &[
    "y", "yes", "n", "no", "ok", "okay", "k", "done", "lgtm", "continue", "proceed",
];

pub fn contains_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c as u32,
            0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xF900..=0xFAFF
                | 0x20000..=0x2A6DF
                | 0x3000..=0x303F
                | 0xFF00..=0xFFEF
        )
    })
}

/// Returns `true` when `draft` has no prose to coach and should short-circuit
/// directly with `coach.status: "passthrough"` without invoking the Coach Backend.
pub fn is_tier1_short_circuit(draft: &str) -> bool {
    let trimmed = draft.trim();
    if trimmed.is_empty() {
        return true;
    }

    // Trivial confirmations (case-insensitive exact match)
    if TRIVIAL_CONFIRMATIONS
        .iter()
        .any(|&word| trimmed.eq_ignore_ascii_case(word))
    {
        return true;
    }

    // Leading `!` shell command (`^![\s\S]+`)
    if trimmed.starts_with('!') && trimmed.len() > 1 {
        return true;
    }

    // Bare `/slash` command (`^/[A-Za-z0-9_.:-]+(?:\s+\S+)?$`, no CJK, <= 2 tokens)
    if is_bare_slash_command(trimmed) {
        return true;
    }

    // Standalone URL (`^https?://\S+$`)
    if is_standalone_url(trimmed) {
        return true;
    }

    // Standalone filesystem path (`^(?:[A-Za-z]:\\|~/|/|\.\.?/)\S+$`)
    if is_standalone_path(trimmed) {
        return true;
    }

    // Pure fenced code block(s) with no prose outside fences
    if is_pure_fenced_code(trimmed) {
        return true;
    }

    // Multi-line pure stack-trace / log paste (every non-empty line matches)
    if is_pure_multiline_trace_or_log(trimmed) {
        return true;
    }

    false
}

fn is_bare_slash_command(trimmed: &str) -> bool {
    if contains_cjk(trimmed) || !trimmed.starts_with('/') {
        return false;
    }
    let mut tokens = trimmed.split_whitespace();
    let Some(cmd) = tokens.next() else {
        return false;
    };
    let _arg = tokens.next();
    if tokens.next().is_some() {
        return false;
    }
    cmd.len() >= 2
        && cmd[1..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

fn is_standalone_url(trimmed: &str) -> bool {
    if trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let rest = if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    !rest.is_empty()
}

fn is_standalone_path(trimmed: &str) -> bool {
    if trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let bytes = trimmed.as_bytes();
    // Windows drive path: C:\...
    if bytes.len() > 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2] == b'\\'
    {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return !rest.is_empty();
    }
    if let Some(rest) = trimmed.strip_prefix("./") {
        return !rest.is_empty();
    }
    if let Some(rest) = trimmed.strip_prefix("../") {
        return !rest.is_empty();
    }
    if let Some(rest) = trimmed.strip_prefix('/') {
        return !rest.is_empty();
    }
    false
}

/// Finds byte ranges `(start, end)` of closed fenced code blocks (`` ```...``` ``).
pub(crate) fn find_fenced_code_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            let open_start = i;
            let mut ticks = 0usize;
            while i < bytes.len() && bytes[i] == b'`' {
                ticks += 1;
                i += 1;
            }
            if ticks >= 3 {
                // Find matching closing fence of at least `ticks` backticks.
                if let Some(close_end) = find_closing_fence(text, i, ticks) {
                    spans.push((open_start, close_end));
                    i = close_end;
                    continue;
                }
            }
        } else {
            let ch = text[i..].chars().next().expect("valid utf-8 boundary");
            i += ch.len_utf8();
        }
    }

    spans
}

fn find_closing_fence(text: &str, mut pos: usize, min_ticks: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    // Skip optional info string on the opening fence line (only if there is a newline).
    if let Some(nl_rel) = text[pos..].find('\n') {
        let info = &text[pos..pos + nl_rel];
        // Handle single-line fenced block like ```code``` on one line.
        if let Some(inline_close) = find_inline_ticks(info, min_ticks) {
            return Some(pos + inline_close);
        }
        pos += nl_rel + 1;
    } else {
        // Single-line text with no newline.
        if let Some(inline_close) = find_inline_ticks(&text[pos..], min_ticks) {
            return Some(pos + inline_close);
        }
        return None;
    }

    while pos < bytes.len() {
        // Allow leading spaces/tabs before closing fence.
        let mut scan = pos;
        while scan < bytes.len() && matches!(bytes[scan], b' ' | b'\t') {
            scan += 1;
        }
        if scan < bytes.len() && bytes[scan] == b'`' {
            let mut count = 0usize;
            while scan + count < bytes.len() && bytes[scan + count] == b'`' {
                count += 1;
            }
            if count >= min_ticks {
                let after = scan + count;
                // Closing fence line must contain only trailing spaces/CR until LF or EOF.
                let rest_end = text[after..]
                    .find('\n')
                    .map(|rel| after + rel)
                    .unwrap_or(bytes.len());
                if text[after..rest_end]
                    .bytes()
                    .all(|b| matches!(b, b' ' | b'\t' | b'\r'))
                {
                    return Some(after);
                }
            }
        }
        if let Some(nl_rel) = text[pos..].find('\n') {
            pos += nl_rel + 1;
        } else {
            break;
        }
    }

    None
}

fn find_inline_ticks(slice: &str, min_ticks: usize) -> Option<usize> {
    let bytes = slice.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut count = 0;
            while i + count < bytes.len() && bytes[i + count] == b'`' {
                count += 1;
            }
            if count >= min_ticks {
                return Some(i + count);
            }
            i += count;
        } else {
            i += 1;
        }
    }
    None
}

fn is_pure_fenced_code(trimmed: &str) -> bool {
    let spans = find_fenced_code_spans(trimmed);
    if spans.is_empty() {
        return false;
    }
    let mut cursor = 0;
    for (start, end) in spans {
        if !trimmed[cursor..start].trim().is_empty() {
            return false;
        }
        cursor = end;
    }
    trimmed[cursor..].trim().is_empty()
}

fn is_pure_multiline_trace_or_log(trimmed: &str) -> bool {
    let lines: Vec<&str> = trimmed.lines().collect();
    let non_empty_count = lines.iter().filter(|l| !l.trim().is_empty()).count();
    if non_empty_count < 2 {
        return false;
    }
    let flags = classify_trace_or_log_lines(&lines);
    lines
        .iter()
        .zip(flags.iter())
        .all(|(line, &is_trace)| line.trim().is_empty() || is_trace)
}

/// Classifies each line as part of a stack-trace or structured log block across
/// JS/TS, Python, Rust, Go, Java, and timestamped/leveled logs.
pub(crate) fn classify_trace_or_log_lines(lines: &[&str]) -> Vec<bool> {
    let n = lines.len();
    let mut flags = vec![false; n];

    for i in 0..n {
        if is_direct_trace_or_log_line(lines[i]) {
            flags[i] = true;
        }
    }

    // Pass 2: contextual continuation lines (Python frame source/carets, Go call frames,
    // Rust panic messages, Rust compiler diagnostic gutters).
    for i in 0..n {
        let t = lines[i].trim();

        // Python `File "...", line N` followed by indented source line (+ optional caret line).
        if is_python_file_frame(t) && i + 1 < n {
            let next = lines[i + 1];
            let next_trimmed = next.trim();
            if !next_trimmed.is_empty()
                && (next.starts_with(' ') || next.starts_with('\t'))
                && !is_python_file_frame(next_trimmed)
            {
                flags[i + 1] = true;
                if i + 2 < n && is_caret_underline(lines[i + 2].trim()) {
                    flags[i + 2] = true;
                }
            }
        }

        // Go call frame (`pkg.Func(...)`) immediately preceding a `.go:<line>` location line.
        if i + 1 < n && is_go_file_line(lines[i + 1].trim()) && is_go_call_line(t) {
            flags[i] = true;
        }

        // Rust `thread '...' panicked at ...:` followed by panic message before backtrace/note.
        if is_rust_panic_header(t) && i + 1 < n && !lines[i + 1].trim().is_empty() {
            let has_following_trace = (i + 2..n.min(i + 5)).any(|k| flags[k]);
            if has_following_trace {
                flags[i + 1] = true;
            }
        }
    }

    // Rust compiler diagnostic gutter propagation (`|`, `42 | ...`, `= note:`, `= help:`).
    let mut changed = true;
    while changed {
        changed = false;
        for i in 0..n {
            if flags[i] {
                continue;
            }
            let t = lines[i].trim();
            if is_rust_diagnostic_gutter(t) {
                let adj = (i > 0 && flags[i - 1]) || (i + 1 < n && flags[i + 1]);
                if adj {
                    flags[i] = true;
                    changed = true;
                }
            }
        }
    }

    // Numbered backtrace frames (`0: func_name`) adjacent to `stack backtrace:` or other trace lines.
    for i in 0..n {
        if !flags[i] && is_numbered_backtrace_frame(lines[i]) {
            let adj = (i > 0 && flags[i - 1]) || (i + 1 < n && flags[i + 1]);
            if adj {
                flags[i] = true;
            }
        }
    }

    flags
}

fn is_direct_trace_or_log_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return false;
    }

    if is_at_stack_frame(t)
        || is_python_file_frame(t)
        || t.starts_with("Traceback (")
        || t == "During handling of the above exception, another exception occurred:"
        || t == "The above exception was the direct cause of the following exception:"
        || t.starts_with("Exception in thread ")
        || t.starts_with("Caused by:")
        || is_java_elided_frames(t)
        || t.starts_with("UnhandledPromiseRejection")
        || is_exception_header(t)
        || is_rust_panic_header(t)
        || t.eq_ignore_ascii_case("stack backtrace:")
        || is_rust_compiler_header(t)
        || (t.starts_with("--> ") && has_colon_line_number(t))
        || (t.starts_with("note: run with ") && t.contains("RUST_BACKTRACE"))
        || is_hex_backtrace_frame(t)
        || t.starts_with("panic:")
        || t.starts_with("fatal error:")
        || (t.starts_with("goroutine ") && (t.contains('[') || t.ends_with(':')))
        || is_go_file_line(t)
        || is_structured_log_line(t)
    {
        return true;
    }

    false
}

fn is_at_stack_frame(t: &str) -> bool {
    let Some(rest) = t.strip_prefix("at ").or_else(|| t.strip_prefix("at\t")) else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    if has_colon_line_number(rest) {
        return true;
    }
    if rest.contains("(Native Method)")
        || rest.contains("(Unknown Source)")
        || rest.contains("<anonymous>")
        || rest.contains("node:")
        || rest.contains("file://")
    {
        return true;
    }
    false
}

fn has_colon_line_number(s: &str) -> bool {
    let bytes = s.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b':' && i > 0 && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let prev = bytes[i - 1];
            if prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'-' | b'.' | b')' | b'>') {
                return true;
            }
        }
    }
    false
}

fn is_python_file_frame(t: &str) -> bool {
    t.starts_with("File \"") && t.contains("\", line ")
}

fn is_caret_underline(t: &str) -> bool {
    !t.is_empty()
        && t.contains('^')
        && t.bytes().all(|b| matches!(b, b'^' | b'~' | b' ' | b'-'))
}

fn is_java_elided_frames(t: &str) -> bool {
    let Some(rest) = t.strip_prefix("... ") else {
        return false;
    };
    rest.ends_with(" more") || rest.contains("common frames omitted")
}

fn is_exception_header(t: &str) -> bool {
    // Matches `TypeError: ...`, `KeyError: ...`, `java.lang.NullPointerException`, etc.
    let head = t.split_once(':').map(|(h, _)| h).unwrap_or(t);
    let has_colon = t.contains(':');
    if head.is_empty() || head.chars().any(char::is_whitespace) {
        return false;
    }
    let valid_ident = head
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$' | b':'));
    if !valid_ident {
        return false;
    }
    let looks_like_error = head.ends_with("Error")
        || head.ends_with("Exception")
        || head.ends_with("Panic")
        || head.ends_with("Fault");
    if !looks_like_error {
        return false;
    }
    // Require `:` after simple names (`Error:`, `TypeError:`) or qualified package (`java.lang.NullPointerException`).
    has_colon || head.contains('.')
}

fn is_rust_panic_header(t: &str) -> bool {
    (t.starts_with("thread '") && t.contains("panicked at ")) || t.starts_with("panicked at ")
}

fn is_rust_compiler_header(t: &str) -> bool {
    if let Some(rest) = t.strip_prefix("error[E") {
        if let Some(idx) = rest.find("]:") {
            return idx > 0 && rest[..idx].bytes().all(|b| b.is_ascii_digit());
        }
    }
    if let Some(rest) = t.strip_prefix("warning[") {
        if rest.contains("]:") {
            return true;
        }
    }
    false
}

fn is_hex_backtrace_frame(t: &str) -> bool {
    let Some((num, rest)) = t.split_once(':') else {
        return false;
    };
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let rest = rest.trim_start();
    rest.starts_with("0x") || rest.contains("::") || rest.contains("rust_begin_unwind")
}

fn is_numbered_backtrace_frame(line: &str) -> bool {
    let t = line.trim();
    let Some((num, rest)) = t.split_once(':') else {
        return false;
    };
    !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) && !rest.trim().is_empty()
}

fn is_rust_diagnostic_gutter(t: &str) -> bool {
    if t == "|" || t.starts_with("| ") || t.starts_with("= note:") || t.starts_with("= help:") {
        return true;
    }
    if let Some((left, _)) = t.split_once(" |") {
        return !left.is_empty() && left.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn is_go_file_line(t: &str) -> bool {
    if let Some(idx) = t.find(".go:") {
        let after = &t[idx + 4..];
        return after
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_digit);
    }
    false
}

fn is_go_call_line(t: &str) -> bool {
    if !t.ends_with(')') {
        return false;
    }
    let Some(open) = t.find('(') else {
        return false;
    };
    let name = &t[..open];
    !name.is_empty()
        && name.contains('.')
        && !name.chars().any(char::is_whitespace)
}

fn is_structured_log_line(t: &str) -> bool {
    let b = t.as_bytes();

    // ISO-8601 timestamp prefix: YYYY-MM-DD[T ]HH:MM:SS
    if b.len() >= 19
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && matches!(b[10], b'T' | b' ')
        && b[11..13].iter().all(u8::is_ascii_digit)
        && b[13] == b':'
        && b[14..16].iter().all(u8::is_ascii_digit)
        && b[16] == b':'
        && b[17..19].iter().all(u8::is_ascii_digit)
    {
        return true;
    }

    // Bracketed log level or timestamp: `[ERROR]`, `[WARN]`, `[INFO]`, `[DEBUG]`, `[2026-...]`
    if let Some(rest) = t.strip_prefix('[') {
        if let Some(close) = rest.find(']') {
            let inside = &rest[..close];
            if matches!(
                inside.to_ascii_uppercase().as_str(),
                "ERROR" | "WARN" | "WARNING" | "INFO" | "DEBUG" | "TRACE" | "FATAL"
            ) {
                return true;
            }
            let ib = inside.as_bytes();
            if ib.len() >= 10
                && ib[0..4].iter().all(u8::is_ascii_digit)
                && ib[4] == b'-'
                && ib[5..7].iter().all(u8::is_ascii_digit)
                && ib[7] == b'-'
                && ib[8..10].iter().all(u8::is_ascii_digit)
            {
                return true;
            }
        }
    }

    // Uppercase severity prefix: `ERROR `, `WARN:`, etc.
    for prefix in [
        "ERROR ", "ERROR:", "WARN ", "WARN:", "WARNING ", "WARNING:", "INFO ", "INFO:",
        "DEBUG ", "DEBUG:", "FATAL ", "FATAL:", "TRACE:",
    ] {
        if t.starts_with(prefix) {
            return true;
        }
    }

    // Key-value structured logs: `ts=... level=...` or `time=... msg=...`
    if (t.starts_with("ts=") || t.starts_with("time=") || t.starts_with("timestamp=") || t.starts_with("level="))
        && (t.contains(" level=") || t.contains(" msg="))
    {
        return true;
    }

    false
}

// ============================================================================
// Tier 2: Deterministic Placeholder Masking, Preview Pills & Lossless Restore
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskedBlockKind {
    Code,
    Trace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaskedBlock {
    pub token: String,
    pub kind: MaskedBlockKind,
    pub lines: usize,
    pub raw: String,
    pub pill: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tier2MaskResult {
    pub masked_draft: String,
    pub blocks: Vec<MaskedBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tier2RestoreResult {
    pub preview_rewrite: String,
    pub final_rewrite: String,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct LineSlice {
    start: usize,
    content_end: usize,
    next_start: usize,
}

fn split_line_slices(text: &str) -> Vec<LineSlice> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0;

    while start < bytes.len() {
        if let Some(rel) = text[start..].find('\n') {
            let lf = start + rel;
            let content_end = if lf > start && bytes[lf - 1] == b'\r' {
                lf - 1
            } else {
                lf
            };
            out.push(LineSlice {
                start,
                content_end,
                next_start: lf + 1,
            });
            start = lf + 1;
        } else {
            out.push(LineSlice {
                start,
                content_end: bytes.len(),
                next_start: bytes.len(),
            });
            break;
        }
    }

    out
}

/// Replaces fenced code blocks (`{{CODE_N}}`) and contiguous `>= 3`-line
/// stack-trace/log blocks (`{{TRACE_N}}`) while preserving exact raw bytes
/// for lossless restoration.
pub fn mask_tier2(draft: &str) -> Tier2MaskResult {
    let mut blocks: Vec<MaskedBlock> = Vec::new();

    // Pass 1: Mask fenced code blocks (` ```...``` `) byte-for-byte.
    let code_spans = find_fenced_code_spans(draft);
    let after_code = if code_spans.is_empty() {
        draft.to_string()
    } else {
        let mut out = String::with_capacity(draft.len());
        let mut cursor = 0usize;
        let mut code_idx = 0usize;

        for (start, end) in code_spans {
            out.push_str(&draft[cursor..start]);
            let raw = &draft[start..end];
            let mut token = format!("{{{{CODE_{code_idx}}}}}");
            while draft.contains(&token) {
                code_idx += 1;
                token = format!("{{{{CODE_{code_idx}}}}}");
            }
            code_idx += 1;
            let lines = raw.split('\n').count().max(1);
            let pill = format!("[code · {lines} lines]");
            blocks.push(MaskedBlock {
                token: token.clone(),
                kind: MaskedBlockKind::Code,
                lines,
                raw: raw.to_string(),
                pill,
            });
            out.push_str(&token);
            cursor = end;
        }
        out.push_str(&draft[cursor..]);
        out
    };

    // Pass 2: Mask contiguous stack-trace/log blocks (`>= 3` trace lines).
    let slices = split_line_slices(&after_code);
    let line_strs: Vec<&str> = slices
        .iter()
        .map(|s| &after_code[s.start..s.content_end])
        .collect();
    let flags = classify_trace_or_log_lines(&line_strs);

    let mut masked_draft = String::with_capacity(after_code.len());
    let mut trace_idx = 0usize;
    let mut i = 0usize;
    let n = slices.len();

    while i < n {
        if flags[i] {
            let run_start = i;
            let mut trace_count = 0usize;
            let mut last_trace = i;
            while i < n {
                if flags[i] {
                    trace_count += 1;
                    last_trace = i;
                    i += 1;
                } else if line_strs[i].trim().is_empty() && i + 1 < n && flags[i + 1] {
                    i += 1;
                } else {
                    break;
                }
            }

            if trace_count >= 3 {
                let raw_start = slices[run_start].start;
                let raw_end = slices[last_trace].content_end;
                let raw = &after_code[raw_start..raw_end];
                let mut token = format!("{{{{TRACE_{trace_idx}}}}}");
                while after_code.contains(&token) {
                    trace_idx += 1;
                    token = format!("{{{{TRACE_{trace_idx}}}}}");
                }
                trace_idx += 1;
                let lines = raw.split('\n').count().max(1);
                let pill = format!("[trace · {lines} lines]");
                blocks.push(MaskedBlock {
                    token: token.clone(),
                    kind: MaskedBlockKind::Trace,
                    lines,
                    raw: raw.to_string(),
                    pill,
                });
                masked_draft.push_str(&token);
                // Preserve the newline (if any) immediately following the trace block.
                masked_draft.push_str(&after_code[raw_end..slices[last_trace].next_start]);
                i = last_trace + 1;
                continue;
            }

            // Fewer than 3 trace lines: emit verbatim.
            let seg_start = slices[run_start].start;
            let seg_end = slices[i - 1].next_start;
            masked_draft.push_str(&after_code[seg_start..seg_end]);
        } else {
            masked_draft.push_str(&after_code[slices[i].start..slices[i].next_start]);
            i += 1;
        }
    }

    Tier2MaskResult {
        masked_draft,
        blocks,
    }
}

/// Single-pass replacement of `{{CODE_N}}` / `{{TRACE_N}}` placeholders with
/// compact UI preview pills (`[code · N lines]`, `[trace · N lines]`).
pub fn replace_placeholders_for_preview(text: &str, blocks: &[MaskedBlock]) -> String {
    if blocks.is_empty() || !text.contains("{{") {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        if rest.starts_with("{{") {
            if let Some(block) = blocks.iter().find(|b| rest.starts_with(&b.token)) {
                out.push_str(&block.pill);
                i += block.token.len();
                continue;
            }
        }
        let ch = rest.chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Verifies every Tier-2 placeholder appears exactly once in `rewrite`.
/// Returns `None` when intact, or `Some(repair_hint)` describing missing / duplicated tokens.
pub fn check_tier2_placeholders(rewrite: &str, blocks: &[MaskedBlock]) -> Option<String> {
    if blocks.is_empty() {
        return None;
    }
    let mut missing: Vec<&str> = Vec::new();
    let mut duplicated: Vec<&str> = Vec::new();
    for block in blocks {
        let count = rewrite.matches(&block.token).count();
        if count == 0 {
            missing.push(&block.token);
        } else if count > 1 {
            duplicated.push(&block.token);
        }
    }
    if missing.is_empty() && duplicated.is_empty() {
        return None;
    }

    let mut issues = Vec::new();
    if !missing.is_empty() {
        issues.push(format!("missing: {}", missing.join(", ")));
    }
    if !duplicated.is_empty() {
        issues.push(format!("duplicated: {}", duplicated.join(", ")));
    }
    let all_tokens: Vec<&str> = blocks.iter().map(|b| b.token.as_str()).collect();
    Some(format!(
        "Your previous response altered required placeholders ({}). Keep every placeholder ({}) verbatim and exactly once in \"rewrite\".",
        issues.join("; "),
        all_tokens.join(", ")
    ))
}

/// Deterministically restores Tier-2 placeholders in `rewrite` in a single left-to-right
/// pass so restored code blocks can never collide with other placeholders.
/// Missing blocks are appended at the end; duplicate occurrences are removed; warnings
/// are populated whenever fallback recovery occurred.
pub fn restore_tier2_blocks(rewrite: &str, blocks: &[MaskedBlock]) -> Tier2RestoreResult {
    if blocks.is_empty() {
        return Tier2RestoreResult {
            preview_rewrite: rewrite.to_string(),
            final_rewrite: rewrite.to_string(),
            warnings: Vec::new(),
        };
    }

    let mut seen_counts = vec![0usize; blocks.len()];
    let mut preview = String::with_capacity(rewrite.len());
    let mut final_out = String::with_capacity(rewrite.len() * 2);

    let mut i = 0usize;
    while i < rewrite.len() {
        let rest = &rewrite[i..];
        if rest.starts_with("{{") {
            if let Some((idx, block)) = blocks
                .iter()
                .enumerate()
                .find(|(_, b)| rest.starts_with(&b.token))
            {
                seen_counts[idx] += 1;
                if seen_counts[idx] == 1 {
                    preview.push_str(&block.pill);
                    final_out.push_str(&block.raw);
                }
                i += block.token.len();
                continue;
            }
        }
        let ch = rest.chars().next().expect("valid utf-8 boundary");
        preview.push(ch);
        final_out.push(ch);
        i += ch.len_utf8();
    }

    let mut warnings = Vec::new();
    for (idx, block) in blocks.iter().enumerate() {
        match seen_counts[idx] {
            0 => {
                if !final_out.trim_end().is_empty() {
                    final_out = format!("{}\n\n{}", final_out.trim_end(), block.raw);
                } else {
                    final_out = block.raw.clone();
                }
                if !preview.trim_end().is_empty() {
                    preview = format!("{}\n\n{}", preview.trim_end(), block.pill);
                } else {
                    preview = block.pill.clone();
                }
                warnings.push(format!(
                    "Restored omitted {} at end of rewrite ({})",
                    block.pill, block.token
                ));
            }
            1 => {}
            _ => {
                warnings.push(format!(
                    "Removed duplicate {} placeholder ({})",
                    block.pill, block.token
                ));
            }
        }
    }

    Tier2RestoreResult {
        preview_rewrite: preview,
        final_rewrite: final_out,
        warnings,
    }
}

// ============================================================================
// Tier 3: Inline Token Extraction & Verification (Zero Extra Backend Turns)
// ============================================================================

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
            | 0x3000..=0x303F
            | 0xFF00..=0xFFEF
    )
}

fn is_token_delimiter(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '<' | '>' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | '`' | ',' | ';'
        )
        || is_cjk_char(c)
}

fn is_token_start_boundary(text: &str, byte_idx: usize) -> bool {
    if byte_idx == 0 {
        return true;
    }
    let Some(prev) = text[..byte_idx].chars().next_back() else {
        return true;
    };
    prev.is_whitespace()
        || matches!(prev, '(' | '[' | '{' | '"' | '\'' | ',' | ';' | ':')
        || is_cjk_char(prev)
}

fn trim_trailing_sentence_punct(s: &str) -> &str {
    s.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}'])
}

fn push_unique(out: &mut Vec<String>, token: &str) {
    if !token.is_empty() && !out.iter().any(|existing| existing == token) {
        out.push(token.to_string());
    }
}

fn scan_until_delimiter(text: &str, start: usize) -> usize {
    let mut i = start;
    while i < text.len() {
        let ch = text[i..].chars().next().expect("valid utf-8 boundary");
        if is_token_delimiter(ch) {
            break;
        }
        i += ch.len_utf8();
    }
    i
}

fn looks_like_relative_fs_path(tok: &str) -> bool {
    if !tok.contains('/') || tok.starts_with('/') {
        return false;
    }
    if tok.ends_with('/') {
        return tok.len() >= 2;
    }
    let segments: Vec<&str> = tok.split('/').collect();
    if segments.iter().any(|s| s.is_empty()) {
        return false;
    }
    // File extension in final segment (e.g. `src/main.rs`, `docs/spec/mvp.md`)
    if let Some(last) = segments.last() {
        if let Some((stem, ext)) = last.rsplit_once('.') {
            if !stem.is_empty()
                && !ext.is_empty()
                && ext.len() <= 10
                && ext.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                return true;
            }
        }
    }
    // Multiple slashes with path-like characters (`_`, `-`, `.`, or digits)
    if segments.len() >= 3
        && segments
            .iter()
            .any(|s| s.bytes().any(|b| matches!(b, b'_' | b'-' | b'.') || b.is_ascii_digit()))
    {
        return true;
    }
    // Two-segment path containing underscore or dot-prefixed segment (e.g. `src/foo_bar`, `.github/workflows`)
    segments
        .iter()
        .any(|s| s.contains('_') || s.starts_with('.'))
}

/// Extracts unique Tier-3 inline protected tokens from `masked_draft` in order of appearance:
/// inline `` `code` ``, URLs, leading/inline `/slash` commands, `!` shell commands,
/// `@file`/`@subagent` references, `$skill` tokens, and filesystem paths.
pub fn extract_tier3_tokens(masked_draft: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let bytes = masked_draft.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let rest = &masked_draft[i..];

        // Skip Tier-2 placeholders (`{{CODE_N}}` / `{{TRACE_N}}`)
        if rest.starts_with("{{CODE_") || rest.starts_with("{{TRACE_") {
            if let Some(end_rel) = rest.find("}}") {
                i += end_rel + 2;
                continue;
            }
        }

        // 1. Inline `code` spans (single-line, non-empty)
        if bytes[i] == b'`' {
            let mut ticks = 0usize;
            while i + ticks < bytes.len() && bytes[i + ticks] == b'`' {
                ticks += 1;
            }
            if ticks == 1 {
                let after_open = i + 1;
                if let Some(close_rel) = masked_draft[after_open..].find(['`', '\n']) {
                    if bytes[after_open + close_rel] == b'`' && close_rel > 0 {
                        let span = &masked_draft[i..=after_open + close_rel];
                        push_unique(&mut tokens, span);
                        i = after_open + close_rel + 1;
                        continue;
                    }
                }
            }
            i += ticks;
            continue;
        }

        // 2. URLs (`http://...` or `https://...`)
        if (rest.starts_with("https://") || rest.starts_with("http://"))
            && is_token_start_boundary(masked_draft, i)
        {
            let end = scan_until_delimiter(masked_draft, i);
            let raw_url = trim_trailing_sentence_punct(&masked_draft[i..end]);
            let after_scheme = raw_url
                .strip_prefix("https://")
                .or_else(|| raw_url.strip_prefix("http://"))
                .unwrap_or("");
            if !after_scheme.is_empty() {
                push_unique(&mut tokens, raw_url);
                i = end;
                continue;
            }
        }

        if is_token_start_boundary(masked_draft, i) {
            // 3. `@file` / `@subagent` references (never matches emails like `a@b.com`)
            if bytes[i] == b'@' && i + 1 < bytes.len() {
                let end = scan_until_delimiter(masked_draft, i);
                let candidate = trim_trailing_sentence_punct(&masked_draft[i..end]);
                if candidate.len() >= 2
                    && candidate[1..].bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b':' | b'-')
                    })
                {
                    push_unique(&mut tokens, candidate);
                    i = end;
                    continue;
                }
            }

            // 4. `$skill` tokens (must begin with ASCII letter after `$`, rejecting `$50`)
            if bytes[i] == b'$'
                && i + 1 < bytes.len()
                && bytes[i + 1].is_ascii_alphabetic()
            {
                let end = scan_until_delimiter(masked_draft, i);
                let candidate = trim_trailing_sentence_punct(&masked_draft[i..end]);
                if candidate.len() >= 2
                    && candidate[1..].bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-')
                    })
                {
                    push_unique(&mut tokens, candidate);
                    i = end;
                    continue;
                }
            }

            // 5. Leading / inline `!` shell command token (`!git`, `!cargo`, `!./run.sh`)
            if bytes[i] == b'!'
                && i + 1 < bytes.len()
                && (bytes[i + 1].is_ascii_alphanumeric()
                    || matches!(bytes[i + 1], b'_' | b'.' | b'/' | b'-'))
            {
                let end = scan_until_delimiter(masked_draft, i);
                let candidate = trim_trailing_sentence_punct(&masked_draft[i..end]);
                if candidate.len() >= 2 {
                    push_unique(&mut tokens, candidate);
                    i = end;
                    continue;
                }
            }

            // 6. `/slash` commands and Unix absolute paths (`/plan`, `/usr/local/bin/agy`)
            if bytes[i] == b'/' && i + 1 < bytes.len() {
                let end = scan_until_delimiter(masked_draft, i);
                let candidate = trim_trailing_sentence_punct(&masked_draft[i..end]);
                if candidate.len() >= 2 {
                    let is_abs_path = candidate[1..].contains('/');
                    let is_slash_cmd = candidate.as_bytes()[1].is_ascii_alphabetic()
                        && candidate[1..].bytes().all(|b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-')
                        });
                    if is_abs_path || is_slash_cmd {
                        push_unique(&mut tokens, candidate);
                        i = end;
                        continue;
                    }
                }
            }

            // 7. Filesystem paths: Windows `C:\...`, `~/...`, `./...`, `../...`, relative `src/foo.rs`
            let is_win_path = bytes.len() > i + 3
                && bytes[i].is_ascii_alphabetic()
                && bytes[i + 1] == b':'
                && bytes[i + 2] == b'\\';
            let is_prefixed_path = rest.starts_with("~/")
                || rest.starts_with("./")
                || rest.starts_with("../");
            if is_win_path || is_prefixed_path {
                let end = scan_until_delimiter(masked_draft, i);
                let candidate = trim_trailing_sentence_punct(&masked_draft[i..end]);
                if candidate.len() > 2 {
                    push_unique(&mut tokens, candidate);
                    i = end;
                    continue;
                }
            }

            if bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_' {
                let end = scan_until_delimiter(masked_draft, i);
                let candidate = trim_trailing_sentence_punct(&masked_draft[i..end]);
                if looks_like_relative_fs_path(candidate) {
                    push_unique(&mut tokens, candidate);
                    i = end;
                    continue;
                }
            }
        }

        let ch = rest.chars().next().expect("valid utf-8 boundary");
        i += ch.len_utf8();
    }

    tokens
}

fn contains_token_intact(haystack: &str, token: &str) -> bool {
    if token.starts_with('`') && token.ends_with('`') {
        return haystack.contains(token);
    }

    let mut search_from = 0usize;
    while let Some(rel) = haystack[search_from..].find(token) {
        let start = search_from + rel;
        let end = start + token.len();

        let left_ok = if start == 0 {
            true
        } else {
            let prev = haystack[..start].chars().next_back().unwrap();
            !prev.is_ascii_alphanumeric() && !matches!(prev, '_' | '-')
        };

        let right_ok = if end == haystack.len() {
            true
        } else {
            let next = haystack[end..].chars().next().unwrap();
            if next.is_ascii_alphanumeric() || matches!(next, '_' | '-' | '/') {
                false
            } else if next == '.' {
                // Allow trailing sentence period (e.g. `@src/auth.rs.`), reject `.bak`.
                let after_dot = end + 1;
                haystack[after_dot..]
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_ascii_alphanumeric())
            } else {
                true
            }
        };

        if left_ok && right_ok {
            return true;
        }

        let step = haystack[start..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        search_from = start + step;
    }

    false
}

/// Verifies every Tier-3 inline protected token from `masked_draft` appears intact
/// in `final_rewrite`. Never triggers a retry; returns human-readable warnings for
/// the amber banner in `coach-composer`.
pub fn verify_tier3_tokens(masked_draft: &str, final_rewrite: &str) -> Vec<String> {
    extract_tier3_tokens(masked_draft)
        .into_iter()
        .filter(|tok| !contains_token_intact(final_rewrite, tok))
        .map(|tok| format!("Token altered or omitted: {tok}"))
        .collect()
}
