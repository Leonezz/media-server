use std::num::NonZeroU64;

pub use codec_ac3::Ac3Config;
pub use codec_g711::{G711Config, G711Law};
pub use codec_g722::{G722Config, G722Mode};
pub use codec_mp3::{Mp3Config, MpegVersion};

use crate::{
    FrameType,
    errors::{CodecCommonError, CodecCommonResult},
};
pub mod reader;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodecCommon {
    LinearPCM,
    ADPCM,
    MP3,
    LinearPCMLittleEndian,
    NellyMoser16KHZ,
    NellyMoser8KHZ,
    NellyMoser,
    G711ALawLogarithmicPCM,  // reserved
    G711MULawLogarithmicPCM, // reserved
    AAC,
    Speex,
    MP38KHZ,
    DeviceSpecific,
    AC3,
    EAC3,
    G722,
    OPUS,
    FLAC,
}

impl AudioCodecCommon {
    pub fn get_codec_name(&self) -> &'static str {
        match self {
            Self::LinearPCM => "LinearPCM",
            Self::ADPCM => "ADPCM",
            Self::MP3 => "MP3",
            Self::LinearPCMLittleEndian => "LinearPCMLittleEndian",
            Self::NellyMoser16KHZ => "NellyMoser16KHZ",
            Self::NellyMoser8KHZ => "NellyMoser8KHZ",
            Self::NellyMoser => "NellyMoser",
            Self::G711ALawLogarithmicPCM => "G711ALowLogarithmicPCM",
            Self::G711MULawLogarithmicPCM => "G711MULawLogarithmicPCM",
            Self::AAC => "AAC",
            Self::Speex => "Speex",
            Self::MP38KHZ => "MP38KHZ",
            Self::DeviceSpecific => "DeviceSpecific",
            Self::AC3 => "AC3",
            Self::EAC3 => "EAC3",
            Self::G722 => "G722",
            Self::OPUS => "OPUS",
            Self::FLAC => "FLAC",
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Hash)]
pub enum SampleRate {
    Hz5512,
    Hz7350,
    Hz8000,
    Hz11025,
    Hz12000,
    Hz16000,
    Hz22050,
    Hz24000,
    Hz32000,
    Hz44100,
    Hz48000,
    Hz64000,
    Hz88200,
    Hz96000,
    Custom(u32),
}

impl SampleRate {
    pub const fn as_hz(self) -> u32 {
        match self {
            Self::Hz5512 => 5_512,
            Self::Hz7350 => 7_350,
            Self::Hz8000 => 8_000,
            Self::Hz11025 => 11_025,
            Self::Hz12000 => 12_000,
            Self::Hz16000 => 16_000,
            Self::Hz22050 => 22_050,
            Self::Hz24000 => 24_000,
            Self::Hz32000 => 32_000,
            Self::Hz44100 => 44_100,
            Self::Hz48000 => 48_000,
            Self::Hz64000 => 64_000,
            Self::Hz88200 => 88_200,
            Self::Hz96000 => 96_000,
            Self::Custom(hz) => hz,
        }
    }

    pub const fn from_hz(hz: u32) -> Self {
        match hz {
            5_512 => Self::Hz5512,
            7_350 => Self::Hz7350,
            8_000 => Self::Hz8000,
            11_025 => Self::Hz11025,
            12_000 => Self::Hz12000,
            16_000 => Self::Hz16000,
            22_050 => Self::Hz22050,
            24_000 => Self::Hz24000,
            32_000 => Self::Hz32000,
            44_100 => Self::Hz44100,
            48_000 => Self::Hz48000,
            64_000 => Self::Hz64000,
            88_200 => Self::Hz88200,
            96_000 => Self::Hz96000,
            other => Self::Custom(other),
        }
    }
}

impl From<u32> for SampleRate {
    fn from(hz: u32) -> Self {
        Self::from_hz(hz)
    }
}

impl From<SampleRate> for u32 {
    fn from(rate: SampleRate) -> Self {
        rate.as_hz()
    }
}

type AACSamplingFrequencyIndex = codec_aac::mpeg4_configuration::audio_specific_config::sampling_frequency_index::SamplingFrequencyIndex;
impl TryFrom<AACSamplingFrequencyIndex> for SampleRate {
    type Error = CodecCommonError;
    fn try_from(value: AACSamplingFrequencyIndex) -> Result<Self, Self::Error> {
        match value {
            AACSamplingFrequencyIndex::F96000 => Ok(Self::Hz96000),
            AACSamplingFrequencyIndex::F88200 => Ok(Self::Hz88200),
            AACSamplingFrequencyIndex::F64000 => Ok(Self::Hz64000),
            AACSamplingFrequencyIndex::F48000 => Ok(Self::Hz48000),
            AACSamplingFrequencyIndex::F44100 => Ok(Self::Hz44100),
            AACSamplingFrequencyIndex::F32000 => Ok(Self::Hz32000),
            AACSamplingFrequencyIndex::F24000 => Ok(Self::Hz24000),
            AACSamplingFrequencyIndex::F22050 => Ok(Self::Hz22050),
            AACSamplingFrequencyIndex::F16000 => Ok(Self::Hz16000),
            AACSamplingFrequencyIndex::F12000 => Ok(Self::Hz12000),
            AACSamplingFrequencyIndex::F11025 => Ok(Self::Hz11025),
            AACSamplingFrequencyIndex::F8000 => Ok(Self::Hz8000),
            AACSamplingFrequencyIndex::F7350 => Ok(Self::Hz7350),
            AACSamplingFrequencyIndex::Reserved(v) => {
                Err(CodecCommonError::InvalidSamplingFrequencyIndex(v))
            }
            AACSamplingFrequencyIndex::Escape => {
                Err(CodecCommonError::InvalidSamplingFrequencyIndex(0xF))
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Hash)]
pub enum SampleFormat {
    U8,
    S16,
    S24,
    S32,
    F32,
}

impl SampleFormat {
    pub const fn bit_depth(self) -> u8 {
        match self {
            Self::U8 => 8,
            Self::S16 => 16,
            Self::S24 => 24,
            Self::S32 | Self::F32 => 32,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Hash)]
pub enum ChannelLayout {
    Mono,
    Stereo,
    DualMono {
        lfe: bool,
    },
    MonoLfe,
    StereoLfe,
    ThreeFront {
        lfe: bool,
    },
    StereoRearCenter {
        lfe: bool,
    },
    ThreeFrontRearCenter {
        lfe: bool,
    },
    StereoSidePair {
        lfe: bool,
    },
    ThreeFrontSidePair {
        lfe: bool,
    },
    /// The count alone does not establish the speaker positions.
    Channels(u8),
}

impl ChannelLayout {
    pub const fn count(self) -> u8 {
        match self {
            Self::Mono => 1,
            Self::Stereo => 2,
            Self::DualMono { lfe } => 2 + lfe as u8,
            Self::MonoLfe => 2,
            Self::StereoLfe => 3,
            Self::ThreeFront { lfe } | Self::StereoRearCenter { lfe } => 3 + lfe as u8,
            Self::ThreeFrontRearCenter { lfe } | Self::StereoSidePair { lfe } => 4 + lfe as u8,
            Self::ThreeFrontSidePair { lfe } => 5 + lfe as u8,
            Self::Channels(n) => n,
        }
    }

    pub const fn from_count(channels: u8) -> Self {
        match channels {
            1 => Self::Mono,
            2 => Self::Stereo,
            n => Self::Channels(n),
        }
    }
}

impl std::fmt::Display for ChannelLayout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (name, lfe) = match *self {
            Self::Mono => ("Mono", false),
            Self::Stereo => ("Stereo", false),
            Self::DualMono { lfe } => ("Dual mono", lfe),
            Self::MonoLfe => ("Mono", true),
            Self::StereoLfe => ("Stereo", true),
            Self::ThreeFront { lfe } => ("3/0", lfe),
            Self::StereoRearCenter { lfe } => ("2/1", lfe),
            Self::ThreeFrontRearCenter { lfe } => ("3/1", lfe),
            Self::StereoSidePair { lfe } => ("2/2", lfe),
            Self::ThreeFrontSidePair { lfe } => return write!(f, "5.{} (side)", u8::from(lfe)),
            Self::Channels(n) => return write!(f, "{n} channels"),
        };
        f.write_str(name)?;
        if lfe {
            f.write_str(" + LFE")?;
        }
        Ok(())
    }
}

impl From<&Ac3Config> for ChannelLayout {
    fn from(config: &Ac3Config) -> Self {
        let lfe = config.lfeon();
        match config.acmod() {
            0 => Self::DualMono { lfe },
            1 if lfe => Self::MonoLfe,
            1 => Self::Mono,
            2 if lfe => Self::StereoLfe,
            2 => Self::Stereo,
            3 => Self::ThreeFront { lfe },
            4 => Self::StereoRearCenter { lfe },
            5 => Self::ThreeFrontRearCenter { lfe },
            6 => Self::StereoSidePair { lfe },
            7 => Self::ThreeFrontSidePair { lfe },
            _ => unreachable!("Ac3Config validates the three-bit acmod"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: SampleRate,
    pub sample_format: SampleFormat,
    pub channels: ChannelLayout,
}

impl TryFrom<&codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig>
    for AudioFormat
{
    type Error = CodecCommonError;
    fn try_from(
        value: &codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig,
    ) -> Result<Self, Self::Error> {
        let hz =
            value
                .output_sample_rate()
                .ok_or_else(|| match value.sampling_frequency_index {
                    AACSamplingFrequencyIndex::Reserved(index) => {
                        CodecCommonError::InvalidSamplingFrequencyIndex(index)
                    }
                    AACSamplingFrequencyIndex::Escape if value.sampling_frequency.is_none() => {
                        CodecCommonError::InvalidSamplingFrequencyIndex(0xf)
                    }
                    index => CodecCommonError::InvalidAacClock {
                        core_index: index.into(),
                    },
                })?;
        let sample_rate = SampleRate::from_hz(hz);
        let count = value
            .output_channels()
            .ok_or(CodecCommonError::UnknownAacChannels {
                configuration: value.channel_configuration,
            })?;
        let channels = ChannelLayout::from_count(count);
        Ok(Self {
            sample_rate,
            sample_format: SampleFormat::S16,
            channels,
        })
    }
}

/// The audible part of a sequence of encoded access units, measured
/// in PCM samples per channel from the start of the first unit. Decoders
/// still need the leading samples for priming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPresentation {
    pub skip_samples: u64,
    /// An open-ended edit only identifies priming. Play to the end of the stream.
    pub play_samples: Option<NonZeroU64>,
}

#[derive(Debug, Clone)]
pub struct AudioFrameInfo {
    pub codec_id: AudioCodecCommon,
    pub frame_type: FrameType,
    pub format: AudioFormat,
    pub timestamp_nano: u64,
    /// Presentation duration when explicitly known, e.g. a final packet with padding trimmed.
    /// Otherwise the codec packet duration or the next timestamp determines the end.
    pub duration_nano: Option<NonZeroU64>,
    /// Present only on the first packet of a sequence with an explicit trim.
    pub presentation: Option<AudioPresentation>,
    pub ingested_at: std::time::Instant,
}

impl AudioFrameInfo {
    pub fn new(
        codec_id: AudioCodecCommon,
        frame_type: FrameType,
        sample_rate: SampleRate,
        sample_format: SampleFormat,
        channels: ChannelLayout,
        timestamp_nano: u64,
    ) -> Self {
        Self {
            codec_id,
            frame_type,
            format: AudioFormat {
                sample_rate,
                sample_format,
                channels,
            },
            timestamp_nano,
            duration_nano: None,
            presentation: None,
            ingested_at: std::time::Instant::now(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpusConfig {
    pub sample_rate: SampleRate,
    pub channels: ChannelLayout,
    pub pre_skip: u16,
    pub output_gain: codec_opus::head::Q7_8Db,
    pub channel_mapping: Option<codec_opus::head::OpusChannelMapping>,
    pub inband_fec: bool,
    pub dtx: bool,
}

impl Default for OpusConfig {
    fn default() -> Self {
        Self {
            sample_rate: SampleRate::Hz48000,
            channels: ChannelLayout::Stereo,
            pre_skip: codec_opus::head::DEFAULT_OPUS_PRE_SKIP,
            output_gain: codec_opus::head::Q7_8Db::UNITY,
            channel_mapping: None,
            inband_fec: true,
            dtx: false,
        }
    }
}

impl OpusConfig {
    /// Convert this [`OpusConfig`] into a normative RFC 7845 §5.1 [`codec_opus::head::OpusHead`].
    pub fn to_opus_head(&self) -> CodecCommonResult<codec_opus::head::OpusHead> {
        let ch = self.channels.count();
        let mut head = if let Some(mapping) = &self.channel_mapping {
            let output_channel_count = std::num::NonZeroU8::new(ch)
                .ok_or(codec_opus::errors::OpusCodecError::InvalidChannelCount(0))?;
            codec_opus::head::OpusHead {
                version: codec_opus::head::OpusHeadVersion::V1,
                output_channel_count,
                pre_skip: self.pre_skip,
                input_sample_rate: std::num::NonZeroU32::new(self.sample_rate.as_hz()),
                output_gain: self.output_gain,
                channel_mapping: mapping.clone(),
            }
        } else {
            codec_opus::head::OpusHead::with_channels_and_sample_rate(
                ch,
                self.sample_rate.as_hz(),
                self.pre_skip,
            )?
        };
        head.output_gain = self.output_gain;
        head.validate()?;
        Ok(head)
    }

    /// Construct an [`OpusConfig`] from an RFC 7845 §5.1 [`codec_opus::head::OpusHead`].
    ///
    /// Per RFC 7587 / RFC 7845, Opus always decodes at the canonical 48 kHz clock rate even when
    /// `input_sample_rate` is `None` (`0`, unspecified) or records a lower original capture rate.
    pub fn from_opus_head(head: &codec_opus::head::OpusHead) -> Self {
        let sample_rate = head
            .input_sample_rate
            .map_or(SampleRate::Hz48000, |nz| SampleRate::from_hz(nz.get()));
        let channel_mapping = match &head.channel_mapping {
            codec_opus::head::OpusChannelMapping::Family0 => None,
            other => Some(other.clone()),
        };
        Self {
            sample_rate,
            channels: ChannelLayout::from_count(head.output_channel_count.get()),
            pre_skip: head.pre_skip,
            output_gain: head.output_gain,
            channel_mapping,
            inband_fec: true,
            dtx: false,
        }
    }

    /// Returns `true` when an out-of-band `OpusHead` descriptor carries non-default metadata
    /// (multichannel mapping `family != 0`, non-zero `output_gain`, or custom `pre_skip`).
    pub fn requires_extradata(&self) -> bool {
        self.channels.count() > 2
            || self.channel_mapping.is_some()
            || !self.output_gain.is_zero()
            || (self.pre_skip != 0 && self.pre_skip != codec_opus::head::DEFAULT_OPUS_PRE_SKIP)
    }
}

impl From<codec_opus::head::OpusHead> for OpusConfig {
    fn from(head: codec_opus::head::OpusHead) -> Self {
        Self::from_opus_head(&head)
    }
}

impl From<codec_opus::head::OpusHead> for AudioConfig {
    fn from(head: codec_opus::head::OpusHead) -> Self {
        Self::Opus(OpusConfig::from_opus_head(&head))
    }
}

/// Effective audio configuration shared across transports. The output adapter
/// chooses the concrete record to encode, if the destination needs one.
#[derive(Debug, Clone)]
pub enum AudioConfig {
    AAC(Box<codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig>),
    Opus(OpusConfig),
    Mp3(Mp3Config),
    Ac3(Ac3Config),
    G711(G711Config),
    G722(G722Config),
}

impl AudioConfig {
    /// Only self-describing formats with a fixed number of samples per frame.
    /// AAC depends on its object type and extensions. Opus uses the packet TOC.
    pub fn fixed_frame_samples(&self) -> Option<u32> {
        match self {
            Self::Mp3(cfg) => Some(cfg.samples_per_frame()),
            Self::Ac3(cfg) => Some(cfg.samples_per_frame()),
            Self::AAC(_) | Self::Opus(_) | Self::G711(_) | Self::G722(_) => None,
        }
    }

    /// A cached sample must also match the initialization record used on replay.
    /// AC-3 bit rate and bitstream mode are carried by dac3 even when decoding
    /// can continue without a reset. MP3 bitrate and padding are per frame.
    pub fn same_stream_config(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ac3(a), Self::Ac3(b)) => a == b,
            _ => self.same_decoder_config(other),
        }
    }

    /// Compare decoder input, including AAC extensions that are absent from AudioFormat.
    pub fn same_decoder_config(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Opus(a), Self::Opus(b)) => a == b,
            (Self::Mp3(a), Self::Mp3(b)) => a == b,
            (Self::Ac3(a), Self::Ac3(b)) => a.same_decoder_config(b),
            (Self::G711(a), Self::G711(b)) => a == b,
            (Self::G722(a), Self::G722(b)) => a == b,
            (Self::AAC(a), Self::AAC(b)) => {
                matches!((a.to_bytes(), b.to_bytes()), (Ok(a), Ok(b)) if a == b)
            }
            _ => false,
        }
    }

    pub fn audio_format(&self) -> CodecCommonResult<AudioFormat> {
        match self {
            Self::AAC(config) => config.as_ref().try_into(),
            // RFC 7845 §5.1.1. The original capture rate in OpusHead or
            // dOps is informational. Pre-skip and decoded PCM use 48 kHz.
            Self::Opus(config) => Ok(AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: config.channels,
            }),
            Self::Mp3(config) => Ok(AudioFormat {
                sample_rate: SampleRate::from_hz(config.sample_rate()),
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::from_count(config.channels()),
            }),
            Self::Ac3(config) => Ok(AudioFormat {
                sample_rate: SampleRate::from_hz(config.sample_rate()),
                sample_format: SampleFormat::S16,
                channels: config.into(),
            }),
            Self::G711(config) => Ok(AudioFormat {
                sample_rate: SampleRate::from_hz(config.sample_rate()),
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::from_count(config.channels()),
            }),
            Self::G722(_) => Ok(AudioFormat {
                sample_rate: SampleRate::Hz16000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Mono,
            }),
        }
    }
}

impl From<codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig>
    for AudioConfig
{
    fn from(
        value: codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig,
    ) -> Self {
        Self::AAC(Box::new(value))
    }
}

impl From<OpusConfig> for AudioConfig {
    fn from(value: OpusConfig) -> Self {
        Self::Opus(value)
    }
}

impl From<&AudioConfig> for AudioCodecCommon {
    fn from(value: &AudioConfig) -> Self {
        match value {
            AudioConfig::AAC(_) => Self::AAC,
            AudioConfig::Opus(_) => Self::OPUS,
            AudioConfig::Mp3(_) => Self::MP3,
            AudioConfig::Ac3(_) => Self::AC3,
            AudioConfig::G711(cfg) => match cfg.law() {
                G711Law::MuLaw => Self::G711MULawLogarithmicPCM,
                G711Law::ALaw => Self::G711ALawLogarithmicPCM,
            },
            AudioConfig::G722(_) => Self::G722,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sample_rate_roundtrip() {
        assert_eq!(SampleRate::Hz48000.as_hz(), 48_000);
        assert_eq!(SampleRate::from_hz(48_000), SampleRate::Hz48000);
        assert_eq!(SampleRate::from_hz(44_100), SampleRate::Hz44100);
        assert_eq!(SampleRate::from_hz(192_000), SampleRate::Custom(192_000));
        assert_eq!(SampleRate::Custom(192_000).as_hz(), 192_000);
    }

    #[test]
    fn test_aac_sampling_frequency_preserves_precision() {
        assert_eq!(
            SampleRate::try_from(AACSamplingFrequencyIndex::F48000).unwrap(),
            SampleRate::Hz48000
        );
        assert_eq!(
            SampleRate::try_from(AACSamplingFrequencyIndex::F96000).unwrap(),
            SampleRate::Hz96000
        );
        assert_eq!(
            SampleRate::try_from(AACSamplingFrequencyIndex::F8000).unwrap(),
            SampleRate::Hz8000
        );
    }

    #[test]
    fn signalled_aac_clock_is_independent_of_lc_decoder_support() {
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;

        for (raw, hz) in [
            // SBR with a 7,350 Hz core and an explicit 14,700 Hz extension.
            (&[0x2e, 0x17, 0x80, 0x1c, 0xb6, 0x08, 0][..], 14_700),
            // The GA core depends on another coder. Its SBR clock is still known.
            (&[0x2b, 0x11, 0x89, 0, 0], 48_000),
            // AAC-LC with a trailing sync extension carrying the SBR rate.
            (&[0x13, 0x10, 0x56, 0xe5, 0x98], 48_000),
        ] {
            let asc = AudioSpecificConfig::parse(raw).unwrap();
            assert_eq!(AudioFormat::try_from(&asc).unwrap().sample_rate.as_hz(), hz);
            assert_eq!(asc.output_samples_per_frame(), Some(2_048));
        }
    }

    #[test]
    fn invalid_sbr_clocks_do_not_fall_back_to_the_core() {
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
        use yams_diagnostics::Diagnostic;

        let mut asc = AudioSpecificConfig::parse(&[0x2b, 0x11, 0x88, 0]).unwrap();
        for (index, frequency) in [
            (None, None),
            (Some(AACSamplingFrequencyIndex::Escape), None),
            (Some(AACSamplingFrequencyIndex::Escape), Some(0)),
            (Some(AACSamplingFrequencyIndex::Reserved(13)), None),
            (Some(AACSamplingFrequencyIndex::F44100), None),
        ] {
            asc.extension_sampling_frequency_index = index;
            asc.extension_sampling_frequency = frequency;
            assert_eq!(asc.output_samples_per_frame(), None);
            let error = AudioFormat::try_from(&asc).unwrap_err();
            assert!(matches!(
                error,
                CodecCommonError::InvalidAacClock { core_index: 6 }
            ));
            assert_eq!(error.diagnostic().unwrap().code(), "aac.invalid_clock");
        }
    }

    #[test]
    fn aac_format_reports_the_signalled_output_instead_of_the_core() {
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
        for raw in [[0x2b, 0x11, 0x88, 0], [0xeb, 0x09, 0x88, 0]] {
            let asc = AudioSpecificConfig::parse(&raw).unwrap();
            let fmt = AudioFormat::try_from(&asc).unwrap();
            assert_eq!(fmt.sample_rate, SampleRate::Hz48000);
            assert_eq!(fmt.channels, ChannelLayout::Stereo);
        }
    }

    #[test]
    fn aac_requires_an_established_core_channel_count() {
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
        use yams_diagnostics::Diagnostic;

        let mono = AudioSpecificConfig::parse(&[0x11, 0x80, 4, 0xc4, 0, 0, 0, 0]).unwrap();
        assert_eq!(
            AudioFormat::try_from(&mono).unwrap().channels,
            ChannelLayout::Mono
        );
        for raw in [&[0x11, 0x80, 4, 0xc0, 0, 0, 0, 0][..], &[0x11, 0xc0]] {
            let config = AudioSpecificConfig::parse(raw).unwrap();
            let error = AudioConfig::from(config).audio_format().unwrap_err();
            assert!(matches!(error, CodecCommonError::UnknownAacChannels { .. }));
            assert_eq!(
                error.diagnostic().unwrap().code(),
                "aac.channel_configuration"
            );
        }
    }

    #[test]
    fn opus_input_rate_is_preserved_independently_of_the_pcm_clock() {
        let head =
            codec_opus::head::OpusHead::with_channels_and_sample_rate(6, 44_100, 312).unwrap();
        let config = OpusConfig::from_opus_head(&head);
        assert_eq!(config.to_opus_head().unwrap(), head);
        let format = AudioConfig::Opus(config).audio_format().unwrap();
        assert_eq!(format.sample_rate, SampleRate::Hz48000);
        assert_eq!(format.channels.count(), 6);
    }

    #[test]
    fn test_channel_layout_and_opus_config() {
        assert_eq!(ChannelLayout::from_count(1), ChannelLayout::Mono);
        assert_eq!(ChannelLayout::from_count(2), ChannelLayout::Stereo);
        assert_eq!(ChannelLayout::from_count(6), ChannelLayout::Channels(6));
        assert_eq!(ChannelLayout::Channels(6).count(), 6);

        let config = OpusConfig::default();
        let head = config.to_opus_head().unwrap();
        let opus = AudioConfig::Opus(config);
        assert_eq!(AudioCodecCommon::from(&opus), AudioCodecCommon::OPUS);
        let fmt = opus.audio_format().unwrap();
        assert_eq!(fmt.sample_rate, SampleRate::Hz48000);
        assert_eq!(fmt.channels, ChannelLayout::Stereo);
        assert_eq!(fmt.sample_format.bit_depth(), 16);

        let raw = wire_codec::WireEncode::encode_to_bytes(&head).unwrap();
        assert_eq!(&raw[..8], b"OpusHead");
        let parsed = AudioConfig::decode_opus_head(&raw).unwrap();
        assert!(opus.same_decoder_config(&parsed));
    }

    #[test]
    fn ac3_speaker_identity_is_more_than_a_channel_count() {
        for (mode, count) in [2, 1, 2, 3, 3, 4, 4, 5].into_iter().enumerate() {
            for lfe in [false, true] {
                let cfg = Ac3Config::try_new(0, 8, 0, mode as u8, lfe, 10).unwrap();
                let layout = ChannelLayout::from(&cfg);
                assert_eq!(layout.count(), count + u8::from(lfe));
                assert_eq!(layout.count(), cfg.channels());
            }
        }
        let config = |mode| AudioConfig::Ac3(Ac3Config::try_new(0, 8, 0, mode, false, 10).unwrap());
        assert!(!config(0).same_decoder_config(&config(2)));
        assert_ne!(
            config(3).audio_format().unwrap(),
            config(4).audio_format().unwrap()
        );
        assert_eq!(config(7).fixed_frame_samples(), Some(1536));
        let new_rate = AudioConfig::Ac3(Ac3Config::try_new(0, 8, 0, 7, false, 12).unwrap());
        assert!(config(7).same_decoder_config(&new_rate));
        assert!(!config(7).same_stream_config(&new_rate));
    }
}
