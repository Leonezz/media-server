use thiserror::Error;
use wire_codec::{FieldSpec, WireCodecError};
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

pub type VvcCodecResult<T> = Result<T, VvcCodecError>;

#[with_context]
#[derive(Debug, Error)]
pub enum VvcCodecError {
    #[error("VVC wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid VVC {field} value {value}")]
    InvalidField { field: &'static str, value: u64 },
    #[error("missing VVC {kind} {id}")]
    MissingParameterSet { kind: &'static str, id: u8 },
    #[error("unsupported VVC {feature}")]
    Unsupported { feature: &'static str },
    #[error("invalid VVC picture: {reason}")]
    InvalidPicture { reason: &'static str },
    #[error(
        "VVC OMI on layer {primary} signals {bits}-bit mask samples above the CVS auxiliary depth of {depth} bits"
    )]
    MaskSampleWidth { primary: u8, bits: u8, depth: u8 },
    #[error("invalid VVC EBSP at NAL byte {offset}")]
    InvalidEbsp { offset: usize },
    #[error("invalid VVC SEI: {0}")]
    Sei(#[from] codec_h26x::SeiError),
    #[context]
    #[error("invalid NAL unit in VVC Annex B stream")]
    StreamNal,
    #[error("invalid VVC Annex B framing at byte {offset}: {reason}")]
    AnnexB { offset: usize, reason: &'static str },
}

impl VvcCodecError {
    pub(crate) const EXPECTED_START_CODE: &str = "expected a start code";
    pub(crate) const EMPTY_NAL_UNIT: &str = "empty NAL unit";
    pub(crate) const MISSING_REQUIRED_ZERO_BYTE: &str = "missing required zero_byte";

    pub(crate) fn picture(reason: &'static str) -> Self {
        Self::InvalidPicture { reason }
    }

    pub(crate) fn unsupported(feature: &'static str) -> Self {
        Self::Unsupported { feature }
    }

    pub(crate) fn invalid(field: FieldSpec, value: impl Into<u64>) -> Self {
        Self::InvalidField {
            field: field.descriptor().name,
            value: value.into(),
        }
    }
}

impl Diagnostic for VvcCodecError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref e) => return e.diagnostic(),
            Self::InvalidField { field, value } => reason!("vvc.invalid_field", field, value),
            Self::MissingParameterSet { kind, id } => {
                reason!("vvc.missing_parameter_set", kind, id)
            }
            Self::Unsupported { feature } => reason!("vvc.unsupported", feature),
            Self::InvalidPicture { reason } => reason!("vvc.invalid_picture", reason),
            Self::MaskSampleWidth {
                primary,
                bits,
                depth,
            } => reason!("vvc.mask_sample_width", primary, bits, depth),
            Self::InvalidEbsp { offset } => reason!("vvc.invalid_ebsp", offset),
            Self::Sei(_) => reason!("vvc.invalid_sei"),
            Self::StreamNal(ref e) => return e.diagnostic(),
            Self::AnnexB { offset, reason } => {
                // AnnexB is publicly constructible. Only project reviewed causes,
                // even when another caller supplies a syntactically valid label.
                let diagnostic = reason!("vvc.annex_b", offset);
                let label = match reason {
                    Self::EXPECTED_START_CODE => "expected_start_code",
                    Self::EMPTY_NAL_UNIT => "empty_nal_unit",
                    Self::MISSING_REQUIRED_ZERO_BYTE => "missing_required_zero_byte",
                    _ => return Some(diagnostic),
                };
                diagnostic.field("reason", label)
            }
        })
    }
}
