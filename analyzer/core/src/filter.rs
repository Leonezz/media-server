use std::num::ParseIntError;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use yams_diagnostics::SourceLocation;

use crate::{
    errors::{AnalyzerError, AnalyzerResult},
    model::{AnalysisSession, FrameKind, MediaFrame, TrackKind},
    schema::{FieldRegistry, FieldValue},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum FilterMode {
    /// Hide non-matching entries in the record list (great for locating rare anomalies).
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
        if self.only_errors && !frame.is_corrupted && !session.has_actionable_frame_issue(frame.id)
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

pub type FilterValue = FieldValue;

/// Safe to display. Input values can include private filenames and URLs.
#[derive(Debug, Error)]
pub enum FilterError {
    #[error("unexpected character")]
    Character,
    #[error("unterminated string literal")]
    UnterminatedString,
    #[error("invalid integer: {0}")]
    Integer(#[source] ParseIntError),
    #[error("missing closing parenthesis")]
    ClosingParen,
    #[error("expected field identifier")]
    Field,
    #[error("expected comparison value")]
    Value,
    #[error("unexpected trailing token")]
    TrailingToken,
}

impl FilterError {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Character => "character",
            Self::UnterminatedString => "unterminated_string",
            Self::Integer(_) => "integer",
            Self::ClosingParen => "closing_paren",
            Self::Field => "field",
            Self::Value => "value",
            Self::TrailingToken => "trailing_token",
        }
    }

    #[track_caller]
    fn at(self, offset: usize) -> AnalyzerError {
        AnalyzerError::FilterSyntax {
            offset,
            source: self,
            origin: SourceLocation::caller(),
        }
    }
}

impl FilterExpr {
    pub fn parse(input: &str) -> AnalyzerResult<Option<Self>> {
        let trimmed = input.trim_start();
        let base = input.len() - trimmed.len();
        let trimmed = trimmed.trim_end();
        if trimmed.is_empty() {
            return Ok(None);
        }
        // Keep byte offsets in the original input, including Unicode whitespace.
        let tokens = tokenize(trimmed, base)?;
        let mut parser = Parser {
            tokens: &tokens,
            pos: 0,
            end: input.len(),
        };
        let expr = parser.parse_or()?;
        if parser.peek().is_some() {
            return Err(FilterError::TrailingToken.at(parser.offset()));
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
    let Some(lhs) = FieldRegistry::builtin().eval(field, frame, session) else {
        return false;
    };

    match (lhs, rhs) {
        (FieldValue::Int(l), FieldValue::Int(r)) => match op {
            CmpOp::Eq => l == *r,
            CmpOp::Ne => l != *r,
            CmpOp::Gt => l > *r,
            CmpOp::Ge => l >= *r,
            CmpOp::Lt => l < *r,
            CmpOp::Le => l <= *r,
        },
        (FieldValue::Bool(l), FieldValue::Bool(r)) => match op {
            CmpOp::Eq => l == *r,
            CmpOp::Ne => l != *r,
            _ => false,
        },
        (FieldValue::Str(l), FieldValue::Str(r)) => {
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

fn tokenize(input: &str, base: usize) -> AnalyzerResult<Vec<(usize, Token)>> {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let ch = bytes[i] as char;
        if ch.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let offset = base + i;
        let token = match ch {
            '(' => {
                i += 1;
                Token::LParen
            }
            ')' => {
                i += 1;
                Token::RParen
            }
            '&' if i + 1 < bytes.len() && bytes[i + 1] == b'&' => {
                i += 2;
                Token::And
            }
            '|' if i + 1 < bytes.len() && bytes[i + 1] == b'|' => {
                i += 2;
                Token::Or
            }
            '=' if i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                i += 2;
                Token::Eq
            }
            '!' if i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                i += 2;
                Token::Ne
            }
            '!' => {
                i += 1;
                Token::Not
            }
            '>' if i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                i += 2;
                Token::Ge
            }
            '>' => {
                i += 1;
                Token::Gt
            }
            '<' if i + 1 < bytes.len() && bytes[i + 1] == b'=' => {
                i += 2;
                Token::Le
            }
            '<' => {
                i += 1;
                Token::Lt
            }
            '"' | '\'' => {
                let quote = bytes[i];
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err(FilterError::UnterminatedString.at(offset));
                }
                let token = Token::Str(input[start..i].to_owned());
                i += 1;
                token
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
                    .map_err(|e| FilterError::Integer(e).at(offset))?;
                Token::Int(val)
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let start = i;
                i += 1;
                while i < bytes.len() {
                    let next = bytes[i] as char;
                    if next.is_ascii_alphanumeric()
                        || matches!(next, '.' | '_' | '-')
                        || (matches!(next, '[' | ']') && input[start..].starts_with("syntax."))
                    {
                        i += 1;
                    } else {
                        break;
                    }
                }
                let name = &input[start..i];
                if let Some(path) = name.strip_prefix("syntax.")
                    && crate::schema::split_unit(path).is_none()
                {
                    return Err(FilterError::Field.at(offset));
                }
                Token::Ident(name.to_owned())
            }
            _ => return Err(FilterError::Character.at(offset)),
        };
        out.push((offset, token));
    }
    Ok(out)
}

struct Parser<'a> {
    tokens: &'a [(usize, Token)],
    pos: usize,
    end: usize,
}

impl<'a> Parser<'a> {
    fn offset(&self) -> usize {
        self.tokens
            .get(self.pos)
            .map_or(self.end, |(offset, _)| *offset)
    }

    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos).map(|(_, token)| token)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let tok = self.peek();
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
            let offset = self.offset();
            if !matches!(self.next(), Some(Token::RParen)) {
                return Err(FilterError::ClosingParen.at(offset));
            }
            return Ok(inner);
        }
        self.parse_atom()
    }

    fn parse_atom(&mut self) -> AnalyzerResult<FilterExpr> {
        let offset = self.offset();
        let field = match self.next() {
            Some(Token::Ident(s)) => s.clone(),
            _ => return Err(FilterError::Field.at(offset)),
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

        let offset = self.offset();
        let value = match self.next() {
            Some(Token::Int(v)) => FilterValue::Int(*v),
            Some(Token::Str(s)) => FilterValue::Str(s.clone()),
            Some(Token::Ident(s)) if s == "true" => FilterValue::Bool(true),
            Some(Token::Ident(s)) if s == "false" => FilterValue::Bool(false),
            Some(Token::Ident(s)) => FilterValue::Str(s.clone()),
            _ => return Err(FilterError::Value.at(offset)),
        };

        Ok(FilterExpr::Cmp { field, op, value })
    }
}

#[cfg(test)]
mod tests {
    use std::num::IntErrorKind;

    use yams_diagnostics::find_source;

    use super::*;

    #[test]
    fn filter_errors_use_original_utf8_byte_offsets_without_echoing_tokens() {
        for (prefix, suffix, kind) in [
            ("\u{2003}  ", "\u{1f510}", "character"),
            ("frame.type == ", "'private-value", "unterminated_string"),
            (
                "\u{2003}field == '\u{2603}\u{2602}' ",
                "'private-value'",
                "trailing_token",
            ),
            ("(x && y  ", "", "closing_paren"),
            ("x && ", "'private-value'", "field"),
            ("x == ", ")", "value"),
            ("x ==  ", "", "value"),
        ] {
            let input = format!("{prefix}{suffix}");
            let error = FilterExpr::parse(&input).unwrap_err();
            let AnalyzerError::FilterSyntax {
                offset,
                source,
                origin,
            } = &error
            else {
                panic!("unexpected filter error {error:?}");
            };
            assert_eq!(*offset, prefix.len());
            assert_eq!(source.label(), kind);
            assert!(origin.file().ends_with("filter.rs"));
            let message = error.public_message();
            assert!(message.contains(&format!("kind={kind}")), "{message}");
            assert!(message.contains(&format!("offset={offset}")), "{message}");
            let rendered = format!("{error:?} {error} {message}");
            for secret in ["private-value", "\u{1f510}", "\u{2603}\u{2602}"] {
                assert!(!rendered.contains(secret));
            }
        }
    }

    #[test]
    fn integer_failure_retains_the_parse_error_and_the_start_of_the_literal() {
        let prefix = "\u{2003}frame.index >= ";
        for (literal, expected) in [
            ("9223372036854775808", IntErrorKind::PosOverflow),
            ("-9223372036854775809", IntErrorKind::NegOverflow),
        ] {
            let error = FilterExpr::parse(&format!("{prefix}{literal}")).unwrap_err();
            assert!(matches!(
                error,
                AnalyzerError::FilterSyntax { offset, source: FilterError::Integer(_), .. }
                    if offset == prefix.len()
            ));
            assert_eq!(
                find_source::<ParseIntError>(&error).unwrap().kind(),
                &expected
            );
            assert!(!format!("{error:?} {error}").contains(literal));
        }
        for value in [i64::MIN, i64::MAX] {
            assert!(matches!(
                FilterExpr::parse(&format!("{prefix}{value}\u{2003}")).unwrap(),
                Some(FilterExpr::Cmp { value: FilterValue::Int(parsed), .. }) if parsed == value
            ));
        }
    }
}
