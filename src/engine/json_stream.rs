/// Shared incremental streaming JSON helpers used by both Prompt Coaching (`parser.rs`)
/// and Selection Lookup (`lookup.rs`):
/// - `FinalParseError`: unified final validation error type
/// - `JsonStringDecoder`: incremental JSON string unescaper with UTF-16 surrogate pair support
/// - `SkipValueState`: incremental arbitrary JSON value skipper
/// - `JsonObjectAccumulator`: incremental `{...}` object capture for array items
/// - `resolve_leading_fence` / `strip_markdown_fences`: optional Markdown code-fence stripping

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinalParseError {
    BlankWhitespace,
    MalformedJson(String),
}

#[derive(Debug, Clone)]
enum StringDecodeState {
    Normal,
    Escape,
    UnicodeHex { buf: [u8; 4], len: usize },
}

#[derive(Debug, Clone)]
pub struct JsonStringDecoder {
    state: StringDecodeState,
    pending_high_surrogate: Option<u16>,
    out: String,
}

impl Default for JsonStringDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonStringDecoder {
    pub fn new() -> Self {
        Self {
            state: StringDecodeState::Normal,
            pending_high_surrogate: None,
            out: String::new(),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.out
    }

    pub fn into_string(self) -> String {
        self.out
    }

    /// Feeds one character from inside a JSON string (after the opening `"`).
    /// Returns `true` when the closing `"` is consumed.
    pub fn feed(&mut self, ch: char) -> bool {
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
pub enum SkipValueState {
    Start,
    InString { escaped: bool },
    Composite {
        depth: usize,
        in_string: bool,
        escaped: bool,
    },
    Primitive,
}

#[derive(Debug, Clone)]
pub enum SkipStep {
    Continue(SkipValueState),
    Done { consume: bool },
}

impl SkipValueState {
    pub fn step(self, ch: char) -> SkipStep {
        match self {
            SkipValueState::Start => {
                if ch.is_whitespace() {
                    SkipStep::Continue(SkipValueState::Start)
                } else if ch == '"' {
                    SkipStep::Continue(SkipValueState::InString { escaped: false })
                } else if ch == '{' || ch == '[' {
                    SkipStep::Continue(SkipValueState::Composite {
                        depth: 1,
                        in_string: false,
                        escaped: false,
                    })
                } else {
                    SkipStep::Continue(SkipValueState::Primitive)
                }
            }
            SkipValueState::InString { escaped } => {
                if escaped {
                    SkipStep::Continue(SkipValueState::InString { escaped: false })
                } else if ch == '\\' {
                    SkipStep::Continue(SkipValueState::InString { escaped: true })
                } else if ch == '"' {
                    SkipStep::Done { consume: true }
                } else {
                    SkipStep::Continue(SkipValueState::InString { escaped: false })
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
                                return SkipStep::Done { consume: true };
                            }
                        }
                        _ => {}
                    }
                }
                SkipStep::Continue(SkipValueState::Composite {
                    depth,
                    in_string,
                    escaped,
                })
            }
            SkipValueState::Primitive => {
                if ch == ',' || ch == '}' {
                    SkipStep::Done { consume: false }
                } else {
                    SkipStep::Continue(SkipValueState::Primitive)
                }
            }
        }
    }
}

/// Accumulates characters of a nested JSON object starting right after its opening `{`.
#[derive(Debug, Clone)]
pub struct JsonObjectAccumulator {
    buf: String,
    depth: usize,
    in_string: bool,
    escaped: bool,
}

impl Default for JsonObjectAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonObjectAccumulator {
    pub fn new() -> Self {
        Self {
            buf: "{".to_string(),
            depth: 1,
            in_string: false,
            escaped: false,
        }
    }

    /// Feeds one character. Returns `Some(json_object_str)` when the matching closing `}` arrives.
    pub fn feed(&mut self, ch: char) -> Option<String> {
        self.buf.push(ch);
        if self.in_string {
            if self.escaped {
                self.escaped = false;
            } else if ch == '\\' {
                self.escaped = true;
            } else if ch == '"' {
                self.in_string = false;
            }
            return None;
        }
        match ch {
            '"' => self.in_string = true,
            '{' => self.depth += 1,
            '}' => {
                self.depth -= 1;
                if self.depth == 0 {
                    return Some(std::mem::take(&mut self.buf));
                }
            }
            _ => {}
        }
        None
    }
}

/// Advances `scan_pos` past leading whitespace and an optional opening Markdown code fence
/// (` ```json\n `). Returns `false` if more input is needed before knowing whether a fence exists.
pub fn resolve_leading_fence(raw: &str, fence_resolved: &mut bool, scan_pos: &mut usize) -> bool {
    if *fence_resolved {
        return true;
    }
    let trimmed_offset = raw
        .find(|c: char| !c.is_whitespace())
        .unwrap_or(raw.len());
    let rest = &raw[trimmed_offset..];
    if rest.is_empty() {
        return false;
    }
    if rest.starts_with("```") {
        if let Some(nl) = rest.find('\n') {
            *scan_pos = trimmed_offset + nl + 1;
            *fence_resolved = true;
            return true;
        }
        return false;
    }
    // Still possibly receiving opening backticks (` or ``)
    if rest.len() < 3 && rest.chars().all(|c| c == '`') {
        return false;
    }
    *scan_pos = trimmed_offset;
    *fence_resolved = true;
    true
}

/// Strips optional leading/trailing Markdown code fences before final `serde` JSON validation.
pub fn strip_markdown_fences(raw: &str) -> Result<&str, FinalParseError> {
    let trimmed = raw.trim();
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

    Ok(body)
}
