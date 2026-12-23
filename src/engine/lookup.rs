use crate::engine::cache::LookupCacheKey;
use crate::engine::parser::FinalParseError;
use crate::engine::prompt::{escape_xml_delimiters, PROMPT_VERSION, SYSTEM_PROMPT_V1};
use crate::engine::resilience::{
    should_auto_retry_provider_error, sleep_backoff_cancellable, RetryBudget,
};
use crate::engine::CoachEngine;
use crate::provider::{CoachTask, CompletionRequest, ProviderError};
use crate::ws::protocol::{
    LookupGloss, LookupKind, LookupTextField, RequestLane, ServerFrame, TimingMs,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub const SELECTION_LOOKUP_TEMPERATURE: f32 = 0.1;
pub const MAX_LOOKUP_GLOSSES: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookupStreamEvent {
    Meta {
        kind: LookupKind,
        headword: String,
        ipa: String,
        pos: String,
    },
    TextDelta {
        field: LookupTextField,
        delta: String,
    },
    Gloss(LookupGloss),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParsedLookupResponse {
    pub kind: LookupKind,
    pub headword: String,
    pub ipa: String,
    pub pos: String,
    pub meaning: String,
    pub note: String,
    pub glosses: Vec<LookupGloss>,
}

/// Deterministic identifier splitter for `camelCase`, `PascalCase`, `snake_case`,
/// `kebab-case`, and dotted symbols (`terminal.paste`, `foo.bar`).
/// Returns `None` for plain single words or multi-word prose.
pub fn split_identifier(selection: &str) -> Option<String> {
    let s = selection.trim();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let first = bytes[0];
    if !(first.is_ascii_alphabetic() || first == b'_' || first == b'$') {
        return None;
    }
    if !bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$' | b'-'))
    {
        return None;
    }

    let has_separator = s.contains('_') || s.contains('.') || s.contains('-');
    let chars: Vec<char> = s.chars().collect();
    let mut has_camel_boundary = false;
    for i in 1..chars.len() {
        if (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit())
            && chars[i].is_ascii_uppercase()
        {
            has_camel_boundary = true;
            break;
        }
        if i >= 2
            && chars[i - 2].is_ascii_uppercase()
            && chars[i - 1].is_ascii_uppercase()
            && chars[i].is_ascii_lowercase()
        {
            has_camel_boundary = true;
            break;
        }
    }
    if !has_separator && !has_camel_boundary {
        return None;
    }

    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    for i in 0..chars.len() {
        let c = chars[i];
        if matches!(c, '_' | '-' | '.' | '$') {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current).to_ascii_lowercase());
            }
            continue;
        }

        if !current.is_empty() {
            let prev = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(|n| n.is_ascii_lowercase());
            let boundary_lower_to_upper =
                (prev.is_ascii_lowercase() || prev.is_ascii_digit()) && c.is_ascii_uppercase();
            let boundary_acronym_to_word =
                prev.is_ascii_uppercase() && c.is_ascii_uppercase() && next_is_lower;

            if boundary_lower_to_upper || boundary_acronym_to_word {
                tokens.push(std::mem::take(&mut current).to_ascii_lowercase());
            }
        }
        current.push(c);
    }
    if !current.is_empty() {
        tokens.push(current.to_ascii_lowercase());
    }

    if tokens.len() >= 2 {
        Some(tokens.join(" "))
    } else {
        None
    }
}

/// IPA is strictly allowed ONLY for a single pure alphabetic English word
/// (never compound/camelCase/PascalCase/dotted identifiers or multi-word terms).
pub fn is_pure_single_english_word(selection: &str) -> bool {
    let s = selection.trim();
    !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_alphabetic())
        && split_identifier(s).is_none()
}

pub fn build_selection_lookup_user_message(
    selection: &str,
    context_before: &str,
    context_after: &str,
    identifier_split: Option<&str>,
) -> String {
    let esc_before = escape_xml_delimiters(context_before);
    let esc_sel = escape_xml_delimiters(selection);
    let esc_after = escape_xml_delimiters(context_after);
    let mut msg = format!(
        "<task>selection_lookup</task>\n<context_before>{esc_before}</context_before>\n<selection>{esc_sel}</selection>\n<context_after>{esc_after}</context_after>"
    );
    if let Some(split) = identifier_split {
        let esc_split = escape_xml_delimiters(split);
        msg.push_str(&format!("\n<identifier_split>{esc_split}</identifier_split>"));
    }
    msg
}

pub fn selection_lookup_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind", "headword", "ipa", "pos", "meaning", "note", "glosses"],
        "properties": {
            "kind": { "type": "string", "enum": ["word", "phrase", "sentence"] },
            "headword": { "type": "string" },
            "ipa": { "type": "string" },
            "pos": { "type": "string" },
            "meaning": { "type": "string" },
            "note": { "type": "string" },
            "glosses": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["en", "zh"],
                    "properties": {
                        "en": { "type": "string" },
                        "zh": { "type": "string" }
                    }
                }
            }
        }
    })
}

/// Estimates Selection Lookup `max_tokens`:
/// `clamp(selection_est_tokens * 2 + 140, 180, 320)`.
pub fn estimate_selection_lookup_max_tokens(selection: &str) -> u32 {
    let mut ascii_chars = 0usize;
    let mut non_ascii_chars = 0usize;
    for ch in selection.chars() {
        if ch.is_ascii() {
            ascii_chars += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    let est_tokens = ((ascii_chars as f64 / 4.0) + (non_ascii_chars as f64 * 1.5)).ceil();
    (est_tokens * 2.0 + 140.0).round().clamp(180.0, 320.0) as u32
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

#[derive(Debug, Clone, Copy)]
enum MetaField {
    Kind,
    Headword,
    Ipa,
    Pos,
}

#[derive(Debug, Clone)]
enum SkipValueState {
    Start,
    InString { escaped: bool },
    Composite { depth: usize, in_string: bool, escaped: bool },
    Primitive,
}

#[derive(Debug, Clone)]
enum LookupParserState {
    ExpectRootBrace,
    ExpectKeyOrEnd,
    ReadingKey(JsonStringDecoder),
    ExpectColon(String),
    ExpectMetaQuote(MetaField),
    ReadingMeta(MetaField, JsonStringDecoder),
    ExpectTextQuote(LookupTextField),
    ReadingText(LookupTextField, JsonStringDecoder),
    ExpectGlossesArray,
    InGlossesExpectItemOrEnd,
    InGlossObject {
        buf: String,
        depth: usize,
        in_string: bool,
        escaped: bool,
    },
    SkipValue(SkipValueState),
    Done,
}

/// Incremental streaming JSON parser for `selection_lookup_v1`.
/// Strips optional Markdown code fences, handles split chunks & UTF-16 surrogates,
/// enforces strict pure-single-word IPA rules on both streamed `lookup.meta` and
/// final `lookup.done`, and validates the full JSON via `serde`.
pub struct IncrementalLookupParser {
    allow_ipa: bool,
    raw: String,
    fence_resolved: bool,
    scan_pos: usize,
    state: LookupParserState,
    kind: Option<LookupKind>,
    headword: Option<String>,
    ipa: Option<String>,
    pos: Option<String>,
    emitted_meta: bool,
    emitted_meaning_bytes: usize,
    emitted_note_bytes: usize,
    emitted_glosses: usize,
}

impl IncrementalLookupParser {
    pub fn new(allow_ipa: bool) -> Self {
        Self {
            allow_ipa,
            raw: String::new(),
            fence_resolved: false,
            scan_pos: 0,
            state: LookupParserState::ExpectRootBrace,
            kind: None,
            headword: None,
            ipa: None,
            pos: None,
            emitted_meta: false,
            emitted_meaning_bytes: 0,
            emitted_note_bytes: 0,
            emitted_glosses: 0,
        }
    }

    pub fn push_chunk(&mut self, chunk: &str) -> Vec<LookupStreamEvent> {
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
            let state = std::mem::replace(&mut self.state, LookupParserState::Done);

            self.state = match state {
                LookupParserState::ExpectRootBrace => {
                    if ch.is_whitespace() {
                        LookupParserState::ExpectRootBrace
                    } else if ch == '{' {
                        LookupParserState::ExpectKeyOrEnd
                    } else {
                        LookupParserState::ExpectRootBrace
                    }
                }
                LookupParserState::ExpectKeyOrEnd => {
                    if ch.is_whitespace() || ch == ',' {
                        LookupParserState::ExpectKeyOrEnd
                    } else if ch == '"' {
                        LookupParserState::ReadingKey(JsonStringDecoder::new())
                    } else if ch == '}' {
                        self.flush_meta_if_ready(true, &mut events);
                        LookupParserState::Done
                    } else {
                        LookupParserState::ExpectKeyOrEnd
                    }
                }
                LookupParserState::ReadingKey(mut dec) => {
                    if dec.feed(ch) {
                        LookupParserState::ExpectColon(dec.out)
                    } else {
                        LookupParserState::ReadingKey(dec)
                    }
                }
                LookupParserState::ExpectColon(key) => {
                    if ch.is_whitespace() {
                        LookupParserState::ExpectColon(key)
                    } else if ch == ':' {
                        match key.as_str() {
                            "kind" => LookupParserState::ExpectMetaQuote(MetaField::Kind),
                            "headword" => LookupParserState::ExpectMetaQuote(MetaField::Headword),
                            "ipa" => LookupParserState::ExpectMetaQuote(MetaField::Ipa),
                            "pos" => LookupParserState::ExpectMetaQuote(MetaField::Pos),
                            "meaning" => {
                                self.flush_meta_if_ready(true, &mut events);
                                LookupParserState::ExpectTextQuote(LookupTextField::Meaning)
                            }
                            "note" => {
                                self.flush_meta_if_ready(true, &mut events);
                                LookupParserState::ExpectTextQuote(LookupTextField::Note)
                            }
                            "glosses" => {
                                self.flush_meta_if_ready(true, &mut events);
                                LookupParserState::ExpectGlossesArray
                            }
                            _ => LookupParserState::SkipValue(SkipValueState::Start),
                        }
                    } else {
                        LookupParserState::SkipValue(SkipValueState::Start)
                    }
                }
                LookupParserState::ExpectMetaQuote(field) => {
                    if ch.is_whitespace() {
                        LookupParserState::ExpectMetaQuote(field)
                    } else if ch == '"' {
                        LookupParserState::ReadingMeta(field, JsonStringDecoder::new())
                    } else {
                        consume = false;
                        LookupParserState::SkipValue(SkipValueState::Start)
                    }
                }
                LookupParserState::ReadingMeta(field, mut dec) => {
                    if dec.feed(ch) {
                        match field {
                            MetaField::Kind => {
                                self.kind = match dec.out.as_str() {
                                    "word" => Some(LookupKind::Word),
                                    "phrase" => Some(LookupKind::Phrase),
                                    "sentence" => Some(LookupKind::Sentence),
                                    _ => None,
                                };
                            }
                            MetaField::Headword => self.headword = Some(dec.out),
                            MetaField::Ipa => self.ipa = Some(dec.out),
                            MetaField::Pos => self.pos = Some(dec.out),
                        }
                        self.flush_meta_if_ready(false, &mut events);
                        LookupParserState::ExpectKeyOrEnd
                    } else {
                        LookupParserState::ReadingMeta(field, dec)
                    }
                }
                LookupParserState::ExpectTextQuote(field) => {
                    if ch.is_whitespace() {
                        LookupParserState::ExpectTextQuote(field)
                    } else if ch == '"' {
                        match field {
                            LookupTextField::Meaning => self.emitted_meaning_bytes = 0,
                            LookupTextField::Note => self.emitted_note_bytes = 0,
                        }
                        LookupParserState::ReadingText(field, JsonStringDecoder::new())
                    } else {
                        consume = false;
                        LookupParserState::SkipValue(SkipValueState::Start)
                    }
                }
                LookupParserState::ReadingText(field, mut dec) => {
                    let closed = dec.feed(ch);
                    self.emit_text_delta(field, &dec.out, &mut events);
                    if closed {
                        LookupParserState::ExpectKeyOrEnd
                    } else {
                        LookupParserState::ReadingText(field, dec)
                    }
                }
                LookupParserState::ExpectGlossesArray => {
                    if ch.is_whitespace() {
                        LookupParserState::ExpectGlossesArray
                    } else if ch == '[' {
                        LookupParserState::InGlossesExpectItemOrEnd
                    } else {
                        consume = false;
                        LookupParserState::SkipValue(SkipValueState::Start)
                    }
                }
                LookupParserState::InGlossesExpectItemOrEnd => {
                    if ch.is_whitespace() || ch == ',' {
                        LookupParserState::InGlossesExpectItemOrEnd
                    } else if ch == ']' {
                        LookupParserState::ExpectKeyOrEnd
                    } else if ch == '{' {
                        LookupParserState::InGlossObject {
                            buf: "{".to_string(),
                            depth: 1,
                            in_string: false,
                            escaped: false,
                        }
                    } else {
                        LookupParserState::InGlossesExpectItemOrEnd
                    }
                }
                LookupParserState::InGlossObject {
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
                                    if self.kind == Some(LookupKind::Sentence)
                                        && self.emitted_glosses < MAX_LOOKUP_GLOSSES
                                    {
                                        if let Ok(gloss) = serde_json::from_str::<LookupGloss>(&buf)
                                        {
                                            if !gloss.en.trim().is_empty()
                                                && !gloss.zh.trim().is_empty()
                                            {
                                                self.emitted_glosses += 1;
                                                events.push(LookupStreamEvent::Gloss(gloss));
                                            }
                                        }
                                    }
                                    self.scan_pos += ch_len;
                                    self.state = LookupParserState::InGlossesExpectItemOrEnd;
                                    continue;
                                }
                            }
                            _ => {}
                        }
                    }
                    LookupParserState::InGlossObject {
                        buf,
                        depth,
                        in_string,
                        escaped,
                    }
                }
                LookupParserState::SkipValue(skip) => match skip {
                    SkipValueState::Start => {
                        if ch.is_whitespace() {
                            LookupParserState::SkipValue(SkipValueState::Start)
                        } else if ch == '"' {
                            LookupParserState::SkipValue(SkipValueState::InString {
                                escaped: false,
                            })
                        } else if ch == '{' || ch == '[' {
                            LookupParserState::SkipValue(SkipValueState::Composite {
                                depth: 1,
                                in_string: false,
                                escaped: false,
                            })
                        } else {
                            LookupParserState::SkipValue(SkipValueState::Primitive)
                        }
                    }
                    SkipValueState::InString { escaped } => {
                        if escaped {
                            LookupParserState::SkipValue(SkipValueState::InString {
                                escaped: false,
                            })
                        } else if ch == '\\' {
                            LookupParserState::SkipValue(SkipValueState::InString { escaped: true })
                        } else if ch == '"' {
                            LookupParserState::ExpectKeyOrEnd
                        } else {
                            LookupParserState::SkipValue(SkipValueState::InString {
                                escaped: false,
                            })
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
                                        self.state = LookupParserState::ExpectKeyOrEnd;
                                        continue;
                                    }
                                }
                                _ => {}
                            }
                        }
                        LookupParserState::SkipValue(SkipValueState::Composite {
                            depth,
                            in_string,
                            escaped,
                        })
                    }
                    SkipValueState::Primitive => {
                        if ch == ',' || ch == '}' {
                            consume = false;
                            LookupParserState::ExpectKeyOrEnd
                        } else {
                            LookupParserState::SkipValue(SkipValueState::Primitive)
                        }
                    }
                },
                LookupParserState::Done => LookupParserState::Done,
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
        if rest.len() < 3 && rest.chars().all(|c| c == '`') {
            return false;
        }
        self.scan_pos = trimmed_offset;
        self.fence_resolved = true;
        true
    }

    fn flush_meta_if_ready(&mut self, force: bool, events: &mut Vec<LookupStreamEvent>) {
        if self.emitted_meta {
            return;
        }
        let Some(kind) = self.kind else {
            return;
        };
        let all_meta_present =
            self.headword.is_some() && self.ipa.is_some() && self.pos.is_some();
        if !force && !all_meta_present {
            return;
        }

        let (headword, ipa, pos) = sanitize_lookup_meta(
            kind,
            self.headword.as_deref().unwrap_or(""),
            self.ipa.as_deref().unwrap_or(""),
            self.pos.as_deref().unwrap_or(""),
            self.allow_ipa,
        );
        self.emitted_meta = true;
        events.push(LookupStreamEvent::Meta {
            kind,
            headword,
            ipa,
            pos,
        });
    }

    fn emit_text_delta(
        &mut self,
        field: LookupTextField,
        decoded: &str,
        events: &mut Vec<LookupStreamEvent>,
    ) {
        if field == LookupTextField::Note && self.kind == Some(LookupKind::Sentence) {
            self.emitted_note_bytes = decoded.len();
            return;
        }
        let emitted = match field {
            LookupTextField::Meaning => &mut self.emitted_meaning_bytes,
            LookupTextField::Note => &mut self.emitted_note_bytes,
        };
        if decoded.len() > *emitted {
            let delta = decoded[*emitted..].to_string();
            *emitted = decoded.len();
            if !delta.is_empty() {
                events.push(LookupStreamEvent::TextDelta { field, delta });
            }
        }
    }

    pub fn finish(&self) -> Result<ParsedLookupResponse, FinalParseError> {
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

        let mut parsed: ParsedLookupResponse = serde_json::from_str(body)
            .map_err(|err| FinalParseError::MalformedJson(err.to_string()))?;

        let (headword, ipa, pos) = sanitize_lookup_meta(
            parsed.kind,
            &parsed.headword,
            &parsed.ipa,
            &parsed.pos,
            self.allow_ipa,
        );
        parsed.headword = headword;
        parsed.ipa = ipa;
        parsed.pos = pos;
        parsed.meaning = parsed.meaning.trim().to_string();
        parsed.note = if parsed.kind == LookupKind::Sentence {
            String::new()
        } else {
            parsed.note.trim().to_string()
        };
        parsed.glosses = if parsed.kind == LookupKind::Sentence {
            parsed
                .glosses
                .into_iter()
                .filter(|g| !g.en.trim().is_empty() && !g.zh.trim().is_empty())
                .take(MAX_LOOKUP_GLOSSES)
                .collect()
        } else {
            Vec::new()
        };

        Ok(parsed)
    }
}

fn sanitize_lookup_meta(
    kind: LookupKind,
    headword: &str,
    ipa: &str,
    pos: &str,
    allow_ipa: bool,
) -> (String, String, String) {
    if kind != LookupKind::Word {
        return (String::new(), String::new(), String::new());
    }
    let clean_headword = headword.trim().to_string();
    let clean_ipa = if allow_ipa {
        ipa.trim().to_string()
    } else {
        String::new()
    };
    let clean_pos = pos.trim().to_string();
    (clean_headword, clean_ipa, clean_pos)
}

pub struct LookupInput<'a> {
    pub request_id: u64,
    pub selection: &'a str,
    pub context_before: &'a str,
    pub context_after: &'a str,
    pub bypass_cache: bool,
}

impl CoachEngine {
    /// Runs Selection Lookup for `input`, streaming typed `lookup.*` frames onto `event_tx`.
    /// Leaves a clean seam for Ticket #22 in-memory LRU caching.
    pub async fn lookup_selection(
        &self,
        input: LookupInput<'_>,
        event_tx: mpsc::Sender<ServerFrame>,
        cancel: CancellationToken,
    ) {
        let request_id = input.request_id;
        let selection = input.selection;
        let context_before = input.context_before;
        let context_after = input.context_after;
        let bypass_cache = input.bypass_cache;
        let Some(provider) = self.provider.as_ref() else {
            let err = self.unconfigured_error.clone().unwrap_or_else(|| {
                ProviderError::setup_required(
                    "No Coach Backend configured",
                    "Configure an OpenAI-compatible backend in config.toml.",
                )
            });
            let _ = event_tx.send(lookup_error_frame(request_id, err)).await;
            return;
        };

        if bypass_cache {
            provider.reset_circuit_breaker();
        }

        let trimmed = selection.trim();
        if trimmed.is_empty() {
            let _ = event_tx
                .send(lookup_error_frame(
                    request_id,
                    ProviderError::transient("Empty selection", "", false),
                ))
                .await;
            return;
        }

        let started = Instant::now();
        let cache_key = LookupCacheKey::new(
            provider.backend_name(),
            provider.model_name(),
            PROMPT_VERSION,
            trimmed,
            context_before,
            context_after,
        );

        if !bypass_cache {
            if let Some(cached_parsed) = self.caches.get_lookup(&cache_key) {
                let elapsed = started.elapsed().as_millis() as u64;
                let _ = event_tx
                    .send(ServerFrame::LookupMeta {
                        request_id,
                        kind: cached_parsed.kind,
                        headword: cached_parsed.headword.clone(),
                        ipa: cached_parsed.ipa.clone(),
                        pos: cached_parsed.pos.clone(),
                    })
                    .await;
                let _ = event_tx
                    .send(ServerFrame::LookupDone {
                        request_id,
                        kind: cached_parsed.kind,
                        headword: cached_parsed.headword,
                        ipa: cached_parsed.ipa,
                        pos: cached_parsed.pos,
                        meaning: cached_parsed.meaning,
                        note: cached_parsed.note,
                        glosses: cached_parsed.glosses,
                        cached: true,
                        timing_ms: TimingMs {
                            ttft: elapsed,
                            total: elapsed,
                        },
                    })
                    .await;
                return;
            }
        }

        let identifier_split = split_identifier(trimmed);
        let allow_ipa = identifier_split.is_none() && is_pure_single_english_word(trimmed);
        let user_prompt = build_selection_lookup_user_message(
            trimmed,
            context_before,
            context_after,
            identifier_split.as_deref(),
        );
        let max_tokens = estimate_selection_lookup_max_tokens(trimmed);
        let mut retry_budget = RetryBudget::new(provider.timeouts().total_ms);
        let mut emitted_any_stream_frame = false;

        let last_error: Option<ProviderError> = loop {
            if cancel.is_cancelled() {
                return;
            }

            let req = CompletionRequest {
                task: CoachTask::SelectionLookup,
                system_prompt: SYSTEM_PROMPT_V1.to_string(),
                user_prompt: user_prompt.clone(),
                temperature: SELECTION_LOOKUP_TEMPERATURE,
                max_tokens,
                json_schema_name: "selection_lookup_v1",
                json_schema: selection_lookup_schema(),
                total_deadline: Some(retry_budget.total_deadline()),
            };

            let (chunk_tx, mut chunk_rx) = mpsc::channel::<String>(64);
            let provider_ref = Arc::clone(provider);
            let provider_cancel = cancel.child_token();
            let provider_task = tokio::spawn(async move {
                provider_ref
                    .stream_completion(req, chunk_tx, provider_cancel)
                    .await
            });

            let mut parser = IncrementalLookupParser::new(allow_ipa);
            let suppress_stream_events = emitted_any_stream_frame;
            let mut ttft_ms: Option<u64> = None;
            let mut attempt_saw_first_token = false;

            while let Some(chunk) = chunk_rx.recv().await {
                if cancel.is_cancelled() {
                    provider_task.abort();
                    return;
                }
                if !chunk.trim().is_empty() {
                    attempt_saw_first_token = true;
                    if ttft_ms.is_none() {
                        ttft_ms = Some(started.elapsed().as_millis() as u64);
                    }
                }
                let events = parser.push_chunk(&chunk);
                if suppress_stream_events {
                    continue;
                }
                for ev in events {
                    if cancel.is_cancelled() {
                        provider_task.abort();
                        return;
                    }
                    let frame = match ev {
                        LookupStreamEvent::Meta {
                            kind,
                            headword,
                            ipa,
                            pos,
                        } => ServerFrame::LookupMeta {
                            request_id,
                            kind,
                            headword,
                            ipa,
                            pos,
                        },
                        LookupStreamEvent::TextDelta { field, delta } => {
                            ServerFrame::LookupTextDelta {
                                request_id,
                                field,
                                delta,
                            }
                        }
                        LookupStreamEvent::Gloss(gloss) => ServerFrame::LookupGloss {
                            request_id,
                            en: gloss.en,
                            zh: gloss.zh,
                        },
                    };
                    emitted_any_stream_frame = true;
                    if event_tx.send(frame).await.is_err() {
                        provider_task.abort();
                        return;
                    }
                }
            }

            let stream_result = match provider_task.await {
                Ok(res) => res,
                Err(join_err) => Err(ProviderError::transient(
                    format!("Coach Backend task failed: {join_err}"),
                    "Retry selection.",
                    false,
                )),
            };

            if cancel.is_cancelled() {
                return;
            }

            if let Err(err) = stream_result {
                if err.cancelled {
                    return;
                }
                if retry_budget.can_retry()
                    && should_auto_retry_provider_error(&err, attempt_saw_first_token)
                {
                    if let Some(backoff) = retry_budget.next_transient_backoff() {
                        retry_budget.consume_retry();
                        if !sleep_backoff_cancellable(backoff, &cancel).await {
                            return;
                        }
                        continue;
                    }
                }
                break Some(err);
            }

            match parser.finish() {
                Ok(parsed) => {
                    self.caches.put_lookup(cache_key.clone(), parsed.clone());
                    let total_ms = started.elapsed().as_millis() as u64;
                    let ttft = ttft_ms.unwrap_or(total_ms);
                    let _ = event_tx
                        .send(ServerFrame::LookupDone {
                            request_id,
                            kind: parsed.kind,
                            headword: parsed.headword,
                            ipa: parsed.ipa,
                            pos: parsed.pos,
                            meaning: parsed.meaning,
                            note: parsed.note,
                            glosses: parsed.glosses,
                            cached: false,
                            timing_ms: TimingMs {
                                ttft,
                                total: total_ms,
                            },
                        })
                        .await;
                    return;
                }
                Err(FinalParseError::BlankWhitespace) => {
                    if provider.supports_blank_json_retry() && retry_budget.consume_retry() {
                        continue;
                    }
                    break Some(ProviderError::transient(
                        "Coach Backend returned blank whitespace instead of JSON",
                        "Retry selection.",
                        true,
                    ));
                }
                Err(FinalParseError::MalformedJson(detail)) => {
                    if provider.supports_blank_json_retry() && retry_budget.consume_retry() {
                        continue;
                    }
                    break Some(ProviderError::transient(
                        format!("Coach Backend returned invalid JSON: {detail}"),
                        "Retry selection.",
                        true,
                    ));
                }
            }
        };

        if !cancel.is_cancelled() {
            if let Some(err) = last_error {
                let _ = event_tx.send(lookup_error_frame(request_id, err)).await;
            }
        }
    }
}

fn lookup_error_frame(request_id: u64, err: ProviderError) -> ServerFrame {
    ServerFrame::RequestError {
        lane: RequestLane::Lookup,
        request_id,
        error_class: err.class,
        message: err.message,
        hint: err.hint,
        retryable: err.retryable,
        cooldown_ms: err.cooldown_ms,
    }
}
