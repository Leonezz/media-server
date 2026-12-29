pub mod reader;
pub mod writer;

use codec_common::{
    FrameType,
    audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
};

use wire_codec::{InspectLabel, WireSchema};

use crate::errors::FLVError;

use super::enhanced::ex_audio::ex_audio_header::ExAudioTagHeader;

///
/// Format of SoundData, the following values are defined
/// 0 = Linear PCM, platform endian
/// 1 = ADPCM
/// 2 = MP3
/// 3 = Linear PCM, little endian
/// 4 = Nellymoser 16 kHz mono
/// 5 = Nellymoser 8 kHz mono
/// 6 = Nellymoser
/// 7 = G.711 A-Law logarithmic PCM
/// 8 = G.711 mu-Law logarithmic PCM
/// 9 = reserved
/// 10 = AAC
/// 11 = Speex
/// 14 = MP3 8 kHz
/// 15 = Device-specific sound
/// Formats 7, 8, 14, and 15 are reserved
#[repr(u8)]
#[derive(Debug, PartialEq, Eq, Clone, Copy, Default, InspectLabel)]
#[inspect(table = "flv.sound_format", spec = media_standards::FLV_10_1, clause = "Annex E.4.2.1")]
pub enum SoundFormat {
    /// Uncompressed linear PCM, platform endian.
    LinearPCM = 0,
    /// Adaptive Differential Pulse-Code Modulation (ADPCM).
    ADPCM = 1,
    /// MPEG-1/2 Audio Layer III (MP3).
    MP3 = 2,
    /// Uncompressed linear PCM, little endian.
    LinearPCMLittleEndian = 3,
    /// Nellymoser 16 kHz mono.
    NellyMoser16KHZ = 4,
    /// Nellymoser 8 kHz mono.
    NellyMoser8KHZ = 5,
    /// Nellymoser audio.
    NellyMoser = 6,
    /// G.711 A-law logarithmic PCM, reserved in FLV 10.1.
    #[inspect(status = reserved)]
    G711ALawLogarithmicPCM = 7,
    /// G.711 mu-law logarithmic PCM, reserved in FLV 10.1.
    #[inspect(status = reserved)]
    G711MULawLogarithmicPCM = 8,
    /// Advanced Audio Coding (AAC); requires an AACPacketType byte.
    #[default]
    AAC = 10,
    /// Speex speech audio.
    Speex = 11,
    /// MP3 at 8 kHz, reserved in FLV 10.1.
    #[inspect(status = reserved)]
    MP38KHZ = 14,
    /// Device-specific sound, reserved in FLV 10.1.
    #[inspect(status = reserved)]
    DeviceSpecific = 15,
}

impl From<SoundFormat> for u8 {
    fn from(value: SoundFormat) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for SoundFormat {
    type Error = FLVError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::LinearPCM),
            1 => Ok(Self::ADPCM),
            2 => Ok(Self::MP3),
            3 => Ok(Self::LinearPCMLittleEndian),
            4 => Ok(Self::NellyMoser16KHZ),
            5 => Ok(Self::NellyMoser8KHZ),
            6 => Ok(Self::NellyMoser),
            7 => Ok(Self::G711ALawLogarithmicPCM),
            8 => Ok(Self::G711MULawLogarithmicPCM),
            10 => Ok(Self::AAC),
            11 => Ok(Self::Speex),
            14 => Ok(Self::MP38KHZ),
            15 => Ok(Self::DeviceSpecific),
            _ => Err(FLVError::UnknownAudioSoundFormat(value)),
        }
    }
}

///
/// Sampling rate. The following values are defined:
/// 0 = 5.5 kHz
/// 1 = 11 kHz
/// 2 = 22 kHz
/// 3 = 44 kHz
#[repr(u8)]
#[derive(Debug, PartialEq, Eq, Clone, Copy, Default, InspectLabel)]
#[inspect(table = "flv.sound_rate", spec = media_standards::FLV_10_1, clause = "Annex E.4.2.1")]
pub enum SoundRate {
    /// 5.5 kHz nominal sampling rate.
    KHZ5D5 = 0,
    /// 11 kHz nominal sampling rate.
    KHZ11 = 1,
    /// 22 kHz nominal sampling rate.
    KHZ22 = 2,
    /// 44 kHz nominal sampling rate (mandatory nominal value for AAC).
    #[default]
    KHZ44 = 3,
}

impl From<SampleRate> for SoundRate {
    fn from(value: SampleRate) -> Self {
        match value.as_hz() {
            ..8_000 => Self::KHZ5D5,
            8_000..16_000 => Self::KHZ11,
            16_000..32_000 => Self::KHZ22,
            32_000.. => Self::KHZ44,
        }
    }
}

impl From<SoundRate> for SampleRate {
    fn from(value: SoundRate) -> Self {
        match value {
            SoundRate::KHZ5D5 => Self::Hz5512,
            SoundRate::KHZ11 => Self::Hz11025,
            SoundRate::KHZ22 => Self::Hz22050,
            SoundRate::KHZ44 => Self::Hz44100,
        }
    }
}

impl From<SoundRate> for u8 {
    fn from(value: SoundRate) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for SoundRate {
    type Error = FLVError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::KHZ5D5),
            1 => Ok(Self::KHZ11),
            2 => Ok(Self::KHZ22),
            3 => Ok(Self::KHZ44),
            _ => Err(FLVError::UnknownAudioSoundRate(value)),
        }
    }
}

///
/// Size of each audio sample.
/// This parameter only pertains to uncompressed formats.
/// Compressed formats always decode to 16 bits internally.
/// 0 = 8-bit samples
/// 1 = 16-bit samples
#[repr(u8)]
#[derive(Debug, PartialEq, Eq, Clone, Copy, Default, InspectLabel)]
#[inspect(table = "flv.sound_size", spec = media_standards::FLV_10_1, clause = "Annex E.4.2.1")]
pub enum SoundSize {
    /// 8-bit uncompressed audio samples.
    Bit8 = 0,
    /// 16-bit uncompressed audio samples.
    #[default]
    Bit16 = 1,
}

impl From<SoundSize> for SampleFormat {
    fn from(value: SoundSize) -> Self {
        match value {
            SoundSize::Bit16 => Self::S16,
            SoundSize::Bit8 => Self::U8,
        }
    }
}

impl From<SampleFormat> for SoundSize {
    fn from(value: SampleFormat) -> Self {
        match value {
            SampleFormat::U8 => Self::Bit8,
            SampleFormat::S16 | SampleFormat::S24 | SampleFormat::S32 | SampleFormat::F32 => {
                Self::Bit16
            }
        }
    }
}

impl From<SoundSize> for u8 {
    fn from(value: SoundSize) -> Self {
        value as u8
    }
}

impl From<u8> for SoundSize {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Bit8,
            _ => Self::Bit16,
        }
    }
}

///
/// Mono or stereo sound
/// 0 = Mono sound
/// 1 = Stereo sound
#[repr(u8)]
#[derive(Debug, PartialEq, Eq, Clone, Copy, Default, InspectLabel)]
#[inspect(table = "flv.sound_type", spec = media_standards::FLV_10_1, clause = "Annex E.4.2.1")]
pub enum SoundType {
    /// Mono (single-channel) audio.
    Mono = 0,
    /// Stereo (two-channel) audio (mandatory nominal value for AAC).
    #[default]
    Stereo = 1,
}

impl From<SoundType> for ChannelLayout {
    fn from(value: SoundType) -> Self {
        match value {
            SoundType::Mono => Self::Mono,
            SoundType::Stereo => Self::Stereo,
        }
    }
}

impl From<ChannelLayout> for SoundType {
    fn from(value: ChannelLayout) -> Self {
        if value.count() == 1 {
            Self::Mono
        } else {
            Self::Stereo
        }
    }
}

impl From<SoundType> for u8 {
    fn from(value: SoundType) -> Self {
        value as u8
    }
}

impl From<u8> for SoundType {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Mono,
            _ => Self::Stereo,
        }
    }
}

///
/// IF SoundFormat == 10
/// The following values are defined:
/// 0 = AAC sequence header
/// 1 = AAC raw
#[repr(u8)]
#[derive(Debug, PartialEq, Eq, Clone, Copy, InspectLabel)]
#[inspect(table = "flv.aac_packet_type", spec = media_standards::FLV_10_1, clause = "Annex E.4.2.1")]
pub enum AACPacketType {
    /// Decoder configuration for subsequent AAC packets.
    AACSequenceHeader = 0,
    /// Raw AAC data following the audio tag header.
    AACRaw = 1,
}

impl From<AACPacketType> for u8 {
    fn from(value: AACPacketType) -> Self {
        value as u8
    }
}

impl From<u8> for AACPacketType {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::AACSequenceHeader,
            _ => Self::AACRaw,
        }
    }
}

/// Legacy FLV audio tag header preceding legacy sound data.
#[derive(Debug, Clone, Copy, Default, WireSchema)]
#[wire(name = "legacy_audio_tag_header", spec = media_standards::FLV_10_1, syntax = "Annex E.4.2.1")]
#[wire_scope(
    flags,
    doc = "Packed audio descriptor byte carrying SoundFormat, SoundRate, SoundSize, and SoundType."
)]
pub struct LegacyAudioTagHeader {
    /// 4-bit legacy audio codec identifier. FLV 10.1 reserves code 9.
    #[wire(values = SoundFormat)]
    pub sound_format: SoundFormat,
    /// Nominal sampling rate code. AAC should signal 3 (44 kHz) and carries the actual rate in its bitstream.
    #[wire(values = SoundRate)]
    pub sound_rate: SoundRate,
    /// 1-bit uncompressed sample bit depth indicator (0 = 8-bit, 1 = 16-bit).
    #[wire(values = SoundSize)]
    pub sound_size: SoundSize,
    /// Mono (0) or stereo (1). AAC should signal 1 and carries the actual channel count in its bitstream.
    #[wire(values = SoundType)]
    pub sound_type: SoundType,
    /// AAC packet subtype present only when SoundFormat is 10 (AAC).
    #[wire(values = AACPacketType)]
    pub aac_packet_type: Option<AACPacketType>,
}

impl LegacyAudioTagHeader {
    #[inline]
    pub const fn encoded_len(&self) -> usize {
        if matches!(self.sound_format, SoundFormat::AAC) && self.aac_packet_type.is_some() {
            2
        } else {
            1
        }
    }
}

impl TryFrom<&AudioFrameInfo> for LegacyAudioTagHeader {
    type Error = FLVError;
    fn try_from(value: &AudioFrameInfo) -> Result<Self, Self::Error> {
        Ok(Self {
            sound_format: value.codec_id.try_into()?,
            sound_rate: value.format.sample_rate.into(),
            sound_size: value.format.sample_format.into(),
            sound_type: value.format.channels.into(),
            aac_packet_type: if value.codec_id != AudioCodecCommon::AAC {
                None
            } else if value.frame_type == FrameType::SequenceStart {
                Some(AACPacketType::AACSequenceHeader)
            } else {
                Some(AACPacketType::AACRaw)
            },
        })
    }
}

impl LegacyAudioTagHeader {
    #[inline]
    pub fn get_sound_format(&self) -> SoundFormat {
        self.sound_format
    }

    #[inline]
    pub fn get_sound_rate(&self) -> SoundRate {
        self.sound_rate
    }

    #[inline]
    pub fn get_sound_size(&self) -> SoundSize {
        self.sound_size
    }

    #[inline]
    pub fn get_sound_type(&self) -> SoundType {
        self.sound_type
    }

    #[inline]
    pub fn get_aac_packet_type(&self) -> Option<AACPacketType> {
        self.aac_packet_type
    }

    #[inline]
    pub fn is_aac(&self) -> bool {
        self.sound_format == SoundFormat::AAC
    }

    #[inline]
    pub fn is_aac_sequence_header(&self) -> bool {
        match self.aac_packet_type {
            None => false,
            Some(packet_type) => packet_type == AACPacketType::AACSequenceHeader,
        }
    }

    #[inline]
    pub fn is_aac_raw(&self) -> bool {
        match self.aac_packet_type {
            None => false,
            Some(packet_type) => packet_type == AACPacketType::AACRaw,
        }
    }

    #[inline]
    pub fn is_sequence_header(&self) -> bool {
        if self.is_aac() {
            return self.is_aac_sequence_header();
        }

        // TODO - more codecs
        false
    }
}

/// FLV audio tag header dispatching between legacy SoundFormat flags and Enhanced RTMP v2 ExAudioTagHeader.
#[derive(Debug, WireSchema)]
#[wire(
    name = "audio_tag_header",
    spec = media_standards::FLV_10_1,
    syntax = "Annex E.4.2.1",
    reference(spec = media_standards::ENHANCED_RTMP_V2, role = syntax)
)]
#[wire_transient(
    enhanced,
    domain = Structure,
    direct_only,
    doc = "Enhanced RTMP v2 extended audio tag header entered when SoundFormat equals 9.",
    reference(spec = media_standards::ENHANCED_RTMP_V2, role = syntax)
)]
pub enum AudioTagHeader {
    Legacy(LegacyAudioTagHeader),
    Enhanced(ExAudioTagHeader),
}
