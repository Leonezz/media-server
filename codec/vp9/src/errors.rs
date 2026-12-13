use thiserror::Error;
use wire_codec::WireCodecError;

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

    #[error("invalid VP9 profile value: {0} (must be 0..=3)")]
    InvalidProfile(u8),

    #[error("invalid VP9 3-bit color_space value: {0} (must be 0..=7)")]
    InvalidColorSpace(u8),

    #[error("invalid VP9 Annex B superframe index: {0}")]
    InvalidSuperframe(String),

    #[error("cannot pack {0} frames into a VP9 superframe (must be 1..=8)")]
    InvalidSuperframeCount(usize),

    #[error("invalid WebCodecs VP9 parameter string '{0}'")]
    InvalidCodecString(String),
}

pub type Vp9CodecResult<T> = Result<T, Vp9CodecError>;
