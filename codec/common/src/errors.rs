use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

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
    #[context(from = codec_h264::errors::H264CodecError, diagnostic)]
    #[error("H.264 NAL unit decode failed")]
    ParseH264NaluFailed,
    #[context]
    #[error("H.264 parameter set encode failed")]
    EncodeH264ParameterSet,
    #[context(from = codec_hevc::errors::HevcCodecError, diagnostic)]
    #[error("HEVC decode failed")]
    HevcCodec,
    #[context(from = codec_vvc::VvcCodecError, diagnostic)]
    #[error("VVC codec operation failed")]
    VvcCodec,
    #[context(from = codec_av2::errors::Av2CodecError, diagnostic)]
    #[error("AV2 codec operation failed")]
    Av2Codec,
    #[error("expected exactly one complete {0} unit")]
    ExpectedSingleVideoUnit(&'static str),
    #[error("opus codec error: {0}")]
    OpusCodec(#[from] codec_opus::errors::OpusCodecError),
    #[context(from = codec_aac::errors::AACCodecError, diagnostic)]
    #[error("invalid ADTS audio configuration")]
    AdtsConfig,
    #[context(from = codec_mp3::Mp3Error, diagnostic)]
    #[error("invalid Layer III audio frame")]
    Mp3Frame,
    #[context(from = codec_ac3::Ac3Error, diagnostic)]
    #[error("invalid AC-3 sync frame")]
    Ac3Frame,
    #[error("{0:?} has no supported in-band audio configuration")]
    UnsupportedInbandAudio(crate::audio::AudioCodecCommon),
    #[context(from = codec_vp8::errors::Vp8CodecError, diagnostic)]
    #[error("VP8 sample failed")]
    Vp8Codec,
    #[context(from = codec_vp9::errors::Vp9CodecError, diagnostic)]
    #[error("VP9 sample failed")]
    Vp9Codec,
    #[context(from = codec_av1::errors::Av1CodecError, diagnostic)]
    #[error("AV1 codec operation failed")]
    Av1Codec,
    #[error("invalid sampling frequency index: {0}")]
    InvalidSamplingFrequencyIndex(u8),
    #[error("AAC configuration with core frequency index {core_index} has no valid output clock")]
    InvalidAacClock { core_index: u8 },
    #[error("AAC channel configuration {configuration} does not establish a channel count")]
    UnknownAacChannels { configuration: u8 },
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
            Self::ExpectedSingleVideoUnit(unit) => {
                reason!("codec.expected_single_video_unit", unit = *unit)
            }
            Self::InvalidNaluSizeLengthMinueOne(n) => {
                reason!("codec.invalid_nalu_width", length_minus_one = *n)
            }
            Self::InvalidAacClock { core_index } => {
                reason!("aac.invalid_clock", core_index = *core_index)
            }
            Self::UnknownAacChannels { configuration } => {
                reason!("aac.channel_configuration", configuration = *configuration)
            }
            Self::InvalidSamplingFrequencyIndex(index) => {
                reason!("codec.invalid_sampling_frequency", index = *index)
            }
            Self::ParseH264NaluFailed(e)
            | Self::AdtsConfig(e)
            | Self::Mp3Frame(e)
            | Self::Ac3Frame(e)
            | Self::EncodeH264ParameterSet(e)
            | Self::HevcCodec(e)
            | Self::VvcCodec(e)
            | Self::Av2Codec(e)
            | Self::Vp8Codec(e)
            | Self::Vp9Codec(e)
            | Self::Av1Codec(e) => return e.diagnostic(),
            Self::SplitNalus(e) => e.diagnostic_or("codec.invalid_nalu"),
            Self::Io(e) => return e.diagnostic(),
            Self::Wire(e) => return e.diagnostic(),
            Self::OpusCodec(e) => return e.diagnostic(),
            Self::UnsupportedInbandAudio(codec) => {
                reason!(
                    "codec.unsupported_inband_audio",
                    codec = codec.get_codec_name()
                )
            }
        })
    }
}

pub type CodecCommonResult<T> = Result<T, CodecCommonError>;

#[cfg(test)]
mod tests {
    use super::*;
    use codec_h264::errors::H264CodecError;
    use yams_diagnostics::{DiagnosticReport, Value, find_source};

    #[test]
    fn implicit_h264_conversion_exposes_the_cause_to_untyped_reporters() {
        fn parse(line: &mut u32) -> CodecCommonResult<()> {
            *line = line!() + 1;
            Err(H264CodecError::MissingSps { id: 7 })?;
            Ok(())
        }

        let mut line = 0;
        let error = parse(&mut line).unwrap_err();
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "h264.missing_sps");
        assert_eq!(
            report.reason().unwrap().fields()[0].value,
            Value::Unsigned(7)
        );
        assert_eq!(report.reason(), error.diagnostic().as_ref());
        assert_eq!(report.frames()[0].location().line(), line);
        assert!(matches!(
            find_source::<H264CodecError>(&error),
            Some(H264CodecError::MissingSps { id: 7 })
        ));
    }
}
