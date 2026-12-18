use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, find_source, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum CodecCommonError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid video parameter sets: {0}")]
    InvalidParameterSets(&'static str),
    #[error("invalid codec id: {0}")]
    InvalidCodecId(u8),
    #[error("invalid nalu size length minus one: {0}")]
    InvalidNaluSizeLengthMinueOne(u8),
    #[context]
    #[error("failed to split length-prefixed NAL units")]
    SplitNalus,
    #[context(from = codec_h264::errors::H264CodecError)]
    #[error("H.264 NAL unit decode failed")]
    ParseH264NaluFailed,
    #[context(from = codec_hevc::errors::HevcCodecError)]
    #[error("HEVC decode failed")]
    HevcCodec,
    #[error("opus codec error: {0}")]
    OpusCodec(#[from] codec_opus::errors::OpusCodecError),
    #[error("vp8 codec error: {0}")]
    Vp8Codec(#[from] codec_vp8::errors::Vp8CodecError),
    #[error("vp9 codec error: {0}")]
    Vp9Codec(#[from] codec_vp9::errors::Vp9CodecError),
    #[error("av1 codec error: {0}")]
    Av1Codec(#[from] codec_av1::errors::Av1CodecError),
    #[context]
    #[error("audio configuration encode failed")]
    WriteAudioConfigFailed,
    #[error("invalid sampling frequency index: {0}")]
    InvalidSamplingFrequencyIndex(u8),
}

impl Diagnostic for CodecCommonError {
    fn diagnostic(&self) -> Option<Reason> {
        if let Some(wire) = find_source::<WireCodecError>(self) {
            return wire.diagnostic();
        }
        Some(match self {
            Self::InvalidParameterSets(_) => reason!("codec.invalid_parameter_sets"),
            Self::InvalidCodecId(id) => reason!("codec.invalid_id", id = *id),
            Self::InvalidNaluSizeLengthMinueOne(n) => {
                reason!("codec.invalid_nalu_width", length_minus_one = *n)
            }
            Self::InvalidSamplingFrequencyIndex(index) => {
                reason!("codec.invalid_sampling_frequency", index = *index)
            }
            Self::WriteAudioConfigFailed(_) => reason!("codec.encode_audio_config"),
            Self::SplitNalus(_) | Self::ParseH264NaluFailed(_) | Self::HevcCodec(_) => {
                reason!("codec.invalid_nalu")
            }
            Self::Io(_) => reason!("codec.io"),
            Self::Wire(wire) => return wire.diagnostic(),
            Self::OpusCodec(_) | Self::Vp8Codec(_) | Self::Vp9Codec(_) | Self::Av1Codec(_) => {
                reason!("codec.invalid_sample")
            }
        })
    }
}

pub type CodecCommonResult<T> = Result<T, CodecCommonError>;
