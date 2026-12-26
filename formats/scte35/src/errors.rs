use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason};

pub type Scte35Result<T> = Result<T, Scte35Error>;

#[derive(Debug, Error)]
pub enum Scte35Error {
    #[error("wire codec error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("invalid SCTE-35 table_id 0x{0:02X}, expected 0xFC")]
    InvalidTableId(u8),
    #[error("invalid SCTE-35 field `{field}`: {reason}")]
    InvalidField {
        field: &'static str,
        reason: &'static str,
    },
    #[error("SCTE-35 section length mismatch: declared {declared}, available {available}")]
    LengthMismatch { declared: usize, available: usize },
    #[error("SCTE-35 CRC-32 mismatch: expected 0x{expected:08X}, actual 0x{actual:08X}")]
    CrcMismatch { expected: u32, actual: u32 },
    #[error("invalid SCTE-35 hex string: {0}")]
    InvalidHex(&'static str),
    #[error("SCTE-35 command or descriptor exceeds budget ({limit})")]
    BudgetExceeded { limit: usize },
    #[error("encrypted SCTE-35 splice_info_section is not supported")]
    EncryptedPacket,
}

impl Diagnostic for Scte35Error {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Wire(e) => return e.diagnostic(),
            Self::InvalidTableId(id) => reason!("scte35.table_id", table_id = *id),
            Self::InvalidField { field, .. } => reason!("scte35.invalid_field", field = *field),
            Self::LengthMismatch {
                declared,
                available,
            } => reason!(
                "scte35.length_mismatch",
                declared = *declared as u64,
                available = *available as u64
            ),
            Self::CrcMismatch { .. } => reason!("scte35.crc_mismatch"),
            Self::InvalidHex(_) => reason!("scte35.invalid_hex"),
            Self::BudgetExceeded { limit } => reason!("scte35.budget", limit = *limit as u64),
            Self::EncryptedPacket => reason!("scte35.encrypted_packet"),
        })
    }
}
