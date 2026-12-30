use super::enhanced::ex_video::ex_video_header::ExVideoTagHeader;
use crate::errors::FLVError;
use codec_common::FrameType;
use wire_codec::{InspectLabel, WireSchema};

pub mod reader;
pub mod writer;
///
/// Type of video frame.
/// The following values are defined:
/// 1 = key frame (for AVC, a seekable frame)
/// 2 = inter frame (for AVC, a non-seekable frame)
/// 3 = disposable inter frame (H.263 only)
/// 4 = generated key frame (reserved for server use only)
/// 5 = video info/command frame
#[repr(u8)]
#[derive(Debug, PartialEq, Eq, Clone, Copy, Default, InspectLabel)]
#[inspect(table = "flv.video_frame_type", spec = media_standards::FLV_10_1, clause = "Annex E.4.3.1")]
pub enum FrameTypeFLV {
    /// Keyframe (seekable frame for AVC and enhanced codecs).
    #[default]
    KeyFrame = 1,
    /// Inter-predicted frame (non-seekable frame).
    InterFrame = 2,
    /// Disposable inter frame (Sorenson H.263 only).
    DisposableInterFrame = 3,
    /// Generated keyframe reserved for server use only.
    GeneratedKeyFrame = 4,
    /// Video info or command frame carrying a VideoCommand payload.
    CommandFrame = 5,
}

impl From<FrameType> for FrameTypeFLV {
    fn from(value: FrameType) -> Self {
        match value {
            FrameType::CodedFrames => Self::InterFrame,
            FrameType::KeyFrame => Self::KeyFrame,
            FrameType::SequenceEnd => Self::InterFrame,
            FrameType::SequenceStart => Self::KeyFrame,
        }
    }
}

impl From<FrameTypeFLV> for u8 {
    fn from(value: FrameTypeFLV) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for FrameTypeFLV {
    type Error = FLVError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::KeyFrame),
            2 => Ok(Self::InterFrame),
            3 => Ok(Self::DisposableInterFrame),
            4 => Ok(Self::GeneratedKeyFrame),
            5 => Ok(Self::CommandFrame),
            _ => Err(FLVError::UnknownVideoFrameType(value)),
        }
    }
}

///
/// Codec Identifier.
/// The following values are defined:
/// 2 = Sorenson H.263
/// 3 = Screen video
/// 4 = On2 VP6
/// 5 = On2 VP6 with alpha channel
/// 6 = Screen video version 2
/// 7 = AVC
#[repr(u8)]
#[derive(Debug, PartialEq, Eq, Clone, Copy, Default, InspectLabel)]
#[inspect(table = "flv.video_codec_id", spec = media_standards::FLV_10_1, clause = "Annex E.4.3.1")]
pub enum CodecID {
    /// Sorenson H.263 video.
    SorensonH263 = 2,
    /// Screen video version 1.
    ScreenVideo = 3,
    /// On2 VP6 video.
    On2VP6 = 4,
    /// On2 VP6 video with alpha channel.
    On2VP6WithAlpha = 5,
    /// Screen video version 2.
    ScreenVideoV2 = 6,
    /// H.264/AVC video with AVCPacketType and 24-bit composition time offset.
    #[default]
    AVC = 7,
    /// Non-standard legacy CodecID extension for HEVC/H.265 (Enhanced RTMP uses FourCC hvc1 instead).
    #[inspect(status = private)]
    HEVC = 12,
    /// Non-standard legacy CodecID extension for AV1 (Enhanced RTMP uses FourCC av01 instead).
    #[inspect(status = private)]
    AV1 = 13,
}

impl From<CodecID> for u8 {
    fn from(value: CodecID) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for CodecID {
    type Error = FLVError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            2 => Ok(Self::SorensonH263),
            3 => Ok(Self::ScreenVideo),
            4 => Ok(Self::On2VP6),
            5 => Ok(Self::On2VP6WithAlpha),
            6 => Ok(Self::ScreenVideoV2),
            7 => Ok(Self::AVC),
            12 => Ok(Self::HEVC),
            13 => Ok(Self::AV1),
            _ => Err(FLVError::UnknownCodecID(value)),
        }
    }
}

///
/// IF CodecID == 7
/// The following values are defined:
/// 0 = AVC sequence header
/// 1 = AVC NALU
/// 2 = AVC end of sequence (lower level NALU sequence ender is not required or supported)
#[repr(u8)]
#[derive(Debug, PartialEq, Eq, Clone, Copy, InspectLabel)]
#[inspect(table = "flv.avc_packet_type", spec = media_standards::FLV_10_1, clause = "Annex E.4.3.1")]
pub enum AVCPacketType {
    /// Decoder configuration for subsequent AVC packets.
    SequenceHeader = 0,
    /// Length-prefixed AVC NAL units.
    NALU = 1,
    /// End of the AVC sequence.
    EndOfSequence = 2,
}

impl From<AVCPacketType> for u8 {
    fn from(value: AVCPacketType) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for AVCPacketType {
    type Error = FLVError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::SequenceHeader),
            1 => Ok(Self::NALU),
            2 => Ok(Self::EndOfSequence),
            _ => Err(FLVError::UnknownAVCPacketType(value)),
        }
    }
}

/// Client-side seek control command carried when `FrameType` is `CommandFrame` (5).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(
    table = "flv.video_command",
    spec = media_standards::FLV_10_1,
    clause = "Annex E.4.3.1",
    reference(spec = media_standards::ENHANCED_RTMP_V1, role = value_table),
    reference(spec = media_standards::ENHANCED_RTMP_V2, role = value_table)
)]
pub enum VideoCommand {
    /// Start of a client-side seeking video frame sequence.
    StartSeek = 0,
    /// End of a client-side seeking video frame sequence.
    EndSeek = 1,
    // 0x03 = reserved
    // ...
    // 0xff = reserved
}

impl From<VideoCommand> for u8 {
    fn from(value: VideoCommand) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for VideoCommand {
    type Error = FLVError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(VideoCommand::StartSeek),
            1 => Ok(VideoCommand::EndSeek),
            _ => Err(FLVError::UnknownVideoCommandType(value)),
        }
    }
}
/// Legacy FLV video tag header preceding legacy video payloads.
#[derive(Debug, Clone, Copy, Default, WireSchema)]
#[wire(name = "legacy_video_tag_header", spec = media_standards::FLV_10_1, syntax = "Annex E.4.3.1")]
#[wire_scope(
    flags,
    doc = "Packed video descriptor byte carrying FrameType in bits 7..4 and CodecID in bits 3..0."
)]
pub struct LegacyVideoTagHeader {
    /// 4-bit video frame type classification.
    #[wire(values = FrameTypeFLV)]
    pub frame_type: FrameTypeFLV,
    /// 4-bit legacy video codec identifier.
    #[wire(values = CodecID)]
    pub codec_id: CodecID,
    /// Packet subtype present for AVC (and non-standard legacy HEVC/AV1) video tags.
    #[wire(values = AVCPacketType)]
    pub avc_packet_type: Option<AVCPacketType>,
    /// Video info/command byte present when FrameType is CommandFrame (5).
    #[wire(values = VideoCommand)]
    pub video_command: Option<VideoCommand>,
    /// Signed 24-bit difference between presentation and decoding timestamps.
    #[wire(unit = "ms", quantity = CompositionOffsetMs)]
    pub composition_time: Option<i32>,
}

impl LegacyVideoTagHeader {
    #[inline]
    pub const fn encoded_len(&self) -> usize {
        let mut result = 1;
        if matches!(self.frame_type, FrameTypeFLV::CommandFrame) && self.video_command.is_some() {
            result += 1;
        }
        if matches!(self.codec_id, CodecID::AVC | CodecID::HEVC | CodecID::AV1) {
            result += 4;
        }
        result
    }
}

impl LegacyVideoTagHeader {
    #[inline]
    pub fn get_frame_type(&self) -> FrameTypeFLV {
        self.frame_type
    }

    #[inline]
    pub fn get_codec_id(&self) -> CodecID {
        self.codec_id
    }

    #[inline]
    pub fn get_packet_type(&self) -> Option<AVCPacketType> {
        self.avc_packet_type
    }

    #[inline]
    pub fn is_key_frame(&self) -> bool {
        self.frame_type == FrameTypeFLV::KeyFrame
    }

    #[inline]
    pub fn is_sequence_header(&self) -> bool {
        match self.avc_packet_type {
            None => false,
            Some(packet_type) => packet_type == AVCPacketType::SequenceHeader,
        }
    }

    #[inline]
    pub fn is_avc_nalu(&self) -> bool {
        match self.avc_packet_type {
            None => false,
            Some(packet_type) => packet_type == AVCPacketType::NALU,
        }
    }
}

/// FLV video tag header dispatching between legacy VIDEODATA flags and Enhanced RTMP ExVideoTagHeader.
#[derive(Debug, WireSchema)]
#[wire(
    name = "video_tag_header",
    version = 2,
    spec = media_standards::FLV_10_1,
    syntax = "Annex E.4.3.1",
    reference(spec = media_standards::ENHANCED_RTMP_V1, role = syntax),
    reference(spec = media_standards::ENHANCED_RTMP_V2, role = syntax)
)]
#[wire_scope(
    enhanced,
    direct_only,
    doc = "Enhanced RTMP extended video tag header entered when bit 7 (IsExHeader) is set.",
    reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = syntax),
    reference(spec = media_standards::ENHANCED_RTMP_V2, role = syntax)
)]
pub enum VideoTagHeader {
    Legacy(LegacyVideoTagHeader),
    Enhanced(ExVideoTagHeader),
}
