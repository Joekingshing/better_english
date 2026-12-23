use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewriteSegment {
    pub text: String,
    pub changed: bool,
}

fn contains_cjk(s: &str) -> bool {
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

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '\'' | '-')
}

fn tokenize_for_diff(input: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Keep Tier-2 preview pills `[code · N lines]` / `[trace · N lines]` atomic.
        if bytes[i] == b'[' {
            let rest = &input[i..];
            if (rest.starts_with("[code · ") || rest.starts_with("[trace · "))
                && rest.contains(']')
            {
                if let Some(end_rel) = rest.find(']') {
                    let candidate = &rest[..=end_rel];
                    if candidate.ends_with(" lines]") || candidate.ends_with(" line]") {
                        tokens.push(candidate);
                        i += end_rel + 1;
                        continue;
                    }
                }
            }
        }

        let ch = input[i..].chars().next().expect("valid utf-8");
        let start = i;
        if ch.is_whitespace() {
            while i < bytes.len() {
                let next = input[i..].chars().next().unwrap();
                if next.is_whitespace() {
                    i += next.len_utf8();
                } else {
                    break;
                }
            }
        } else if is_word_char(ch) {
            while i < bytes.len() {
                let next = input[i..].chars().next().unwrap();
                if is_word_char(next) {
                    i += next.len_utf8();
                } else {
                    break;
                }
            }
        } else {
            while i < bytes.len() {
                let next = input[i..].chars().next().unwrap();
                if !next.is_whitespace() && !is_word_char(next) && next != '[' {
                    i += next.len_utf8();
                } else {
                    if i == start {
                        i += next.len_utf8();
                    }
                    break;
                }
            }
        }
        tokens.push(&input[start..i]);
    }

    tokens
}

/// Computes deterministic Rust word-level `rewrite_segments` for pure-English rewrites.
/// Drafts containing CJK return a single unchanged segment so UI renders clean prose
/// alongside `中文 → English` chips.
pub fn compute_rewrite_segments(original_draft: &str, preview_rewrite: &str) -> Vec<RewriteSegment> {
    if preview_rewrite.is_empty() {
        return Vec::new();
    }
    if contains_cjk(original_draft) {
        return vec![RewriteSegment {
            text: preview_rewrite.to_string(),
            changed: false,
        }];
    }

    let a = tokenize_for_diff(original_draft);
    let b = tokenize_for_diff(preview_rewrite);
    let n = a.len();
    let m = b.len();

    if n * m > 40_000 {
        return vec![RewriteSegment {
            text: preview_rewrite.to_string(),
            changed: false,
        }];
    }

    let a_lower: Vec<String> = a.iter().map(|s| s.to_lowercase()).collect();
    let b_lower: Vec<String> = b.iter().map(|s| s.to_lowercase()).collect();

    let stride = m + 1;
    let mut dp = vec![0u32; (n + 1) * stride];

    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * stride + j] = if a_lower[i] == b_lower[j] {
                dp[(i + 1) * stride + (j + 1)] + 1
            } else {
                dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
            };
        }
    }

    let mut raw_segments: Vec<RewriteSegment> = Vec::with_capacity(m);
    let mut i = 0;
    let mut j = 0;
    while j < m {
        if i < n && a_lower[i] == b_lower[j] {
            raw_segments.push(RewriteSegment {
                text: b[j].to_string(),
                changed: false,
            });
            i += 1;
            j += 1;
        } else if i < n && dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
            i += 1;
        } else {
            let is_space = b[j].chars().all(char::is_whitespace);
            raw_segments.push(RewriteSegment {
                text: b[j].to_string(),
                changed: !is_space,
            });
            j += 1;
        }
    }

    // Coalesce whitespace tokens sitting strictly between two changed tokens so
    // multi-word insertions render as one contiguous changed span.
    for idx in 1..raw_segments.len().saturating_sub(1) {
        if !raw_segments[idx].changed
            && raw_segments[idx].text.chars().all(char::is_whitespace)
            && raw_segments[idx - 1].changed
            && raw_segments[idx + 1].changed
        {
            raw_segments[idx].changed = true;
        }
    }

    // Merge adjacent segments with the same `changed` flag.
    let mut merged: Vec<RewriteSegment> = Vec::with_capacity(raw_segments.len());
    for seg in raw_segments {
        if let Some(last) = merged.last_mut() {
            if last.changed == seg.changed {
                last.text.push_str(&seg.text);
                continue;
            }
        }
        merged.push(seg);
    }

    merged
}
