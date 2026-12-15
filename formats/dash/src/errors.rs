//! Error types and result alias for `dash-formats`.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum DashFormatError {
    #[error("wire codec error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("format error: {0}")]
    Fmt(#[from] std::fmt::Error),
    #[error("invalid XML in MPD: {0}")]
    InvalidXml(String),
    #[error("XML element nesting depth exceeds maximum ({max})")]
    NestingTooDeep { max: usize },
    #[error("missing root <MPD> element")]
    MissingRootMpd,
    #[error("unexpected XML tag `{found}`, expected `{expected}`")]
    UnexpectedTag {
        expected: &'static str,
        found: String,
    },
    #[error("mismatched closing tag `</{found}>`, expected `</{expected}>`")]
    MismatchedClosingTag { expected: String, found: String },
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

impl From<wire_codec::xml::XmlError> for DashFormatError {
    fn from(error: wire_codec::xml::XmlError) -> Self {
        use wire_codec::xml::XmlError;
        match error {
            XmlError::NestingTooDeep { max } => Self::NestingTooDeep { max },
            XmlError::MismatchedClosingTag { expected, found } => {
                Self::MismatchedClosingTag { expected, found }
            }
            XmlError::Invalid(detail) => Self::InvalidXml(detail),
        }
    }
}
