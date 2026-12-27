use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::protocol::SymbolCandidate;

/// Process exit codes aligned with the `tea-*` CLI family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum ExitStatus {
    Success = 0,
    Usage = 1,
    CheckOrBackend = 2,
    DaemonOrTimeout = 3,
    Refused = 4,
    NotFound = 5,
    Cancelled = 130,
}

impl ExitStatus {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn from_u8(code: u8) -> Self {
        match code {
            0 => Self::Success,
            1 => Self::Usage,
            2 => Self::CheckOrBackend,
            3 => Self::DaemonOrTimeout,
            4 => Self::Refused,
            5 => Self::NotFound,
            130 => Self::Cancelled,
            _ => Self::CheckOrBackend,
        }
    }
}

#[derive(Debug, Error)]
#[error("{message}")]
pub struct AppError {
    pub exit: ExitStatus,
    pub category: String,
    pub message: String,
    pub retryable: bool,
    pub hint: Option<String>,
    pub candidates: Option<Vec<SymbolCandidate>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonErrorEnvelope {
    pub error: JsonErrorBody,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonErrorBody {
    pub code: u8,
    pub category: String,
    pub message: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<SymbolCandidate>>,
}

impl AppError {
    pub fn usage(message: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            exit: ExitStatus::Usage,
            category: "usage".into(),
            message: message.into(),
            retryable: false,
            hint,
            candidates: None,
        }
    }

    pub fn ambiguous(
        message: impl Into<String>,
        candidates: Vec<SymbolCandidate>,
        hint: Option<String>,
    ) -> Self {
        Self {
            exit: ExitStatus::Usage,
            category: "ambiguous_symbol".into(),
            message: message.into(),
            retryable: false,
            hint,
            candidates: Some(candidates),
        }
    }

    pub fn backend(message: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            exit: ExitStatus::CheckOrBackend,
            category: "backend".into(),
            message: message.into(),
            retryable: false,
            hint,
            candidates: None,
        }
    }

    pub fn daemon(
        category: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
        hint: Option<String>,
    ) -> Self {
        Self {
            exit: ExitStatus::DaemonOrTimeout,
            category: category.into(),
            message: message.into(),
            retryable,
            hint,
            candidates: None,
        }
    }

    pub fn refused(message: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            exit: ExitStatus::Refused,
            category: "refused".into(),
            message: message.into(),
            retryable: false,
            hint,
            candidates: None,
        }
    }

    pub fn not_found(message: impl Into<String>, hint: Option<String>) -> Self {
        Self {
            exit: ExitStatus::NotFound,
            category: "not_found".into(),
            message: message.into(),
            retryable: false,
            hint,
            candidates: None,
        }
    }

    pub fn to_json_envelope(&self) -> JsonErrorEnvelope {
        JsonErrorEnvelope {
            error: JsonErrorBody {
                code: self.exit.as_u8(),
                category: self.category.clone(),
                message: self.message.clone(),
                retryable: self.retryable,
                hint: self.hint.clone(),
                candidates: self.candidates.clone(),
            },
        }
    }

    pub fn from_json_body(body: JsonErrorBody) -> Self {
        Self {
            exit: ExitStatus::from_u8(body.code),
            category: body.category,
            message: body.message,
            retryable: body.retryable,
            hint: body.hint,
            candidates: body.candidates,
        }
    }
}

/// Strip ANSI escapes, C0/C1 controls, and BiDi overrides from untrusted terminal strings,
/// collapsing internal whitespace to single spaces.
pub fn sanitize_inline(text: &str) -> String {
    sanitize_line_preserve_indent(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Strip ANSI escapes, C0/C1 controls, and BiDi overrides while preserving indentation/spacing
/// (used for bounded source snippets, daemon log tails, and multi-field CLI errors).
pub fn sanitize_line_preserve_indent(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{001b}' {
            skip_escape_sequence(&mut chars);
            continue;
        }
        if is_bidi_control(ch) {
            continue;
        }
        if ch == '\t' {
            out.push_str("    ");
        } else if ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

fn skip_escape_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek().copied() {
        Some('[') => {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
        Some(']') => {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '\u{0007}' {
                    break;
                }
                if c == '\u{001b}' && chars.peek() == Some(&'\\') {
                    chars.next();
                    break;
                }
            }
        }
        Some(_) => {
            chars.next();
        }
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_ansi_and_bidi_controls() {
        let raw = "\x1b[31mError\x1b[0m:\x1b]0;evil\x07 \u{202e}line\nnext";
        assert_eq!(sanitize_inline(raw), "Error: line next");
    }
}
