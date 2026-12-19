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
    #[context]
    #[error("invalid HEVC decoder configuration")]
    ReadHevcConfiguration,
    #[context]
    #[error("could not synthesize HEVC decoder record")]
    BuildHevcConfiguration,
    #[context]
    #[error("could not encode HEVC parameter set")]
    EncodeHevcParameterSet,
    #[error("conflicting HEVC parameter {kind} id {id} at array {array} entry {index}")]
    ConflictingHevcParameter {
        kind: &'static str,
        id: u8,
        array: usize,
        index: usize,
    },
    #[error("HEVC {kind} id {id} refers to missing {target} id {target_id}")]
    MissingHevcReference {
        kind: &'static str,
        id: u8,
        target: &'static str,
        target_id: u8,
    },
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
    #[context]
    #[error("H.264 parameter set encode failed")]
    EncodeH264ParameterSet,
    #[context(from = codec_hevc::errors::HevcCodecError)]
    #[error("HEVC decode failed")]
    HevcCodec,
    #[error("opus codec error: {0}")]
    OpusCodec(#[from] codec_opus::errors::OpusCodecError),
    #[context(from = codec_vp8::errors::Vp8CodecError)]
    #[error("VP8 sample failed")]
    Vp8Codec,
    #[context(from = codec_vp9::errors::Vp9CodecError)]
    #[error("VP9 sample failed")]
    Vp9Codec,
    #[context(from = codec_av1::errors::Av1CodecError)]
    #[error("AV1 codec operation failed")]
    Av1Codec,
    #[context]
    #[error("audio configuration encode failed")]
    WriteAudioConfigFailed,
    #[error("invalid sampling frequency index: {0}")]
    InvalidSamplingFrequencyIndex(u8),
}

impl Diagnostic for CodecCommonError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::InvalidParameterSets(_) => reason!("codec.invalid_parameter_sets"),
            Self::BuildHevcConfiguration(e) => e.diagnostic_or("codec.build_hvcc"),
            Self::EncodeHevcParameterSet(e) => e.diagnostic_or("codec.encode_hevc_parameter"),
            Self::ReadHevcConfiguration(e) => e.diagnostic_or("codec.read_hvcc"),
            Self::ConflictingHevcParameter {
                kind,
                id,
                array,
                index,
            } => reason!(
                "codec.hevc_conflict",
                kind = *kind,
                id = *id,
                array = *array,
                index = *index
            ),
            Self::MissingHevcReference {
                kind,
                id,
                target,
                target_id,
            } => reason!(
                "codec.hevc_reference",
                kind = *kind,
                id = *id,
                target = *target,
                target_id = *target_id
            ),
            Self::InvalidCodecId(id) => reason!("codec.invalid_id", id = *id),
            Self::InvalidNaluSizeLengthMinueOne(n) => {
                reason!("codec.invalid_nalu_width", length_minus_one = *n)
            }
            Self::InvalidSamplingFrequencyIndex(index) => {
                reason!("codec.invalid_sampling_frequency", index = *index)
            }
            Self::WriteAudioConfigFailed(e) => e.diagnostic_or("codec.encode_audio_config"),
            Self::ParseH264NaluFailed(e) | Self::EncodeH264ParameterSet(e) => {
                return find_source::<codec_h264::errors::H264CodecError>(e)
                    .and_then(Diagnostic::diagnostic);
            }
            Self::SplitNalus(_) => find_source::<WireCodecError>(self)
                .and_then(Diagnostic::diagnostic)
                .unwrap_or_else(|| reason!("codec.invalid_nalu")),
            Self::Io(e) => return e.diagnostic(),
            Self::Wire(e) => return e.diagnostic(),
            Self::OpusCodec(e) => return e.diagnostic(),
            Self::HevcCodec(e) => {
                return find_source::<codec_hevc::errors::HevcCodecError>(e)
                    .and_then(Diagnostic::diagnostic);
            }
            Self::Vp8Codec(e) => {
                return find_source::<codec_vp8::errors::Vp8CodecError>(e)
                    .and_then(Diagnostic::diagnostic);
            }
            Self::Vp9Codec(e) => {
                return find_source::<codec_vp9::errors::Vp9CodecError>(e)
                    .and_then(Diagnostic::diagnostic);
            }
            Self::Av1Codec(e) => {
                return find_source::<codec_av1::errors::Av1CodecError>(e)
                    .and_then(Diagnostic::diagnostic);
            }
        })
    }
}

pub type CodecCommonResult<T> = Result<T, CodecCommonError>;
