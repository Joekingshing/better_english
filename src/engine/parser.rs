pub use crate::engine::json_stream::FinalParseError;

use crate::engine::json_stream::{
    resolve_leading_fence, strip_markdown_fences, JsonObjectAccumulator, JsonStringDecoder,
    SkipStep, SkipValueState,
};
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

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParsedCoachResponse {
    pub status: CoachStatus,
    pub rewrite: String,
    pub chips: Vec<CoachChip>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
enum ArrayKind {
    Chips,
    Notes,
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
    InChipsObject(JsonObjectAccumulator),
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

        if !resolve_leading_fence(&self.raw, &mut self.fence_resolved, &mut self.scan_pos) {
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
                        ParserState::ExpectColon(dec.into_string())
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
                            match dec.as_str() {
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
                    self.emit_rewrite_delta(dec.as_str(), closed, &mut events);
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
                        ParserState::InChipsObject(JsonObjectAccumulator::new())
                    } else {
                        ParserState::InChipsExpectItemOrEnd
                    }
                }
                ParserState::InChipsObject(mut acc) => {
                    if let Some(buf) = acc.feed(ch) {
                        if let Ok(chip) = serde_json::from_str::<CoachChip>(&buf) {
                            events.push(CoachStreamEvent::Chip(chip));
                        }
                        ParserState::InChipsExpectItemOrEnd
                    } else {
                        ParserState::InChipsObject(acc)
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
                        let note = dec.into_string();
                        if !note.trim().is_empty() {
                            events.push(CoachStreamEvent::Note(note));
                        }
                        ParserState::InNotesExpectItemOrEnd
                    } else {
                        ParserState::InNotesString(dec)
                    }
                }
                ParserState::SkipValue(skip) => match skip.step(ch) {
                    SkipStep::Continue(next) => ParserState::SkipValue(next),
                    SkipStep::Done {
                        consume: should_consume,
                    } => {
                        consume = should_consume;
                        ParserState::ExpectKeyOrEnd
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
        let body = strip_markdown_fences(&self.raw)?;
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
