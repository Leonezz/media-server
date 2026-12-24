use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum Ac3Error {
    #[error("AC-3 wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid AC-3 sync word {0:#06x}, expected 0x0b77")]
    SyncWord(u16),
    #[error("unsupported AC-3 bitstream id {0}, expected 0..=8")]
    UnsupportedBsid(u8),
    #[error("unsupported Enhanced AC-3 bitstream id {0}, expected 11..=16")]
    UnsupportedEac3Bsid(u8),
    #[error("Enhanced AC-3 {field} declares an invalid extent of {value} bits")]
    EnhancedExtent { field: &'static str, value: usize },
    #[error(
        "Enhanced AC-3 substreams use inconsistent sample rates ({actual} Hz, expected {expected} Hz)"
    )]
    SubstreamRate { expected: u32, actual: u32 },
    #[error("invalid AC-3 {field} {value}, expected 0..={max}")]
    InvalidField {
        field: &'static str,
        value: u8,
        max: u8,
    },
    #[error("AC-3 auxiliary data claims {bits} bits, only {available} bits follow BSI")]
    InvalidAuxLength { bits: u16, available: usize },
    #[cfg(feature = "decode")]
    #[error("invalid AC-3 block {block} field {field} ({value})")]
    Block {
        block: u8,
        field: &'static str,
        value: i32,
    },
    #[error("AC-3 CRC {part} failed, residue {residue:#06x}")]
    Crc { part: u8, residue: u16 },
}

impl Diagnostic for Ac3Error {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref cause) => return cause.diagnostic(),
            Self::SyncWord(value) => reason!("ac3.sync_word", value),
            Self::UnsupportedBsid(bsid) => reason!("ac3.unsupported_bsid", bsid),
            Self::UnsupportedEac3Bsid(bsid) => reason!("eac3.unsupported_bsid", bsid),
            Self::EnhancedExtent { field, value } => reason!("eac3.extent", field, bits = value),
            Self::SubstreamRate { expected, actual } => {
                reason!("eac3.sample_rate", expected, actual)
            }
            Self::InvalidField { field, value, max } => {
                reason!("ac3.invalid_field", field, value, max)
            }
            Self::InvalidAuxLength { bits, available } => {
                reason!("ac3.aux_length", bits, available)
            }
            #[cfg(feature = "decode")]
            Self::Block {
                block,
                field,
                value,
            } => reason!("ac3.block", block, field, value),
            Self::Crc { part, residue } => reason!("ac3.crc", part, residue),
        })
    }
}
