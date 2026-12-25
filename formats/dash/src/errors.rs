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

#[derive(Debug, Error)]
pub enum NumberError {
    #[error("invalid integer: {0}")]
    Integer(#[from] std::num::ParseIntError),
    #[error("invalid float: {0}")]
    Float(#[from] std::num::ParseFloatError),
    #[error("expected one or two sample rates")]
    RateCount,
    #[error("minimum sample rate exceeds maximum sample rate")]
    RateOrder,
    #[error("{0} exceeds the xs:unsignedInt range")]
    UnsignedIntOverflow(u64),
    #[error("expected a positive number")]
    Positive,
    #[error("expected a non-negative finite number")]
    NonNegative,
}

#[derive(Debug, Error)]
pub enum DurationError {
    #[error("missing or misplaced duration component")]
    Syntax,
    #[error("invalid duration component")]
    Component,
    #[error("invalid year or month component: {0}")]
    Calendar(#[source] std::num::ParseIntError),
    #[error("invalid decimal component: {0}")]
    Decimal(#[from] std::num::ParseFloatError),
    #[error("duration must be finite and non-negative")]
    OutOfRange,
}

impl Diagnostic for DurationError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Syntax => reason!("dash.duration_syntax"),
            Self::Component => reason!("dash.duration_component"),
            Self::Calendar(_) => reason!("dash.duration_calendar"),
            Self::Decimal(_) => reason!("dash.duration_decimal"),
            Self::OutOfRange => reason!("dash.duration_range"),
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
    #[error("unexpected XML root, expected {expected}")]
    UnexpectedTag {
        expected: &'static str,
        byte_offset: Option<usize>,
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
    InvalidAttribute {
        name: &'static str,
        detail: &'static str,
        byte_offset: Option<usize>,
    },
    #[error("unsupported DASH timeline attribute {name}")]
    UnsupportedTimelineAttribute {
        name: &'static str,
        byte_offset: Option<usize>,
    },
    #[context]
    #[error("invalid ISO 8601 duration")]
    InvalidDuration,
    #[error("invalid numeric value in `{context}`: {detail}")]
    InvalidNumber {
        context: &'static str,
        #[source]
        detail: NumberError,
        byte_offset: Option<usize>,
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
impl DashFormatError {
    pub(crate) fn number(context: &'static str, detail: impl Into<NumberError>) -> Self {
        Self::InvalidNumber {
            context,
            detail: detail.into(),
            byte_offset: None,
        }
    }

    pub(crate) fn at_byte(mut self, offset: Option<usize>) -> Self {
        match &mut self {
            Self::InvalidAttribute { byte_offset, .. }
            | Self::UnsupportedTimelineAttribute { byte_offset, .. }
            | Self::InvalidNumber { byte_offset, .. } => *byte_offset = offset,
            _ => {}
        }
        self
    }
}

// All names are static schema references. Do not use names from an XML token.
fn field_reason(code: &'static str, field: &'static str, offset: Option<usize>) -> Reason {
    let reason = match field.split_once(['@', '/']) {
        Some((element, field)) => reason!(code, element, field),
        None => reason!(code, field),
    };
    match offset {
        Some(byte_offset) => reason.field("byte_offset", byte_offset),
        None => reason,
    }
}

impl Diagnostic for DashFormatError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref error) => return error.diagnostic(),
            Self::Fmt(_) => reason!("dash.format"),
            Self::InvalidXml(ref source)
            | Self::MismatchedClosingTag { ref source }
            | Self::NestingTooDeep { ref source, .. } => return source.diagnostic(),
            Self::InvalidXmlValue { context } => {
                field_reason("dash.invalid_xml_value", context, None)
            }
            Self::MissingRootMpd => reason!("dash.missing_root"),
            Self::UnexpectedTag {
                expected,
                byte_offset,
            } => field_reason("dash.unexpected_root", expected, byte_offset),
            Self::MissingAttribute { element, name } => {
                reason!("dash.missing_attribute", element, field = name)
            }
            Self::InvalidAttribute {
                name, byte_offset, ..
            } => field_reason("dash.invalid_attribute", name, byte_offset),
            Self::UnsupportedTimelineAttribute { name, byte_offset } => {
                field_reason("dash.unsupported_timeline_attribute", name, byte_offset)
            }
            Self::InvalidDuration(_) => reason!("dash.invalid_duration"),
            Self::InvalidTemplate(_) => reason!("dash.invalid_template"),
            Self::InvalidNumber {
                context,
                ref detail,
                byte_offset,
            } => {
                let kind = match detail {
                    NumberError::Integer(_) => "integer",
                    NumberError::Float(_) => "float",
                    NumberError::RateCount => "rate_count",
                    NumberError::RateOrder => "rate_order",
                    NumberError::UnsignedIntOverflow(_) => "unsigned_int_overflow",
                    NumberError::Positive => "positive",
                    NumberError::NonNegative => "non_negative",
                };
                field_reason("dash.invalid_number", context, byte_offset).field("kind", kind)
            }
        })
    }
}
