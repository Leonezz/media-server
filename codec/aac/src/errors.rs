use std::io;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum AACCodecError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire codec error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("unknown aac object type id: {0}")]
    UnknownAACObjectTypeId(u8),
    #[error("unsupported MPEG-4 Audio configuration for object type {0}")]
    UnsupportedAudioObjectType(u8),
    #[error("unknown aac sampling frequency index: {0}")]
    UnknownAACSamplingFrequencyIndex(u8),
    #[error("unknown HVXCrateMode: {0}")]
    UnknownHVXCrateMode(u8),
    #[error("unknown 2bits ObjectType: {0}")]
    UnknownObjectType(u8),
    #[error("unknown token for orch_token: {0}")]
    UnknownOrchToken(u8),
    #[error("unknown event type for score_line: {0}")]
    UnknownScoreLineType(u8),
    #[error("invalid aac bitstream syntax: {0}")]
    InvalidSyntax(&'static str),
}

impl Diagnostic for AACCodecError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref error) => return error.diagnostic(),
            Self::Wire(ref error) => return error.diagnostic(),
            Self::UnknownAACObjectTypeId(object_type) => reason!("aac.object_type", object_type),
            Self::UnsupportedAudioObjectType(object_type) => {
                reason!("aac.unsupported_object_type", object_type)
            }
            Self::UnknownAACSamplingFrequencyIndex(index) => reason!("aac.frequency_index", index),
            Self::UnknownHVXCrateMode(mode) => reason!("aac.hvxc_rate_mode", mode),
            Self::UnknownObjectType(value) => reason!("aac.object_type_bits", value),
            Self::UnknownOrchToken(token) => reason!("aac.orch_token", token),
            Self::UnknownScoreLineType(value) => reason!("aac.score_line_type", value),
            Self::InvalidSyntax(_) => reason!("aac.invalid_syntax"),
        })
    }
}

pub type AACCodecResult<T> = Result<T, AACCodecError>;
