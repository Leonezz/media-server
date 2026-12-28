use std::io;

use thiserror::Error;
use yams_diagnostics::{ContextError, Diagnostic, Reason, find_source, reason, with_context};

#[derive(Debug, Error)]
#[error("H.264 parameter {value} exceeds {max}")]
pub struct FmtpRangeError {
    pub value: u64,
    pub max: u64,
}

#[with_context]
#[derive(Debug, Error)]
pub enum H264SDPError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("missing H.264 fmtp key/value separator")]
    InvalidFormat,
    #[context]
    #[error("invalid profile_level_id")]
    InvalidProfileLevelId,
    #[context]
    #[error("invalid max_recv_level")]
    InvalidMaxRecvLevel,
    #[context]
    #[error("invalid packetization mode")]
    InvalidPacketizationMode,
    #[context]
    #[error("invalid sprop-deint-buf-req")]
    InvalidSpropDeintBufReq,
    #[context]
    #[error("invalid sprop-interleaving-depth")]
    InvalidSpropInterleavingDepth,
    #[context]
    #[error("invalid sprop-max-don-diff")]
    InvalidSpropMaxDonDiff,
    #[context]
    #[error("invalid sprop-init-buf-time")]
    InvalidSpropInitBufTime,
    #[context]
    #[error("invalid max-mbps")]
    InvalidMaxMbps,
    #[context]
    #[error("invalid max-smbps")]
    InvalidMaxSmbps,
    #[context]
    #[error("invalid max-fs")]
    InvalidMaxFs,
    #[context]
    #[error("invalid max-cpb")]
    InvalidMaxCpb,
    #[context]
    #[error("invalid max-dpb")]
    InvalidMaxDpb,
    #[context]
    #[error("invalid max-br")]
    InvalidMaxBr,
    #[context]
    #[error("invalid redundant-pic-cap")]
    InvalidRedundantPicCap,
    #[context]
    #[error("invalid deint-buf-cap")]
    InvalidDeintBufCap,
    #[context]
    #[error("invalid max-rcmd-nalu-size")]
    InvalidMaxRcmdNaluSize,
    #[context]
    #[error("invalid sar-understood")]
    InvalidSarUnderstood,
    #[context]
    #[error("invalid sar-supported")]
    InvalidSarSupported,
    #[context]
    #[error("invalid in-band-parameter-sets")]
    InvalidInBandParameterSets,
    #[context]
    #[error("invalid use-level-src-parameter-sets")]
    InvalidUseLevelSrcParameterSets,
    #[context]
    #[error("invalid level-asymmetry-allowed")]
    InvalidLevelAsymmetryAllowed,
    #[context]
    #[error("could not encode H.264 parameter set")]
    EncodeParameterSet,
    #[context]
    #[error("invalid base64 in H.264 parameter set")]
    DecodeBase64,
    #[context]
    #[error("invalid H.264 parameter set NAL unit")]
    DecodeNalu,
    #[context]
    #[error("invalid sequence parameter set")]
    DecodeSps,
    #[context]
    #[error("invalid picture parameter set")]
    DecodePps,
    #[error("unexpected H.264 parameter set type {kind} at index {index}")]
    UnexpectedParameterSet { index: usize, kind: u8 },
    #[error("unpaired sprop-level-parameter-sets entry")]
    InvalidSpropLevelParameterSets,
    #[error("missing H.264 stream parameter {0}")]
    MissingStreamParameter(&'static str),
    #[error("missing H.264 decoder configuration field {0}")]
    MissingDecoderField(&'static str),
    #[context]
    #[error("invalid AVC decoder configuration")]
    BuildDecoderConfig,
}

impl Diagnostic for H264SDPError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Io(e) => return e.diagnostic(),
            Self::InvalidFormat => reason!("h264.fmtp_separator"),
            Self::UnexpectedParameterSet { index, kind } => {
                reason!("h264.parameter_kind", index = *index, kind = *kind)
            }
            Self::InvalidSpropLevelParameterSets => reason!("h264.unpaired_parameter_sets"),
            Self::MissingStreamParameter(field) => {
                reason!("h264.missing_stream_parameter", field = *field)
            }
            Self::MissingDecoderField(field) => reason!("h264.decoder_field", field = *field),
            _ => find_source::<ContextError>(self)
                .and_then(Diagnostic::diagnostic)
                .unwrap_or_else(|| reason!("rtp.fmtp", codec = "h264")),
        })
    }
}

pub type H264SDPResult<T> = Result<T, H264SDPError>;
