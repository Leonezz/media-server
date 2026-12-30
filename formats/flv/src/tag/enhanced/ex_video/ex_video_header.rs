use std::{collections::HashMap, fmt};

use bytes::Bytes;
use smallvec::SmallVec;
use wire_codec::{InspectLabel, WireSchema};

use crate::{
    errors::FLVError,
    tag::{
        enhanced::{AvMultiTrackType, ModExSize},
        video_tag_header::{AVCPacketType, FrameTypeFLV, VideoCommand},
    },
};

/// Enhanced RTMP 4-bit video packet type discriminator.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "flv.ex_video_packet_type", spec = media_standards::ENHANCED_RTMP_V2)]
pub enum VideoPacketType {
    /// Decoder configuration record starting a video sequence.
    #[inspect(reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = value_table))]
    SequenceStart = 0,
    /// Coded video frames; AVC and HEVC precede the frame with an SI24 composition time offset.
    #[inspect(reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = value_table))]
    CodedFrames = 1,
    /// End of the current video sequence.
    #[inspect(reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = value_table))]
    SequenceEnd = 2,

    /// Coded video frames with an implicit zero composition time offset (omits the SI24 offset).
    #[inspect(reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = value_table))]
    CodedFramesX = 3,

    /// AMF-encoded video metadata such as HDR color information (FrameType bits are ignored).
    #[inspect(reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = value_table))]
    Metadata = 4,

    /// MPEG-2 Transport Stream sequence start (mutually exclusive with SequenceStart).
    #[inspect(reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = value_table))]
    MPEG2TSSequenceStart = 5,

    /// Multitrack video container carrying one or more identified video tracks.
    Multitrack = 6,

    /// Packet modifier/extension prefix preceding the inner video packet type.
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

impl VideoPacketType {
    pub(super) fn for_track(self) -> Result<Self, FLVError> {
        match self {
            Self::Multitrack | Self::ModEx => {
                Err(FLVError::UnexpectedVideoPacketWrapper(self as u8))
            }
            packet => Ok(packet),
        }
    }

    pub(super) fn has_composition_time(self, codec: VideoFourCC) -> bool {
        self == Self::CodedFrames && matches!(codec, VideoFourCC::AVC | VideoFourCC::HEVC)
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

/// Enhanced RTMP v2 4-bit video packet modifier/extension type.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "flv.ex_video_mod_ex_type", spec = media_standards::ENHANCED_RTMP_V2)]
pub enum VideoPacketModExType {
    /// 24-bit unsigned nanosecond offset added to the tag millisecond timestamp.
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

/// FourCC identifiers signaling enhanced video codecs in `ExVideoTagHeader`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "flv.ex_video_fourcc", spec = media_standards::ENHANCED_RTMP_V2)]
pub enum VideoFourCC {
    /// VP8 video (`vp08`).
    #[inspect(value = 0x7670_3038)]
    VP8,
    /// VP9 video (`vp09`).
    #[inspect(
        value = 0x7670_3039,
        reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = value_table)
    )]
    VP9,
    /// AV1 video (`av01`).
    #[inspect(
        value = 0x6176_3031,
        reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = value_table)
    )]
    AV1,
    /// H.264/AVC video (`avc1`).
    #[inspect(value = 0x6176_6331)]
    AVC,
    /// H.265/HEVC video (`hvc1`).
    #[inspect(
        value = 0x6876_6331,
        reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = value_table)
    )]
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

/// One TimestampOffsetNano modifier, in wire order.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "video_mod_ex",
    reference(spec = media_standards::ENHANCED_RTMP_V2, role = syntax)
)]
#[wire_transient(
    mod_ex_data_size,
    values = ModExSize,
    doc = "Modifier payload byte length minus one, or 255 to signal an extended length."
)]
#[wire_transient(
    mod_ex_data_size_extended,
    domain = Numeric,
    doc = "16-bit modifier payload byte length minus one following the 255 escape."
)]
#[wire_opaque(
    mod_ex_data,
    doc = "Length-delimited modifier data whose syntax is selected by the following modifier type."
)]
#[wire_opaque(
    extension,
    doc = "Additional modifier data after the 24-bit timestamp offset."
)]
#[wire_scope(
    flags,
    doc = "Modifier type and next video packet type following the modifier data."
)]
#[wire_transient(
    mod_ex_type,
    values = VideoPacketModExType,
    doc = "4-bit modifier type identifying the preceding data."
)]
pub struct VideoModEx {
    /// Unsigned 24-bit offset added to the millisecond timestamp of the video message.
    #[wire(domain = Numeric, unit = "ns", note = "The offset is less than one millisecond.")]
    timestamp_nano: u32,
    // Preserve the length form even when a short payload used the UI16 escape.
    #[wire(skip)]
    pub(super) extended_size: bool,
    #[wire(skip)]
    extra_len: u16,
}

impl VideoModEx {
    pub(super) const TIMESTAMP_BYTES: usize = 3;

    pub fn timestamp_nano(&self) -> u32 {
        self.timestamp_nano
    }

    pub(super) fn data_len(&self) -> usize {
        Self::TIMESTAMP_BYTES + usize::from(self.extra_len)
    }

    fn encoded_len(&self) -> usize {
        let prefix_len = if self.extended_size { 3 } else { 1 };
        prefix_len + self.data_len() + 1
    }
}

/// Ordered modifiers. Keep the common single offset inline and pool extension
/// bytes so a chain of short records never retains one Bytes handle per entry.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct VideoModifiers {
    entries: SmallVec<[VideoModEx; 1]>,
    extensions: Vec<u8>,
}

impl fmt::Debug for VideoModifiers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoModifiers")
            .field("count", &self.entries.len())
            .field("extension_bytes", &self.extensions.len())
            .finish()
    }
}

impl VideoModifiers {
    /// Construct one timestamp modifier using its shortest length form.
    pub fn try_new(timestamp_nano: u32) -> Result<Self, FLVError> {
        let mut modifiers = Self::default();
        modifiers.push(timestamp_nano, false, &[])?;
        Ok(modifiers)
    }

    pub(super) fn push(
        &mut self,
        timestamp_nano: u32,
        extended_size: bool,
        extra: &[u8],
    ) -> Result<(), FLVError> {
        if timestamp_nano >= 1_000_000 {
            return Err(FLVError::InvalidVideoTimestampOffset(timestamp_nano));
        }
        // The declared payload (at most UI16 + 1) already includes the UI24.
        let max_len = if extended_size {
            usize::from(u16::MAX) + 1
        } else {
            usize::from(u8::MAX)
        };
        if extra.len() > max_len - VideoModEx::TIMESTAMP_BYTES {
            return Err(FLVError::InconsistentHeader(
                "Video modifier exceeds its length field".to_owned(),
            ));
        }
        self.entries.push(VideoModEx {
            timestamp_nano,
            extended_size,
            extra_len: extra.len() as u16,
        });
        self.extensions.extend_from_slice(extra);
        Ok(())
    }

    pub fn entries(&self) -> &[VideoModEx] {
        &self.entries
    }

    #[cfg(test)]
    pub(super) fn heap_bytes(&self) -> usize {
        let records = if self.entries.spilled() {
            self.entries.capacity() * size_of::<VideoModEx>()
        } else {
            0
        };
        records + self.extensions.capacity()
    }

    /// Yields each modifier paired with just its own extension bytes.
    pub fn iter(&self) -> impl Iterator<Item = (&VideoModEx, &[u8])> {
        self.entries
            .iter()
            .scan(self.extensions.as_slice(), |rest, modifier| {
                let (extra, tail) = rest.split_at(usize::from(modifier.extra_len));
                *rest = tail;
                Some((modifier, extra))
            })
    }
}

/// Video track parameters and data carried by an enhanced video message.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "video_track_info",
    reference(spec = media_standards::ENHANCED_RTMP_V2, role = syntax)
)]
#[wire_opaque(
    track_payload,
    doc = "Coded video or sequence payload bytes for this multitrack entry."
)]
pub struct VideoTrackInfo {
    /// FourCC identifying the enhanced video codec, shared or per track.
    #[wire(rename = "four_cc", fourcc, values = VideoFourCC)]
    pub codec: VideoFourCC,
    /// Signed 24-bit composition time offset (PTS minus DTS) for AVC and HEVC CodedFrames packets.
    #[wire(
        unit = "ms",
        quantity = CompositionOffsetMs,
        reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = syntax)
    )]
    pub composition_time: Option<i32>,
    /// Per-track payload slice when `track_type` is `ManyTracks` or `ManyTracksManyCodecs`.
    /// `None` in non-multitrack and `OneTrack` modes where the payload resides in `FLVTagBody::Video.body`.
    #[wire(skip)]
    pub payload: Option<Bytes>,
}

impl fmt::Debug for VideoTrackInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoTrackInfo")
            .field("codec", &self.codec)
            .field("composition_time", &self.composition_time)
            .field("payload_len", &self.payload.as_ref().map(Bytes::len))
            .finish()
    }
}

/// Enhanced RTMP extended video tag header (`ExVideoTagHeader`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "ex_video_tag_header",
    version = 2,
    reference(spec = media_standards::ENHANCED_RTMP_V2, role = syntax),
    reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = informative)
)]
#[wire_scope(
    flags,
    doc = "Extended video header flag, frame type and first video packet type.",
    reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = syntax)
)]
#[wire_transient(
    is_ex_header,
    domain = Fixed,
    doc = "Must be 1 in an extended video header. A zero bit selects the legacy CodecID format.",
    reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = syntax)
)]
#[wire_scope(
    mod_ex,
    doc = "One packet modifier and the discriminator that follows it."
)]
#[wire_scope(
    multitrack_flags,
    doc = "Multitrack mode and packet type shared by all video tracks."
)]
#[wire_scope(
    track,
    doc = "One length-delimited track in a multitrack video message."
)]
#[wire_transient(
    track_id,
    domain = Identifier,
    doc = "8-bit video track identifier distinguishing concurrent tracks within a multitrack stream."
)]
#[wire_transient(
    track_data_size,
    unit = "bytes",
    quantity = PayloadBytes,
    doc = "24-bit byte length of the following track payload (including any per-track composition time offset)."
)]
#[wire_scope(
    track_data,
    doc = "Bounded video track data, including any composition time offset."
)]
pub struct ExVideoTagHeader {
    /// 4-bit video packet discriminator. The last discriminator selects the payload syntax.
    #[wire(values = VideoPacketType)]
    pub packet_type: VideoPacketType,
    /// 3-bit video frame classification, ignored for metadata packets.
    #[wire(
        values = FrameTypeFLV,
        reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = syntax)
    )]
    pub frame_type: FrameTypeFLV,
    /// Ordered modifier envelopes represented by the indexed mod_ex scopes.
    #[wire(skip)]
    pub packet_mod_ex: VideoModifiers,
    /// 4-bit multitrack framing mode preceding the shared packet type.
    #[wire(rename = "multi_track_type", values = AvMultiTrackType)]
    pub track_type: Option<AvMultiTrackType>,
    /// Video command byte present when FrameType is CommandFrame (5) and VideoPacketType is not Metadata (4).
    #[wire(
        values = VideoCommand,
        reference(spec = media_standards::ENHANCED_RTMP_V1, clause = "Table 4", role = syntax),
        reference(spec = media_standards::FLV_10_1, clause = "Annex E.4.3.1", role = semantics)
    )]
    pub video_command: Option<VideoCommand>,
    #[wire(skip)]
    pub tracks: HashMap<u8, VideoTrackInfo>,
}

impl ExVideoTagHeader {
    /// Bit 7 set (`0b1000_0000`) marks an Enhanced RTMP/FLV `ExVideoTagHeader`.
    pub const IS_EX_HEADER_BIT: u8 = 0b1000_0000;

    /// The last timestamp modifier supplies the effective offset, including an explicit zero.
    pub fn timestamp_nano(&self) -> Option<u32> {
        self.packet_mod_ex
            .entries()
            .last()
            .map(VideoModEx::timestamp_nano)
    }

    /// Construct a single-track Enhanced FLV video header (`track_id = 0`) with optional `ModEx`
    /// sub-millisecond `timestamp_nano` offset and optional `composition_time` (for AVC/HEVC `CodedFrames`).
    pub fn try_single_track(
        frame_type: FrameTypeFLV,
        packet_type: VideoPacketType,
        codec: VideoFourCC,
        composition_time: Option<i32>,
        timestamp_nano: Option<u32>,
    ) -> Result<Self, FLVError> {
        packet_type.for_track()?;
        let packet_mod_ex = timestamp_nano
            .map(VideoModifiers::try_new)
            .transpose()?
            .unwrap_or_default();
        let mut tracks = HashMap::with_capacity(1);
        tracks.insert(
            0,
            VideoTrackInfo {
                codec,
                composition_time,
                payload: None,
            },
        );
        Ok(Self {
            packet_type,
            frame_type,
            packet_mod_ex,
            track_type: None,
            video_command: None,
            tracks,
        })
    }

    pub(super) fn outer_packet_type(&self) -> Result<VideoPacketType, FLVError> {
        // Commands take precedence over a Multitrack marker and have no inner type.
        if self.frame_type == FrameTypeFLV::CommandFrame {
            if self.track_type.is_some() {
                return Err(FLVError::InconsistentHeader(
                    "A video command cannot carry multitrack flags".to_owned(),
                ));
            }
            if self.packet_type == VideoPacketType::Multitrack {
                return Ok(self.packet_type);
            }
        }
        let packet = self.packet_type.for_track()?;
        Ok(if self.track_type.is_some() {
            VideoPacketType::Multitrack
        } else {
            packet
        })
    }

    pub fn encoded_len(&self) -> Result<usize, FLVError> {
        self.outer_packet_type()?;
        let mut len = 1 + self
            .packet_mod_ex
            .entries()
            .iter()
            .map(VideoModEx::encoded_len)
            .sum::<usize>();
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

        let cts_len_for = |codec| {
            if self.packet_type.has_composition_time(codec) {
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
