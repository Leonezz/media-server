//! Error types and result alias for `dash-formats`.

use thiserror::Error;
use wire_codec::xml::XmlError;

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
    #[error("invalid SegmentTemplate pattern: {0}")]
    InvalidTemplate(String),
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
