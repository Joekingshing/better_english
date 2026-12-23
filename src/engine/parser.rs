use crate::engine::protection::{replace_placeholders_for_preview, MaskedBlock};
use crate::ws::protocol::{CoachChip, CoachStatus};
use serde::Deserialize;

pub const LOOKAHEAD_CHARS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoachStreamEvent {
    Status(CoachStatus),
    RewriteDelta(String),
    Chip(CoachChip),
    Note(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinalParseError {
    BlankWhitespace,
    MalformedJson(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParsedCoachResponse {
    pub status: CoachStatus,
    pub rewrite: String,
    pub chips: Vec<CoachChip>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
enum StringDecodeState {
    Normal,
    Escape,
    UnicodeHex { buf: [u8; 4], len: usize },
}

#[derive(Debug, Clone)]
struct JsonStringDecoder {
    state: StringDecodeState,
    pending_high_surrogate: Option<u16>,
    out: String,
}

impl JsonStringDecoder {
    fn new() -> Self {
        Self {
            state: StringDecodeState::Normal,
            pending_high_surrogate: None,
            out: String::new(),
        }
    }

    /// Feeds one character from inside a JSON string (after the opening `"`).
    /// Returns `true` when the closing `"` is consumed.
    fn feed(&mut self, ch: char) -> bool {
        match &mut self.state {
            StringDecodeState::Normal => {
                if ch == '\\' {
                    self.state = StringDecodeState::Escape;
                    return false;
                }
                if self.pending_high_surrogate.take().is_some() {
                    self.out.push('\u{FFFD}');
                }
                if ch == '"' {
                    return true;
                }
                self.out.push(ch);
                false
            }
            StringDecodeState::Escape => {
                if ch == 'u' {
                    self.state = StringDecodeState::UnicodeHex {
                        buf: [0; 4],
                        len: 0,
                    };
                    return false;
                }
                if self.pending_high_surrogate.take().is_some() {
                    self.out.push('\u{FFFD}');
                }
                match ch {
                    '"' => self.out.push('"'),
                    '\\' => self.out.push('\\'),
                    '/' => self.out.push('/'),
                    'b' => self.out.push('\u{0008}'),
                    'f' => self.out.push('\u{000C}'),
                    'n' => self.out.push('\n'),
                    'r' => self.out.push('\r'),
                    't' => self.out.push('\t'),
                    other => self.out.push(other),
                }
                self.state = StringDecodeState::Normal;
                false
            }
            StringDecodeState::UnicodeHex { buf, len } => {
                if ch.is_ascii_hexdigit() {
                    buf[*len] = ch as u8;
                    *len += 1;
                    if *len == 4 {
                        let hex = std::str::from_utf8(buf).unwrap_or("0000");
                        let code_unit = u16::from_str_radix(hex, 16).unwrap_or(0xFFFD);
                        self.state = StringDecodeState::Normal;
                        self.push_utf16_unit(code_unit);
                    }
                    false
                } else {
                    // Malformed \u escape; recover cleanly without crashing.
                    if self.pending_high_surrogate.take().is_some() {
                        self.out.push('\u{FFFD}');
                    }
                    self.out.push('\u{FFFD}');
                    self.state = StringDecodeState::Normal;
                    ch == '"'
                }
            }
        }
    }

    fn push_utf16_unit(&mut self, unit: u16) {
        if (0xD800..=0xDBFF).contains(&unit) {
            if self.pending_high_surrogate.take().is_some() {
                self.out.push('\u{FFFD}');
            }
            self.pending_high_surrogate = Some(unit);
        } else if (0xDC00..=0xDFFF).contains(&unit) {
            if let Some(hi) = self.pending_high_surrogate.take() {
                let combined =
                    0x10000 + ((((hi as u32) - 0xD800) << 10) | ((unit as u32) - 0xDC00));
                self.out
                    .push(char::from_u32(combined).unwrap_or('\u{FFFD}'));
            } else {
                self.out.push('\u{FFFD}');
            }
        } else {
            if self.pending_high_surrogate.take().is_some() {
                self.out.push('\u{FFFD}');
            }
            self.out
                .push(char::from_u32(unit as u32).unwrap_or('\u{FFFD}'));
        }
    }
}

#[derive(Debug, Clone)]
enum ArrayKind {
    Chips,
    Notes,
}

#[derive(Debug, Clone)]
enum SkipValueState {
    Start,
    InString { escaped: bool },
    Composite { depth: usize, in_string: bool, escaped: bool },
    Primitive,
}

#[derive(Debug, Clone)]
enum ParserState {
    ExpectRootBrace,
    ExpectKeyOrEnd,
    ReadingKey(JsonStringDecoder),
    ExpectColon(String),
    ExpectStatusQuote,
    ReadingStatus(JsonStringDecoder),
    ExpectRewriteQuote,
    ReadingRewrite(JsonStringDecoder),
    ExpectArrayStart(ArrayKind),
    InChipsExpectItemOrEnd,
    InChipsObject {
        buf: String,
        depth: usize,
        in_string: bool,
        escaped: bool,
    },
    InNotesExpectItemOrEnd,
    InNotesString(JsonStringDecoder),
    SkipValue(SkipValueState),
    Done,
}

/// True Rust incremental streaming JSON parser for `prompt_coaching_v1`.
/// Strips optional Markdown code fences, handles split chunks & UTF-16 escape surrogates,
/// buffers trailing `{` / `{{...` up to 16 chars during `rewrite` streaming, and validates
/// the full JSON object strictly via `serde` on completion.
pub struct IncrementalCoachParser {
    raw: String,
    fence_resolved: bool,
    scan_pos: usize,
    state: ParserState,
    emitted_status: bool,
    emitted_rewrite_bytes: usize,
    blocks: Vec<MaskedBlock>,
}

impl Default for IncrementalCoachParser {
    fn default() -> Self {
        Self::new()
    }
}

impl IncrementalCoachParser {
    pub fn new() -> Self {
        Self::with_blocks(Vec::new())
    }

    pub fn with_blocks(blocks: Vec<MaskedBlock>) -> Self {
        Self {
            raw: String::new(),
            fence_resolved: false,
            scan_pos: 0,
            state: ParserState::ExpectRootBrace,
            emitted_status: false,
            emitted_rewrite_bytes: 0,
            blocks,
        }
    }

    pub fn push_chunk(&mut self, chunk: &str) -> Vec<CoachStreamEvent> {
        self.raw.push_str(chunk);
        let mut events = Vec::new();

        if !self.resolve_leading_fence() {
            return events;
        }

        while self.scan_pos < self.raw.len() {
            let ch = self.raw[self.scan_pos..]
                .chars()
                .next()
                .expect("valid utf-8 boundary");
            let ch_len = ch.len_utf8();

            let mut consume = true;
            let state = std::mem::replace(&mut self.state, ParserState::Done);

            self.state = match state {
                ParserState::ExpectRootBrace => {
                    if ch.is_whitespace() {
                        ParserState::ExpectRootBrace
                    } else if ch == '{' {
                        ParserState::ExpectKeyOrEnd
                    } else {
                        ParserState::ExpectRootBrace
                    }
                }
                ParserState::ExpectKeyOrEnd => {
                    if ch.is_whitespace() || ch == ',' {
                        ParserState::ExpectKeyOrEnd
                    } else if ch == '"' {
                        ParserState::ReadingKey(JsonStringDecoder::new())
                    } else if ch == '}' {
                        ParserState::Done
                    } else {
                        ParserState::ExpectKeyOrEnd
                    }
                }
                ParserState::ReadingKey(mut dec) => {
                    if dec.feed(ch) {
                        ParserState::ExpectColon(dec.out)
                    } else {
                        ParserState::ReadingKey(dec)
                    }
                }
                ParserState::ExpectColon(key) => {
                    if ch.is_whitespace() {
                        ParserState::ExpectColon(key)
                    } else if ch == ':' {
                        match key.as_str() {
                            "status" => ParserState::ExpectStatusQuote,
                            "rewrite" => ParserState::ExpectRewriteQuote,
                            "chips" => ParserState::ExpectArrayStart(ArrayKind::Chips),
                            "notes" => ParserState::ExpectArrayStart(ArrayKind::Notes),
                            _ => ParserState::SkipValue(SkipValueState::Start),
                        }
                    } else {
                        ParserState::SkipValue(SkipValueState::Start)
                    }
                }
                ParserState::ExpectStatusQuote => {
                    if ch.is_whitespace() {
                        ParserState::ExpectStatusQuote
                    } else if ch == '"' {
                        ParserState::ReadingStatus(JsonStringDecoder::new())
                    } else {
                        consume = false;
                        ParserState::SkipValue(SkipValueState::Start)
                    }
                }
                ParserState::ReadingStatus(mut dec) => {
                    if dec.feed(ch) {
                        if !self.emitted_status {
                            match dec.out.as_str() {
                                "natural" => {
                                    self.emitted_status = true;
                                    events.push(CoachStreamEvent::Status(CoachStatus::Natural));
                                }
                                "rewrite" => {
                                    self.emitted_status = true;
                                    events.push(CoachStreamEvent::Status(CoachStatus::Rewrite));
                                }
                                _ => {}
                            }
                        }
                        ParserState::ExpectKeyOrEnd
                    } else {
                        ParserState::ReadingStatus(dec)
                    }
                }
                ParserState::ExpectRewriteQuote => {
                    if ch.is_whitespace() {
                        ParserState::ExpectRewriteQuote
                    } else if ch == '"' {
                        self.emitted_rewrite_bytes = 0;
                        ParserState::ReadingRewrite(JsonStringDecoder::new())
                    } else {
                        consume = false;
                        ParserState::SkipValue(SkipValueState::Start)
                    }
                }
                ParserState::ReadingRewrite(mut dec) => {
                    let closed = dec.feed(ch);
                    self.emit_rewrite_delta(&dec.out, closed, &mut events);
                    if closed {
                        ParserState::ExpectKeyOrEnd
                    } else {
                        ParserState::ReadingRewrite(dec)
                    }
                }
                ParserState::ExpectArrayStart(kind) => {
                    if ch.is_whitespace() {
                        ParserState::ExpectArrayStart(kind)
                    } else if ch == '[' {
                        match kind {
                            ArrayKind::Chips => ParserState::InChipsExpectItemOrEnd,
                            ArrayKind::Notes => ParserState::InNotesExpectItemOrEnd,
                        }
                    } else {
                        consume = false;
                        ParserState::SkipValue(SkipValueState::Start)
                    }
                }
                ParserState::InChipsExpectItemOrEnd => {
                    if ch.is_whitespace() || ch == ',' {
                        ParserState::InChipsExpectItemOrEnd
                    } else if ch == ']' {
                        ParserState::ExpectKeyOrEnd
                    } else if ch == '{' {
                        ParserState::InChipsObject {
                            buf: "{".to_string(),
                            depth: 1,
                            in_string: false,
                            escaped: false,
                        }
                    } else {
                        ParserState::InChipsExpectItemOrEnd
                    }
                }
                ParserState::InChipsObject {
                    mut buf,
                    mut depth,
                    mut in_string,
                    mut escaped,
                } => {
                    buf.push(ch);
                    if in_string {
                        if escaped {
                            escaped = false;
                        } else if ch == '\\' {
                            escaped = true;
                        } else if ch == '"' {
                            in_string = false;
                        }
                    } else {
                        match ch {
                            '"' => in_string = true,
                            '{' => depth += 1,
                            '}' => {
                                depth -= 1;
                                if depth == 0 {
                                    if let Ok(chip) = serde_json::from_str::<CoachChip>(&buf) {
                                        events.push(CoachStreamEvent::Chip(chip));
                                    }
                                    self.scan_pos += ch_len;
                                    self.state = ParserState::InChipsExpectItemOrEnd;
                                    continue;
                                }
                            }
                            _ => {}
                        }
                    }
                    ParserState::InChipsObject {
                        buf,
                        depth,
                        in_string,
                        escaped,
                    }
                }
                ParserState::InNotesExpectItemOrEnd => {
                    if ch.is_whitespace() || ch == ',' {
                        ParserState::InNotesExpectItemOrEnd
                    } else if ch == ']' {
                        ParserState::ExpectKeyOrEnd
                    } else if ch == '"' {
                        ParserState::InNotesString(JsonStringDecoder::new())
                    } else {
                        ParserState::InNotesExpectItemOrEnd
                    }
                }
                ParserState::InNotesString(mut dec) => {
                    if dec.feed(ch) {
                        if !dec.out.trim().is_empty() {
                            events.push(CoachStreamEvent::Note(dec.out));
                        }
                        ParserState::InNotesExpectItemOrEnd
                    } else {
                        ParserState::InNotesString(dec)
                    }
                }
                ParserState::SkipValue(skip) => match skip {
                    SkipValueState::Start => {
                        if ch.is_whitespace() {
                            ParserState::SkipValue(SkipValueState::Start)
                        } else if ch == '"' {
                            ParserState::SkipValue(SkipValueState::InString { escaped: false })
                        } else if ch == '{' || ch == '[' {
                            ParserState::SkipValue(SkipValueState::Composite {
                                depth: 1,
                                in_string: false,
                                escaped: false,
                            })
                        } else {
                            ParserState::SkipValue(SkipValueState::Primitive)
                        }
                    }
                    SkipValueState::InString { escaped } => {
                        if escaped {
                            ParserState::SkipValue(SkipValueState::InString { escaped: false })
                        } else if ch == '\\' {
                            ParserState::SkipValue(SkipValueState::InString { escaped: true })
                        } else if ch == '"' {
                            ParserState::ExpectKeyOrEnd
                        } else {
                            ParserState::SkipValue(SkipValueState::InString { escaped: false })
                        }
                    }
                    SkipValueState::Composite {
                        mut depth,
                        mut in_string,
                        mut escaped,
                    } => {
                        if in_string {
                            if escaped {
                                escaped = false;
                            } else if ch == '\\' {
                                escaped = true;
                            } else if ch == '"' {
                                in_string = false;
                            }
                        } else {
                            match ch {
                                '"' => in_string = true,
                                '{' | '[' => depth += 1,
                                '}' | ']' => {
                                    depth -= 1;
                                    if depth == 0 {
                                        self.scan_pos += ch_len;
                                        self.state = ParserState::ExpectKeyOrEnd;
                                        continue;
                                    }
                                }
                                _ => {}
                            }
                        }
                        ParserState::SkipValue(SkipValueState::Composite {
                            depth,
                            in_string,
                            escaped,
                        })
                    }
                    SkipValueState::Primitive => {
                        if ch == ',' || ch == '}' {
                            consume = false;
                            ParserState::ExpectKeyOrEnd
                        } else {
                            ParserState::SkipValue(SkipValueState::Primitive)
                        }
                    }
                },
                ParserState::Done => ParserState::Done,
            };

            if consume {
                self.scan_pos += ch_len;
            }
        }

        events
    }

    fn resolve_leading_fence(&mut self) -> bool {
        if self.fence_resolved {
            return true;
        }
        let trimmed_offset = self
            .raw
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(self.raw.len());
        let rest = &self.raw[trimmed_offset..];
        if rest.is_empty() {
            return false;
        }
        if rest.starts_with("```") {
            if let Some(nl) = rest.find('\n') {
                self.scan_pos = trimmed_offset + nl + 1;
                self.fence_resolved = true;
                return true;
            }
            return false;
        }
        // Still possibly receiving opening backticks (` or ``)
        if rest.len() < 3 && rest.chars().all(|c| c == '`') {
            return false;
        }
        self.scan_pos = trimmed_offset;
        self.fence_resolved = true;
        true
    }

    fn emit_rewrite_delta(
        &mut self,
        decoded: &str,
        closed: bool,
        events: &mut Vec<CoachStreamEvent>,
    ) {
        let mut safe_end = decoded.len();
        if !closed && safe_end > self.emitted_rewrite_bytes {
            let tail = &decoded[self.emitted_rewrite_bytes..];
            let mut held_back = false;
            if let Some(rel) = tail.rfind("{{") {
                let candidate = &tail[rel..];
                if !candidate.contains("}}") && candidate.chars().count() <= LOOKAHEAD_CHARS {
                    safe_end = self.emitted_rewrite_bytes + rel;
                    held_back = true;
                }
            }
            if !held_back && tail.ends_with('{') {
                safe_end = decoded.len() - 1;
            }
        }
        if safe_end > self.emitted_rewrite_bytes {
            let raw_delta = &decoded[self.emitted_rewrite_bytes..safe_end];
            self.emitted_rewrite_bytes = safe_end;
            let delta = replace_placeholders_for_preview(raw_delta, &self.blocks);
            if !delta.is_empty() {
                events.push(CoachStreamEvent::RewriteDelta(delta));
            }
        }
    }

    /// Strips optional Markdown code fences and strictly parses the final JSON payload.
    pub fn finish(&self) -> Result<ParsedCoachResponse, FinalParseError> {
        let trimmed = self.raw.trim();
        if trimmed.is_empty() {
            return Err(FinalParseError::BlankWhitespace);
        }

        let mut body = trimmed;
        if let Some(after_open) = body.strip_prefix("```") {
            if let Some(nl) = after_open.find('\n') {
                body = &after_open[nl + 1..];
            } else {
                return Err(FinalParseError::MalformedJson(
                    "Incomplete Markdown code fence".to_string(),
                ));
            }
        }
        body = body.trim();
        if let Some(before_close) = body.strip_suffix("```") {
            body = before_close.trim();
        }
        if body.is_empty() {
            return Err(FinalParseError::BlankWhitespace);
        }

        let parsed: ParsedCoachResponse = serde_json::from_str(body)
            .map_err(|err| FinalParseError::MalformedJson(err.to_string()))?;

        if !matches!(parsed.status, CoachStatus::Natural | CoachStatus::Rewrite) {
            return Err(FinalParseError::MalformedJson(format!(
                "Invalid coaching status: {:?}",
                parsed.status
            )));
        }

        Ok(parsed)
    }
}
