use std::io;

use thiserror::Error;
use yams_diagnostics::with_context;

#[derive(Debug, Error)]
pub enum FmtpNumberError {
    #[error("invalid integer")]
    Integer(#[from] std::num::ParseIntError),
    #[error("expected {expected} ASCII hex digits, received {actual} bytes")]
    HexLength { expected: usize, actual: usize },
    #[error("{value} exceeds {max}")]
    OutOfRange { value: u64, max: u64 },
}

#[with_context]
#[derive(Debug, Error)]
pub enum H264SDPError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("missing H.264 fmtp key/value separator")]
    InvalidFormat,
    #[error("invalid profile_level_id: {0}")]
    InvalidProfileLevelId(#[source] FmtpNumberError),
    #[error("invalid max_recv_level: {0}")]
    InvalidMaxRecvLevel(#[source] FmtpNumberError),
    #[context]
    #[error("invalid packetization mode")]
    InvalidPacketizationMode,
    #[error("invalid sprop-deint-buf-req: {0}")]
    InvalidSpropDeintBufReq(#[source] FmtpNumberError),
    #[error("invalid sprop-interleaving-depth: {0}")]
    InvalidSpropInterleavingDepth(#[source] FmtpNumberError),
    #[error("invalid sprop-max-don-diff: {0}")]
    InvalidSpropMaxDonDiff(#[source] FmtpNumberError),
    #[error("invalid sprop-init-buf-time: {0}")]
    InvalidSpropInitBufTime(#[source] FmtpNumberError),
    #[error("invalid max-mbps: {0}")]
    InvalidMaxMbps(#[source] FmtpNumberError),
    #[error("invalid max-smbps: {0}")]
    InvalidMaxSmbps(#[source] FmtpNumberError),
    #[error("invalid max-fs: {0}")]
    InvalidMaxFs(#[source] FmtpNumberError),
    #[error("invalid max-cpb: {0}")]
    InvalidMaxCpb(#[source] FmtpNumberError),
    #[error("invalid max-dpb: {0}")]
    InvalidMaxDpb(#[source] FmtpNumberError),
    #[error("invalid max-br: {0}")]
    InvalidMaxBr(#[source] FmtpNumberError),
    #[error("invalid redundant-pic-cap: {0}")]
    InvalidRedundantPicCap(#[source] FmtpNumberError),
    #[error("invalid deint-buf-cap: {0}")]
    InvalidDeintBufCap(#[source] FmtpNumberError),
    #[error("invalid max-rcmd-nalu-size: {0}")]
    InvalidMaxRcmdNaluSize(#[source] FmtpNumberError),
    #[error("invalid sar-understood: {0}")]
    InvalidSarUnderstood(#[source] FmtpNumberError),
    #[error("invalid sar-supported: {0}")]
    InvalidSarSupported(#[source] FmtpNumberError),
    #[error("invalid in-band-parameter-sets: {0}")]
    InvalidInBandParameterSets(#[source] FmtpNumberError),
    #[error("invalid use-level-src-parameter-sets: {0}")]
    InvalidUseLevelSrcParameterSets(#[source] FmtpNumberError),
    #[error("invalid level-asymmetry-allowed: {0}")]
    InvalidLevelAsymmetryAllowed(#[source] FmtpNumberError),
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
    #[error("missing H.264 decoder configuration field {0}")]
    MissingDecoderField(&'static str),
    #[context]
    #[error("invalid AVC decoder configuration")]
    BuildDecoderConfig,
}

pub type H264SDPResult<T> = Result<T, H264SDPError>;
