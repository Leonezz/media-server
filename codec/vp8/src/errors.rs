use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum Vp8CodecError {
    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[error("empty VP8 frame (missing mandatory 3-byte RFC 6386 uncompressed data chunk)")]
    EmptyFrame,

    #[error("invalid RFC 6386 VP8 version number: {0} (must be 0..=3)")]
    InvalidVersion(u8),

    #[error("VP8 partition 0 size {0} exceeds 19-bit limit (524287 bytes)")]
    Partition0SizeOutOfRange(u32),

    #[error(
        "truncated VP8 partition 0: header declares {declared} bytes after {header_len}-byte uncompressed header, frame has {actual} bytes"
    )]
    TruncatedPartition0 {
        header_len: usize,
        declared: usize,
        actual: usize,
        #[source]
        source: Option<WireCodecError>,
    },

    #[error(
        "invalid VP8 keyframe start code [{0:#04x}, {1:#04x}, {2:#04x}] (expected [0x9d, 0x01, 0x2a])"
    )]
    InvalidStartCode(u8, u8, u8),

    #[error("invalid VP8 keyframe {axis} dimension: {value} (must be in 1..=16383)")]
    InvalidDimension { axis: &'static str, value: u16 },

    #[error("unsupported vpcC FullBox version: {0} (expected 1)")]
    UnsupportedVpccBoxVersion(u8),

    #[error("invalid VPx profile in vpcC: {0} (must be 0..=3)")]
    InvalidVpccProfile(u8),

    #[error("invalid VPx level in vpcC: {0}")]
    InvalidVpccLevel(u8),

    #[error("invalid 24-bit vpcC FullBox flags: {0:#010x}")]
    InvalidVpccFlags(u32),

    #[error("invalid VPx bit depth in vpcC: {0} (must be 8, 10, or 12)")]
    InvalidBitDepth(u8),

    #[error("invalid VPx chroma subsampling in vpcC: {0} (must be 0..=3)")]
    InvalidChromaSubsampling(u8),

    #[error("matrix coefficient {0} is reserved in the VP codec binding")]
    ReservedVpccMatrix(u8),

    #[error(
        "incompatible {codec} vpcC profile {profile}, bit depth {depth}, chroma {chroma}, matrix {matrix}"
    )]
    IncompatibleVpcc {
        codec: &'static str,
        profile: u8,
        depth: u8,
        chroma: u8,
        matrix: u8,
    },

    #[error("non-zero codecInitializationDataSize {0} in vpcC (MUST be 0 for VP8/VP9)")]
    NonEmptyVpccCodecInitData(u16),
}

impl Diagnostic for Vp8CodecError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref e) => return e.diagnostic(),
            Self::EmptyFrame => reason!("vp8.empty_frame"),
            Self::InvalidVersion(version) => reason!("vp8.version", version),
            Self::Partition0SizeOutOfRange(bytes) => reason!("vp8.partition_size", bytes),
            Self::TruncatedPartition0 {
                header_len,
                declared,
                actual,
                ..
            } => reason!("vp8.truncated_partition", header_len, declared, actual),
            Self::InvalidStartCode(..) => reason!("vp8.start_code"),
            Self::InvalidDimension { axis, value } => reason!("vp8.dimension", axis, value),
            Self::UnsupportedVpccBoxVersion(version) => reason!("vpcc.version", version),
            Self::InvalidVpccProfile(profile) => reason!("vpcc.profile", profile),
            Self::InvalidVpccLevel(level) => reason!("vpcc.level", level),
            Self::InvalidVpccFlags(flags) => reason!("vpcc.flags", flags),
            Self::InvalidBitDepth(depth) => reason!("vpcc.bit_depth", depth),
            Self::InvalidChromaSubsampling(value) => reason!("vpcc.chroma_subsampling", value),
            Self::ReservedVpccMatrix(value) => reason!("vpcc.reserved_matrix", value),
            Self::IncompatibleVpcc {
                codec,
                profile,
                depth,
                chroma,
                matrix,
            } => {
                reason!("vpcc.incompatible", codec, profile, depth, chroma, matrix)
            }
            Self::NonEmptyVpccCodecInitData(bytes) => reason!("vpcc.init_data", bytes),
        })
    }
}

pub type Vp8CodecResult<T> = Result<T, Vp8CodecError>;
