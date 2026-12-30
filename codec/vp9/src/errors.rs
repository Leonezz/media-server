use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum Vp9CodecError {
    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[error("vpcc error: {0}")]
    Vpcc(#[from] codec_vp8::errors::Vp8CodecError),

    #[error("VP9 frame[{index}]: {source}")]
    FrameHeader {
        index: usize,
        source: Box<Vp9CodecError>,
    },

    #[error("invalid VP9 superframe index marker {actual:#04x}")]
    InvalidIndexMarker { actual: u8 },

    #[error("VP9 probability context {0} has not been initialized")]
    MissingContext(u8),

    #[error("empty VP9 frame")]
    EmptyFrame,

    #[error("invalid VP9 2-bit frame_marker: {0:#04b} (expected 0b10)")]
    InvalidFrameMarker(u8),

    #[error("non-zero reserved bit in VP9 uncompressed header ({context})")]
    NonZeroReservedBit { context: &'static str },

    #[error(
        "invalid VP9 frame sync code [{0:#04x}, {1:#04x}, {2:#04x}] (expected [0x49, 0x83, 0x42])"
    )]
    InvalidSyncCode(u8, u8, u8),

    #[error("sRGB color space (7) is invalid in VP9 Profile {0} (requires Profile 1 or Profile 3)")]
    InvalidSrgbProfile(u8),

    #[error("vpcC cannot represent VP9 4:4:0 chroma subsampling")]
    UnrepresentableChroma440,

    #[error("VP9 {field} is {actual}, vpcC declares {expected}")]
    ConfigurationMismatch {
        field: &'static str,
        actual: u8,
        expected: u8,
    },

    #[error("invalid VP9 profile value: {0} (must be 0..=3)")]
    InvalidProfile(u8),

    #[error("invalid or reserved VP9 color_space value: {0}")]
    InvalidColorSpace(u8),

    #[error("VP9 profile {profile} cannot use subsampling_x={x}, subsampling_y={y}")]
    InvalidSampling { profile: u8, x: bool, y: bool },

    #[error("VP9 profile {profile} cannot use {depth}-bit samples")]
    InvalidDepth { profile: u8, depth: u8 },

    #[error("VP9 sRGB requires full-range 4:4:4 samples")]
    InvalidSrgbFormat,

    #[error(
        "VP9 superframe index declares {declared} bytes across {count} frames, payload has {actual} bytes"
    )]
    SuperframeSize {
        declared: u64,
        actual: usize,
        count: usize,
    },

    #[error("empty indexed VP9 frame {index}")]
    EmptySubframe { index: usize },

    #[error("cannot pack {0} frames into a VP9 superframe (must be 1..=8)")]
    InvalidSuperframeCount(usize),

    #[error("invalid WebCodecs VP9 parameter string: {0}")]
    InvalidCodecString(#[from] wire_codec::TextFieldError),
}

impl Diagnostic for Vp9CodecError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref e) => return e.diagnostic(),
            Self::InvalidCodecString(ref e) => {
                return e.diagnostic().map(|r| r.field("codec", "vp9"));
            }
            Self::Vpcc(ref e) => return e.diagnostic(),
            Self::FrameHeader { index, ref source } => source
                .diagnostic_or("vp9.frame_header")
                .field("frame_index", index),
            Self::InvalidIndexMarker { actual } => reason!("vp9.index_marker", actual),
            Self::MissingContext(index) => reason!("vp9.context", index),
            Self::EmptyFrame => reason!("vp9.empty_frame"),
            Self::InvalidFrameMarker(marker) => reason!("vp9.frame_marker", marker),
            Self::NonZeroReservedBit { .. } => reason!("vp9.reserved_bit"),
            Self::InvalidSyncCode(..) => reason!("vp9.sync_code"),
            Self::InvalidSrgbProfile(profile) => reason!("vp9.srgb_profile", profile),
            Self::UnrepresentableChroma440 => reason!("vp9.chroma_440"),
            Self::ConfigurationMismatch {
                field,
                actual,
                expected,
            } => reason!("vp9.configuration_mismatch", field, actual, expected),
            Self::InvalidProfile(profile) => reason!("vp9.profile", profile),
            Self::InvalidColorSpace(value) => reason!("vp9.color_space", value),
            Self::InvalidSampling { profile, x, y } => reason!("vp9.sampling", profile, x, y),
            Self::InvalidDepth { profile, depth } => reason!("vp9.depth", profile, depth),
            Self::InvalidSrgbFormat => reason!("vp9.srgb_format"),
            Self::SuperframeSize {
                declared,
                actual,
                count,
            } => reason!("vp9.superframe_size", declared, actual, count),
            Self::EmptySubframe { index } => reason!("vp9.empty_subframe", index),
            Self::InvalidSuperframeCount(count) => reason!("vp9.superframe_count", count),
        })
    }
}

pub type Vp9CodecResult<T> = Result<T, Vp9CodecError>;
