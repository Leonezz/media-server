use serde::{Deserialize, Serialize};

use crate::{
    errors::{AnalyzerError, AnalyzerResult},
    model::{AnalysisSession, FrameKind, MediaFrame, TrackKind},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum FilterMode {
    /// Hide non-matching entries in Zone 2 (great for locating rare anomalies).
    Filter,
    /// Keep global timeline & list structure visible while dimming non-matching entries.
    #[default]
    Highlight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct QuickFilter {
    pub only_keyframes: bool,
    pub only_errors: bool,
    pub only_video: bool,
    pub only_audio: bool,
}

impl QuickFilter {
    #[inline]
    pub const fn is_empty(self) -> bool {
        !self.only_keyframes && !self.only_errors && !self.only_video && !self.only_audio
    }

    pub fn matches(&self, frame: &MediaFrame, session: &AnalysisSession) -> bool {
        if self.only_keyframes && frame.kind != FrameKind::VideoKey {
            return false;
        }
        if self.only_errors && !frame.is_corrupted && session.issues_for_frame(frame.id).is_empty()
        {
            return false;
        }
        let kind = session
            .track(frame.track_id)
            .map(|t| t.kind)
            .unwrap_or(TrackKind::Video);
        if self.only_video && kind != TrackKind::Video {
            return false;
        }
        if self.only_audio && kind != TrackKind::Audio {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum FilterExpr {
    And(Box<FilterExpr>, Box<FilterExpr>),
    Or(Box<FilterExpr>, Box<FilterExpr>),
    Not(Box<FilterExpr>),
    Cmp {
        field: String,
        op: CmpOp,
        value: FilterValue,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FilterValue {
    Int(i64),
    Bool(bool),
    Str(String),
}

impl FilterExpr {
    pub fn parse(input: &str) -> AnalyzerResult<Option<Self>> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let tokens = tokenize(trimmed)?;
        let mut parser = Parser {
            tokens: &tokens,
            pos: 0,
        };
        let expr = parser.parse_or()?;
        if parser.pos < parser.tokens.len() {
            return Err(AnalyzerError::FilterSyntax(format!(
                "unexpected trailing token `{:?}`",
                parser.tokens[parser.pos]
            )));
        }
        Ok(Some(expr))
    }

    pub fn matches(&self, frame: &MediaFrame, session: &AnalysisSession) -> bool {
        match self {
            Self::And(a, b) => a.matches(frame, session) && b.matches(frame, session),
            Self::Or(a, b) => a.matches(frame, session) || b.matches(frame, session),
            Self::Not(inner) => !inner.matches(frame, session),
            Self::Cmp { field, op, value } => eval_cmp(field, *op, value, frame, session),
        }
    }
}

fn eval_cmp(
    field: &str,
    op: CmpOp,
    rhs: &FilterValue,
    frame: &MediaFrame,
    session: &AnalysisSession,
) -> bool {
    let lhs = match field {
        "frame.type" => FilterValue::Str(frame.kind.filter_name().to_owned()),
        "frame.codec" => FilterValue::Str(frame.codec.short_name().to_ascii_lowercase()),
        "frame.pts" => FilterValue::Int(frame.pts_ms),
        "frame.dts" => FilterValue::Int(frame.dts_ms),
        "frame.cts" => FilterValue::Int(frame.cts_ms),
        "frame.size" => FilterValue::Int(frame.byte_range.len() as i64),
        "frame.gop" => FilterValue::Int(frame.gop_index as i64),
        "frame.corrupted" => FilterValue::Bool(frame.is_corrupted),
        "frame.propagated" => FilterValue::Bool(frame.is_error_propagated),
        "frame.has_issue" => {
            FilterValue::Bool(frame.is_corrupted || !session.issues_for_frame(frame.id).is_empty())
        }
        "track.kind" => {
            let k = session
                .track(frame.track_id)
                .map(|t| match t.kind {
                    TrackKind::Video => "video",
                    TrackKind::Audio => "audio",
                    TrackKind::Script => "script",
                    TrackKind::Signaling => "signaling",
                })
                .unwrap_or("unknown");
            FilterValue::Str(k.to_owned())
        }
        _ => return false,
    };

    match (lhs, rhs) {
        (FilterValue::Int(l), FilterValue::Int(r)) => match op {
            CmpOp::Eq => l == *r,
            CmpOp::Ne => l != *r,
            CmpOp::Gt => l > *r,
            CmpOp::Ge => l >= *r,
            CmpOp::Lt => l < *r,
            CmpOp::Le => l <= *r,
        },
        (FilterValue::Bool(l), FilterValue::Bool(r)) => match op {
            CmpOp::Eq => l == *r,
            CmpOp::Ne => l != *r,
            _ => false,
        },
        (FilterValue::Str(l), FilterValue::Str(r)) => {
            let l_lc = l.to_ascii_lowercase();
            let r_lc = r.to_ascii_lowercase();
            match op {
                CmpOp::Eq => l_lc == r_lc,
                CmpOp::Ne => l_lc != r_lc,
                _ => false,
            }
        }
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Ident(String),
    Str(String),
    Int(i64),
    And,
    Or,
    Not,
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    LParen,
    RParen,
}

fn tokenize(input: &str) -> AnalyzerResult<Vec<Token>> {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let ch = bytes[i] as char;
        if ch.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match ch {
            '(' => {
                out.push(Token::LParen);
                i += 1;
            }
            ')' => {
                out.push(Token::RParen);
                i += 1;
            }
            '&' if i + 1 < bytes.len() && bytes[i + 1] == b'&' => {
                out.push(Token::And);
                i += 2;
            }
            '|' if i + 1 < bytes.len() && bytes[i + 1] == b'|' => {
                out.push(Token::Or);
                i += 2;
            }
            '=' if i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                out.push(Token::Eq);
                i += 2;
            }
            '!' if i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                out.push(Token::Ne);
                i += 2;
            }
            '!' => {
                out.push(Token::Not);
                i += 1;
            }
            '>' if i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                out.push(Token::Ge);
                i += 2;
            }
            '>' => {
                out.push(Token::Gt);
                i += 1;
            }
            '<' if i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                out.push(Token::Le);
                i += 2;
            }
            '<' => {
                out.push(Token::Lt);
                i += 1;
            }
            '"' | '\'' => {
                let quote = bytes[i];
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err(AnalyzerError::FilterSyntax(
                        "unterminated string literal".to_owned(),
                    ));
                }
                out.push(Token::Str(input[start..i].to_owned()));
                i += 1;
            }
            c if c.is_ascii_digit()
                || (c == '-' && i + 1 < bytes.len() && (bytes[i + 1] as char).is_ascii_digit()) =>
            {
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i] as char).is_ascii_digit() {
                    i += 1;
                }
                let val: i64 = input[start..i]
                    .parse()
                    .map_err(|e| AnalyzerError::FilterSyntax(format!("invalid integer: {e}")))?;
                out.push(Token::Int(val));
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let start = i;
                i += 1;
                while i < bytes.len() {
                    let next = bytes[i] as char;
                    if next.is_ascii_alphanumeric() || matches!(next, '.' | '_' | '-') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                out.push(Token::Ident(input[start..i].to_owned()));
            }
            other => {
                return Err(AnalyzerError::FilterSyntax(format!(
                    "unexpected character `{other}`"
                )));
            }
        }
    }
    Ok(out)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos);
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn parse_or(&mut self) -> AnalyzerResult<FilterExpr> {
        let mut lhs = self.parse_and()?;
        while matches!(self.peek(), Some(Token::Or)) {
            self.next();
            let rhs = self.parse_and()?;
            lhs = FilterExpr::Or(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> AnalyzerResult<FilterExpr> {
        let mut lhs = self.parse_unary()?;
        while matches!(self.peek(), Some(Token::And)) {
            self.next();
            let rhs = self.parse_unary()?;
            lhs = FilterExpr::And(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> AnalyzerResult<FilterExpr> {
        if matches!(self.peek(), Some(Token::Not)) {
            self.next();
            let inner = self.parse_unary()?;
            return Ok(FilterExpr::Not(Box::new(inner)));
        }
        if matches!(self.peek(), Some(Token::LParen)) {
            self.next();
            let inner = self.parse_or()?;
            if !matches!(self.next(), Some(Token::RParen)) {
                return Err(AnalyzerError::FilterSyntax("missing `)`".to_owned()));
            }
            return Ok(inner);
        }
        self.parse_atom()
    }

    fn parse_atom(&mut self) -> AnalyzerResult<FilterExpr> {
        let field = match self.next() {
            Some(Token::Ident(s)) => s.clone(),
            other => {
                return Err(AnalyzerError::FilterSyntax(format!(
                    "expected field identifier, got {other:?}"
                )));
            }
        };

        // Bare boolean field shorthand (e.g. `frame.corrupted` or `!frame.corrupted`)
        let op = match self.peek() {
            Some(Token::Eq) => {
                self.next();
                CmpOp::Eq
            }
            Some(Token::Ne) => {
                self.next();
                CmpOp::Ne
            }
            Some(Token::Gt) => {
                self.next();
                CmpOp::Gt
            }
            Some(Token::Ge) => {
                self.next();
                CmpOp::Ge
            }
            Some(Token::Lt) => {
                self.next();
                CmpOp::Lt
            }
            Some(Token::Le) => {
                self.next();
                CmpOp::Le
            }
            _ => {
                return Ok(FilterExpr::Cmp {
                    field,
                    op: CmpOp::Eq,
                    value: FilterValue::Bool(true),
                });
            }
        };

        let value = match self.next() {
            Some(Token::Int(v)) => FilterValue::Int(*v),
            Some(Token::Str(s)) => FilterValue::Str(s.clone()),
            Some(Token::Ident(s)) if s == "true" => FilterValue::Bool(true),
            Some(Token::Ident(s)) if s == "false" => FilterValue::Bool(false),
            Some(Token::Ident(s)) => FilterValue::Str(s.clone()),
            other => {
                return Err(AnalyzerError::FilterSyntax(format!(
                    "expected comparison value, got {other:?}"
                )));
            }
        };

        Ok(FilterExpr::Cmp { field, op, value })
    }
}
