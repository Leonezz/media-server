use std::collections::HashMap;

use tokio_util::bytes::Bytes;
use wire_codec::{InspectLabel, WireSchema};

use crate::{
    errors::FLVError,
    tag::{
        enhanced::AvMultiTrackType,
        video_tag_header::{AVCPacketType, FrameTypeFLV, VideoCommand},
    },
};

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum VideoPacketType {
    SequenceStart = 0,
    CodedFrames = 1,
    SequenceEnd = 2,

    // CompositionTime Offset is implicitly set to zero. This optimization
    // avoids transmitting an SI24 composition time value of zero over the wire.
    // See the ExVideoTagBody section below for corresponding pseudocode.
    CodedFramesX = 3,

    // ExVideoTagBody does not contain video data. Instead, it contains
    // an AMF-encoded metadata. Refer to the Metadata Frame section for
    // an illustration of its usage. For example, the metadata might include
    // HDR information. This also enables future possibilities for expressing
    // additional metadata meant for subsequent video sequences.
    //
    // If VideoPacketType.Metadata is present, the FrameType flags
    // at the top of this table should be ignored.
    Metadata = 4,

    // Carriage of bitstream in MPEG-2 TS format
    //
    // PacketTypeSequenceStart and PacketTypeMPEG2TSSequenceStart
    // are mutually exclusive
    MPEG2TSSequenceStart = 5,

    // Turns on video multitrack mode
    Multitrack = 6,

    // ModEx is a special signal within the VideoPacketType enum that
    // serves to both modify and extend the behavior of the current packet.
    // When this signal is encountered, it indicates the presence of
    // additional modifiers or extensions, requiring further processing to
    // adjust or augment the packet's functionality. ModEx can be used to
    // introduce new capabilities or modify existing ones, such as
    // enabling support for high-precision timestamps or other advanced
    // features that enhance the base packet structure.
    ModEx = 7,
    // 8 - Reserved
    // ...
    // 14 - reserved
    // 15 - reserved
}

impl From<VideoPacketType> for u8 {
    fn from(value: VideoPacketType) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for VideoPacketType {
    type Error = FLVError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::SequenceStart),
            1 => Ok(Self::CodedFrames),
            2 => Ok(Self::SequenceEnd),
            3 => Ok(Self::CodedFramesX),
            4 => Ok(Self::Metadata),
            5 => Ok(Self::MPEG2TSSequenceStart),
            6 => Ok(Self::Multitrack),
            7 => Ok(Self::ModEx),
            _ => Err(FLVError::UnknownVideoPacketType(value)),
        }
    }
}

impl From<AVCPacketType> for VideoPacketType {
    fn from(value: AVCPacketType) -> Self {
        match value {
            AVCPacketType::SequenceHeader => Self::SequenceStart,
            AVCPacketType::NALU => Self::CodedFrames,
            AVCPacketType::EndOfSequence => Self::SequenceEnd,
        }
    }
}

impl TryInto<AVCPacketType> for VideoPacketType {
    type Error = FLVError;
    fn try_into(self) -> Result<AVCPacketType, Self::Error> {
        match self {
            Self::SequenceStart => Ok(AVCPacketType::SequenceHeader),
            Self::CodedFrames | Self::CodedFramesX => Ok(AVCPacketType::NALU),
            Self::SequenceEnd => Ok(AVCPacketType::EndOfSequence),
            _ => Err(FLVError::UnknownAVCPacketType(255)),
        }
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum VideoPacketModExType {
    TimestampOffsetNano = 0,
    // ...
    // 14 - reserved
    // 15 - reserved
}

impl From<VideoPacketModExType> for u8 {
    fn from(value: VideoPacketModExType) -> Self {
        value as u8
    }
}

impl TryFrom<u8> for VideoPacketModExType {
    type Error = FLVError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::TimestampOffsetNano),
            _ => Err(FLVError::UnknownVideoPacketModExType(value)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum VideoFourCC {
    VP8,
    VP9,
    AV1,
    AVC,
    HEVC,
}

pub mod video_four_cc_value {
    use crate::tag::enhanced::make_four_cc;

    pub const VP8_VALUE: u32 = make_four_cc("vp08");
    pub const VP9_VALUE: u32 = make_four_cc("vp09");
    pub const AV1_VALUE: u32 = make_four_cc("av01");
    pub const AVC_VALUE: u32 = make_four_cc("avc1");
    pub const HEVC_VALUE: u32 = make_four_cc("hvc1");
}

impl From<VideoFourCC> for u32 {
    fn from(value: VideoFourCC) -> Self {
        match value {
            VideoFourCC::VP8 => video_four_cc_value::VP8_VALUE,
            VideoFourCC::VP9 => video_four_cc_value::VP9_VALUE,
            VideoFourCC::AV1 => video_four_cc_value::AV1_VALUE,
            VideoFourCC::AVC => video_four_cc_value::AVC_VALUE,
            VideoFourCC::HEVC => video_four_cc_value::HEVC_VALUE,
        }
    }
}

impl TryFrom<u32> for VideoFourCC {
    type Error = FLVError;
    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            video_four_cc_value::VP8_VALUE => Ok(Self::VP8),
            video_four_cc_value::VP9_VALUE => Ok(Self::VP9),
            video_four_cc_value::AV1_VALUE => Ok(Self::AV1),
            video_four_cc_value::AVC_VALUE => Ok(Self::AVC),
            video_four_cc_value::HEVC_VALUE => Ok(Self::HEVC),
            _ => Err(FLVError::UnknownFourCC(format!(
                "got unknown fourcc for video codec: {}",
                value
            ))),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoModEx {
    pub timestamp_nano: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct VideoTrackInfo {
    pub codec: VideoFourCC,
    pub composition_time: Option<u32>,
    /// Per-track payload slice when `track_type` is `ManyTracks` or `ManyTracksManyCodecs`.
    /// `None` in non-multitrack and `OneTrack` modes where the payload resides in `FLVTagBody::Video.body`.
    pub payload: Option<Bytes>,
}

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "ex_video_tag_header")]
#[wire_transient(mod_ex_data_size)]
#[wire_transient(mod_ex_data)]
#[wire_computed(timestamp_nano)]
#[wire_transient(four_cc, fourcc)]
#[wire_transient(track_id)]
#[wire_transient(track_data_size)]
#[wire_transient(track_payload)]
#[wire_transient(composition_time)]
pub struct ExVideoTagHeader {
    pub packet_type: VideoPacketType,
    #[wire(skip)]
    pub frame_type: FrameTypeFLV,
    #[wire(skip)]
    pub packet_mod_ex: VideoModEx,
    #[wire(rename = "multi_track_type")]
    pub track_type: Option<AvMultiTrackType>,
    pub video_command: Option<VideoCommand>,
    #[wire(skip)]
    pub tracks: HashMap<u8, VideoTrackInfo>,
}

impl ExVideoTagHeader {
    /// Bit 7 set (`0b1000_0000`) marks an Enhanced RTMP/FLV `ExVideoTagHeader`.
    pub const IS_EX_HEADER_BIT: u8 = 0b1000_0000;

    /// Construct a single-track Enhanced FLV video header (`track_id = 0`) with optional `ModEx`
    /// sub-millisecond `timestamp_nano` offset and optional `composition_time` (for AVC/HEVC `CodedFrames`).
    pub fn single_track(
        frame_type: FrameTypeFLV,
        packet_type: VideoPacketType,
        codec: VideoFourCC,
        composition_time: Option<u32>,
        timestamp_nano: Option<u32>,
    ) -> Self {
        let mut tracks = HashMap::with_capacity(1);
        tracks.insert(
            0,
            VideoTrackInfo {
                codec,
                composition_time,
                payload: None,
            },
        );
        Self {
            packet_type,
            frame_type,
            packet_mod_ex: VideoModEx { timestamp_nano },
            track_type: None,
            video_command: None,
            tracks,
        }
    }

    pub fn encoded_len(&self) -> Result<usize, FLVError> {
        // 1-byte header (+ 5-byte ModEx u8_size_minus_1 + u24_be_nano + u8_tail)
        let mut len = 1usize;
        if self.packet_mod_ex.timestamp_nano.is_some() {
            len += 5;
        }
        if self.packet_type != VideoPacketType::Metadata
            && self.frame_type == FrameTypeFLV::CommandFrame
        {
            if self.video_command.is_none() {
                return Err(FLVError::InconsistentHeader(
                    "ExVideoTagHeader CommandFrame requires video_command".to_owned(),
                ));
            }
            return Ok(len + 1);
        }

        let cts_len_for = |codec: VideoFourCC| -> usize {
            if self.packet_type == VideoPacketType::CodedFrames
                && matches!(codec, VideoFourCC::AVC | VideoFourCC::HEVC)
            {
                3
            } else {
                0
            }
        };

        match self.track_type {
            None => {
                let track = self.tracks.get(&0).ok_or_else(|| {
                    FLVError::InconsistentHeader(
                        "ExVideoTagHeader single-track mode requires track_id 0".to_owned(),
                    )
                })?;
                len += 4 + cts_len_for(track.codec);
                Ok(len)
            }
            Some(AvMultiTrackType::OneTrack) => {
                if self.tracks.len() != 1 {
                    return Err(FLVError::InconsistentHeader(
                        "ExVideoTagHeader OneTrack mode requires exactly 1 track".to_owned(),
                    ));
                }
                let track = self.tracks.values().next().unwrap();
                len += 1 + 4 + 1 + cts_len_for(track.codec);
                Ok(len)
            }
            Some(AvMultiTrackType::ManyTracks) => {
                if self.tracks.is_empty() {
                    return Err(FLVError::InconsistentHeader(
                        "ExVideoTagHeader ManyTracks mode requires at least 1 track".to_owned(),
                    ));
                }
                let first_codec = self.tracks.values().next().unwrap().codec;
                // 1 multitrack byte + 4-byte shared FourCC
                len += 1 + 4;
                for track in self.tracks.values() {
                    if track.codec != first_codec {
                        return Err(FLVError::InconsistentHeader(
                            "ExVideoTagHeader ManyTracks requires identical codec across tracks"
                                .to_owned(),
                        ));
                    }
                    let payload = track.payload.as_ref().ok_or_else(|| {
                        FLVError::InconsistentHeader(
                            "ExVideoTagHeader ManyTracks requires per-track payload".to_owned(),
                        )
                    })?;
                    // track_id (1B) + sizeOfVideoTrack (3B) + optional CTS (3B) + payload
                    len += 1 + 3 + cts_len_for(track.codec) + payload.len();
                }
                Ok(len)
            }
            Some(AvMultiTrackType::ManyTracksManyCodecs) => {
                if self.tracks.is_empty() {
                    return Err(FLVError::InconsistentHeader(
                        "ExVideoTagHeader ManyTracksManyCodecs requires at least 1 track"
                            .to_owned(),
                    ));
                }
                // 1 multitrack byte
                len += 1;
                for track in self.tracks.values() {
                    let payload = track.payload.as_ref().ok_or_else(|| {
                        FLVError::InconsistentHeader(
                            "ExVideoTagHeader ManyTracksManyCodecs requires per-track payload"
                                .to_owned(),
                        )
                    })?;
                    // FourCC (4B) + track_id (1B) + sizeOfVideoTrack (3B) + optional CTS (3B) + payload
                    len += 4 + 1 + 3 + cts_len_for(track.codec) + payload.len();
                }
                Ok(len)
            }
        }
    }
}
