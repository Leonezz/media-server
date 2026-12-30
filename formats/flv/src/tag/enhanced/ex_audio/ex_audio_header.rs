use std::collections::HashMap;

use bytes::Bytes;
use codec_common::FrameType;
use wire_codec::{InspectLabel, WireSchema};

use crate::{
    errors::FLVError,
    tag::{
        audio_tag_header::{self, AACPacketType},
        enhanced::{AvMultiTrackType, ModExSize},
    },
};

/// Enhanced RTMP v2 4-bit audio packet type discriminator.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, InspectLabel)]
#[inspect(table = "flv.ex_audio_packet_type", spec = media_standards::ENHANCED_RTMP_V2)]
pub enum AudioPacketType {
    /// Codec-specific decoder configuration record starting an audio sequence.
    #[default]
    SequenceStart = 0,
    /// Coded audio frames for the signaled FourCC codec.
    CodedFrames = 1,
    /// End of the current audio sequence.
    SequenceEnd = 2,
    // 3 - reserved,
    /// Explicit multichannel speaker layout configuration payload.
    MultichannelConfig = 4,
    /// Multitrack audio container carrying one or more identified audio tracks.
    MultiTrack = 5,
    // 6 - reserved

    // ModEx is a special signal within the AudioPacketType enum that
    // serves to both modify and extend the behavior of the current packet.
    // When this signal is encountered, it indicates the presence of
    // additional modifiers or extensions, requiring further processing to
    // adjust or augment the packet's functionality. ModEx can be used to
    // introduce new capabilities or modify existing ones, such as
    // enabling support for high-precision timestamps or other advanced
    // features that enhance the base packet structure.
    /// Packet modifier/extension prefix preceding the inner audio packet type.
    ModEx = 7,
}

impl TryFrom<AudioPacketType> for FrameType {
    type Error = FLVError;
    fn try_from(value: AudioPacketType) -> Result<Self, Self::Error> {
        match value {
            AudioPacketType::CodedFrames => Ok(Self::CodedFrames),
            AudioPacketType::SequenceEnd => Ok(Self::SequenceEnd),
            AudioPacketType::SequenceStart => Ok(Self::SequenceStart),
            _ => Err(FLVError::UnknownAudioPacketType(255)),
        }
    }
}

impl TryFrom<FrameType> for AudioPacketType {
    type Error = FLVError;
    fn try_from(value: FrameType) -> Result<Self, Self::Error> {
        match value {
            FrameType::SequenceStart => Ok(Self::SequenceStart),
            FrameType::CodedFrames => Ok(Self::CodedFrames),
            FrameType::SequenceEnd => Ok(Self::SequenceEnd),
            _ => Err(FLVError::UnknownAudioPacketType(255)),
        }
    }
}

impl From<AudioPacketType> for u8 {
    fn from(value: AudioPacketType) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for AudioPacketType {
    type Error = FLVError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::SequenceStart),
            1 => Ok(Self::CodedFrames),
            2 => Ok(Self::SequenceEnd),
            4 => Ok(Self::MultichannelConfig),
            5 => Ok(Self::MultiTrack),
            7 => Ok(Self::ModEx),
            _ => Err(FLVError::UnknownAudioPacketType(value)),
        }
    }
}

impl From<audio_tag_header::AACPacketType> for AudioPacketType {
    fn from(value: audio_tag_header::AACPacketType) -> Self {
        match value {
            AACPacketType::AACSequenceHeader => Self::SequenceStart,
            AACPacketType::AACRaw => Self::CodedFrames,
        }
    }
}

impl TryInto<audio_tag_header::AACPacketType> for AudioPacketType {
    type Error = FLVError;
    fn try_into(self) -> Result<audio_tag_header::AACPacketType, Self::Error> {
        match self {
            Self::SequenceStart => Ok(audio_tag_header::AACPacketType::AACSequenceHeader),
            Self::CodedFrames => Ok(audio_tag_header::AACPacketType::AACRaw),
            _ => Err(FLVError::UnknownAudioPacketType(255)),
        }
    }
}

/// Enhanced RTMP v2 4-bit audio packet modifier/extension type.
#[repr(u8)]
#[derive(Debug, InspectLabel)]
#[inspect(table = "flv.ex_audio_mod_ex_type", spec = media_standards::ENHANCED_RTMP_V2)]
pub enum AudioPacketModExType {
    /// 24-bit unsigned nanosecond offset added to the tag millisecond timestamp.
    TimestampOffsetNano = 0,
}

impl From<AudioPacketModExType> for u8 {
    fn from(value: AudioPacketModExType) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for AudioPacketModExType {
    type Error = FLVError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::TimestampOffsetNano),
            _ => Err(FLVError::UnknownAudioPacketModExType(value)),
        }
    }
}

/// Valid FOURCC values for signaling support of audio codecs
/// in the enhanced FourCC pipeline. In this context, support
/// for a FourCC codec MUST be signaled via the enhanced
/// "connect" command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "flv.ex_audio_fourcc", spec = media_standards::ENHANCED_RTMP_V2)]
pub enum AudioFourCC {
    /// Dolby Digital (AC-3) audio (`ac-3`).
    #[inspect(value = 0x6163_2d33)]
    AC3,
    /// Dolby Digital Plus (Enhanced AC-3) audio (`ec-3`).
    #[inspect(value = 0x6563_2d33)]
    EAC3,
    /// Opus audio (`Opus`).
    #[inspect(value = 0x4f70_7573)]
    OPUS,
    /// MPEG-1/2 Audio Layer III (`.mp3`).
    #[inspect(value = 0x2e6d_7033)]
    MP3,
    /// Free Lossless Audio Codec (`fLaC`).
    #[inspect(value = 0x664c_6143)]
    FLAC,
    /// Advanced Audio Coding (`mp4a`; Main, LC, and HE/SBR profiles).
    #[inspect(value = 0x6d70_3461)]
    AAC,
}

pub mod audio_four_cc_value {
    use crate::tag::enhanced::make_four_cc;

    pub const AC3_VALUE: u32 = make_four_cc("ac-3");
    pub const EAC3_VALUE: u32 = make_four_cc("ec-3");
    pub const OPUS_VALUE: u32 = make_four_cc("Opus");
    pub const MP3_VALUE: u32 = make_four_cc(".mp3");
    pub const FLAC_VALUE: u32 = make_four_cc("fLaC");
    pub const AAC_VALUE: u32 = make_four_cc("mp4a");
}

impl From<AudioFourCC> for u32 {
    fn from(value: AudioFourCC) -> Self {
        match value {
            AudioFourCC::AC3 => audio_four_cc_value::AC3_VALUE,
            AudioFourCC::EAC3 => audio_four_cc_value::EAC3_VALUE,
            AudioFourCC::OPUS => audio_four_cc_value::OPUS_VALUE,
            AudioFourCC::MP3 => audio_four_cc_value::MP3_VALUE,
            AudioFourCC::FLAC => audio_four_cc_value::FLAC_VALUE,
            AudioFourCC::AAC => audio_four_cc_value::AAC_VALUE,
        }
    }
}

impl TryFrom<u32> for AudioFourCC {
    type Error = FLVError;
    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            audio_four_cc_value::AC3_VALUE => Ok(Self::AC3),
            audio_four_cc_value::EAC3_VALUE => Ok(Self::EAC3),
            audio_four_cc_value::OPUS_VALUE => Ok(Self::OPUS),
            audio_four_cc_value::MP3_VALUE => Ok(Self::MP3),
            audio_four_cc_value::FLAC_VALUE => Ok(Self::FLAC),
            audio_four_cc_value::AAC_VALUE => Ok(Self::AAC),
            _ => Err(FLVError::UnknownFourCC(format!(
                "got unknown fourcc for audio codec: {}",
                value
            ))),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AudioModEx {
    pub timestamp_nano: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct AudioTrackInfo {
    pub codec: AudioFourCC,
    /// Per-track payload slice when `track_type` is `ManyTracks` or `ManyTracksManyCodecs`.
    /// `None` in non-multitrack and `OneTrack` modes where the payload resides in `FLVTagBody::Audio.body`.
    pub payload: Option<Bytes>,
}

/// Enhanced RTMP v2 extended audio tag header (`ExAudioTagHeader`).
#[derive(Debug, Clone, Default, WireSchema)]
#[wire(
    name = "ex_audio_tag_header",
    reference(spec = media_standards::ENHANCED_RTMP_V2, role = syntax)
)]
#[wire_scope(
    flags,
    doc = "Packed 1-byte header or ModEx tail carrying two 4-bit nibbles (SoundFormat or ModExType in bits 7..4, AudioPacketType in bits 3..0)."
)]
#[wire_transient(
    sound_format,
    domain = Fixed,
    doc = "4-bit SoundFormat sentinel selecting the Enhanced RTMP v2 extended audio header.",
    note = "Must equal 9 (SoundFormat::ExHeader)."
)]
#[wire_scope(
    mod_ex,
    doc = "Packet modifier/extension envelope preceding the next AudioPacketType."
)]
#[wire_transient(
    mod_ex_data_size,
    values = ModExSize,
    doc = "Modifier payload byte length minus 1; 255 indicates a 16-bit extended length follows.",
    note = "Encoded as payload byte length minus 1; TimestampOffsetNano uses 2 (3 bytes) or 255 with extended value 2."
)]
#[wire_transient(
    mod_ex_data_size_extended,
    domain = Numeric,
    doc = "16-bit modifier payload byte length minus 1 present only when mod_ex_data_size is 255.",
    note = "Encoded as payload byte length minus 1."
)]
#[wire_transient(
    timestamp_nano,
    domain = Numeric,
    unit = "ns",
    doc = "24-bit unsigned sub-millisecond timestamp offset added to the tag millisecond timestamp."
)]
#[wire_transient(
    mod_ex_type,
    values = AudioPacketModExType,
    doc = "4-bit modifier type identifying the preceding ModEx payload."
)]
#[wire_scope(
    multitrack_flags,
    doc = "Packed 1-byte multitrack header carrying AvMultiTrackType in bits 7..4 and inner AudioPacketType in bits 3..0."
)]
#[wire_transient(
    four_cc,
    fourcc,
    values = AudioFourCC,
    doc = "4-byte ASCII FourCC identifying the enhanced audio codec."
)]
#[wire_scope(
    track,
    doc = "Per-track entry inside a ManyTracks or ManyTracksManyCodecs audio packet."
)]
#[wire_transient(
    track_id,
    domain = Identifier,
    doc = "8-bit audio track identifier distinguishing concurrent tracks within a multitrack stream.",
    note = "Must be unique within a single multitrack packet."
)]
#[wire_transient(
    track_data_size,
    unit = "bytes",
    quantity = PayloadBytes,
    doc = "24-bit byte length of the following audio track payload."
)]
#[wire_transient(
    track_payload,
    domain = Opaque,
    doc = "Raw coded audio or sequence payload bytes for this multitrack entry."
)]
pub struct ExAudioTagHeader {
    /// 4-bit enhanced audio packet type selecting sequence start, coded frames, multichannel config, multitrack, or ModEx.
    #[wire(values = AudioPacketType)]
    pub packet_type: AudioPacketType,
    #[wire(skip)]
    pub packet_mod_ex: AudioModEx,
    /// 4-bit multitrack framing mode present when AudioPacketType is MultiTrack (5).
    #[wire(rename = "multi_track_type", values = AvMultiTrackType)]
    pub track_type: Option<AvMultiTrackType>,

    #[wire(skip)]
    pub tracks: HashMap<u8, AudioTrackInfo>,
}

impl ExAudioTagHeader {
    /// SoundFormat nibble value (`9`) signaling an Enhanced RTMP v2 `ExAudioTagHeader`.
    pub const SOUND_FORMAT_EX_HEADER: u8 = 9;

    pub fn single_track(
        packet_type: AudioPacketType,
        codec: AudioFourCC,
        timestamp_nano: Option<u32>,
    ) -> Self {
        let mut tracks = HashMap::with_capacity(1);
        tracks.insert(
            0,
            AudioTrackInfo {
                codec,
                payload: None,
            },
        );
        Self {
            packet_type,
            packet_mod_ex: AudioModEx { timestamp_nano },
            track_type: None,
            tracks,
        }
    }

    pub(super) fn checked_single_track(&self) -> Result<(u8, AudioFourCC), FLVError> {
        let mut tracks = self.tracks.iter();
        let (Some((&id, track)), None) = (tracks.next(), tracks.next()) else {
            return Err(FLVError::InconsistentHeader(
                "single-track audio requires exactly one track".to_owned(),
            ));
        };
        if self.track_type.is_none() && id != 0 {
            return Err(FLVError::InconsistentHeader(
                "audio without a multitrack header requires track_id 0".to_owned(),
            ));
        }
        if track.payload.is_some() {
            return Err(FLVError::InconsistentHeader(
                "single-track audio payload belongs in the tag body".to_owned(),
            ));
        }
        Ok((id, track.codec))
    }

    pub fn encoded_len(&self) -> Result<usize, FLVError> {
        let mod_ex_len = if self.packet_mod_ex.timestamp_nano.is_some() {
            // 1 byte ModEx size (`2` => 3 bytes) + 3 bytes u24_be + 1 byte (ModExType | next_packet_type)
            5
        } else {
            0
        };
        let track_len = match self.track_type {
            None | Some(AvMultiTrackType::OneTrack) => {
                self.checked_single_track()?;
                // OneTrack adds the multitrack flags and track id to the header and FourCC.
                if self.track_type.is_some() { 7 } else { 5 }
            }
            Some(AvMultiTrackType::ManyTracks) => {
                if self.tracks.is_empty() {
                    return Err(FLVError::InconsistentHeader(
                        "ExAudioTagHeader ManyTracks mode requires at least 1 track".to_owned(),
                    ));
                }
                let first_codec = self.tracks.values().next().unwrap().codec;
                // 1 initial byte + 1 multitrack byte + 4-byte shared FourCC
                let mut len = 6usize;
                for track in self.tracks.values() {
                    if track.codec != first_codec {
                        return Err(FLVError::InconsistentHeader(
                            "ExAudioTagHeader ManyTracks requires identical codec across tracks"
                                .to_owned(),
                        ));
                    }
                    let payload = track.payload.as_ref().ok_or_else(|| {
                        FLVError::InconsistentHeader(
                            "ExAudioTagHeader ManyTracks requires per-track payload".to_owned(),
                        )
                    })?;
                    len += 1 + 3 + payload.len();
                }
                len
            }
            Some(AvMultiTrackType::ManyTracksManyCodecs) => {
                if self.tracks.is_empty() {
                    return Err(FLVError::InconsistentHeader(
                        "ExAudioTagHeader ManyTracksManyCodecs requires at least 1 track"
                            .to_owned(),
                    ));
                }
                // 1 initial byte + 1 multitrack byte
                let mut len = 2usize;
                for track in self.tracks.values() {
                    let payload = track.payload.as_ref().ok_or_else(|| {
                        FLVError::InconsistentHeader(
                            "ExAudioTagHeader ManyTracksManyCodecs requires per-track payload"
                                .to_owned(),
                        )
                    })?;
                    len += 4 + 1 + 3 + payload.len();
                }
                len
            }
        };
        Ok(mod_ex_len + track_len)
    }
}
