//! Error types and result alias for `dash-formats`.

use thiserror::Error;
use wire_codec::xml::XmlError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[derive(Debug, Error)]
pub enum TemplateError {
    #[error("unclosed template identifier")]
    Unclosed,
    #[error("unsupported template identifier")]
    Identifier,
    #[error("missing template value for {0}")]
    MissingValue(&'static str),
    #[error("unsupported numeric format")]
    Format,
    #[error("invalid format width")]
    Width,
    #[error("format width overflow")]
    Overflow(#[from] std::num::ParseIntError),
    #[error("format width {width} exceeds maximum {max}")]
    WidthLimit { width: usize, max: usize },
    #[error("template output failed")]
    Write(#[from] std::fmt::Error),
}

impl Diagnostic for TemplateError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Unclosed => reason!("dash.template_unclosed"),
            Self::Identifier => reason!("dash.template_identifier"),
            Self::MissingValue(field) => reason!("dash.template_missing_value", field),
            Self::Format => reason!("dash.template_format"),
            Self::Width => reason!("dash.template_width"),
            Self::Overflow(_) => reason!("dash.template_width_overflow"),
            Self::WidthLimit { width, max } => reason!("dash.template_width_limit", width, max),
            Self::Write(_) => reason!("dash.template_write"),
        })
    }
}

#[with_context]
#[derive(Debug, Error)]
pub enum DashFormatError {
    #[error("wire codec error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("format error: {0}")]
    Fmt(#[from] std::fmt::Error),
    #[error("invalid XML in MPD: {0}")]
    InvalidXml(#[source] XmlError),
    #[error("illegal XML character in {context}")]
    InvalidXmlValue { context: &'static str },
    #[error("XML element nesting depth exceeds maximum ({max})")]
    NestingTooDeep {
        max: usize,
        #[source]
        source: XmlError,
    },
    #[error("missing root <MPD> element")]
    MissingRootMpd,
    #[error("unexpected XML tag `{found}`, expected `{expected}`")]
    UnexpectedTag {
        expected: &'static str,
        found: String,
    },
    #[error("mismatched XML closing tag in MPD")]
    MismatchedClosingTag {
        #[source]
        source: XmlError,
    },
    #[error("missing required attribute `{name}` on <{element}>")]
    MissingAttribute {
        element: &'static str,
        name: &'static str,
    },
    #[error("invalid attribute `{name}`: {detail}")]
    InvalidAttribute { name: String, detail: String },
    #[error("invalid ISO 8601 duration `{0}`")]
    InvalidDuration(String),
    #[error("invalid numeric value in `{context}`: {detail}")]
    InvalidNumber {
        context: &'static str,
        detail: String,
    },
    #[context]
    #[error("invalid SegmentTemplate pattern")]
    InvalidTemplate,
}

pub type DashFormatResult<T> = Result<T, DashFormatError>;

impl From<XmlError> for DashFormatError {
    fn from(source: XmlError) -> Self {
        match source {
            XmlError::NestingTooDeep { max } => Self::NestingTooDeep { max, source },
            XmlError::MismatchedClosingTag(_) => Self::MismatchedClosingTag { source },
            other => Self::InvalidXml(other),
        }
    }
}
