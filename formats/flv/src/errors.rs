use std::io;

use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum FLVError {
    #[error("Io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("unknown signature: {0:?}")]
    UnknownSignature([u8; 3]),
    #[error("invalid FLV header data offset {0}")]
    InvalidDataOffset(u32),
    #[error("PreviousTagSize is {actual} B, expected {expected} B")]
    InvalidPreviousTagSize { expected: u32, actual: u32 },
    #[error("unknown flv tag type: {0}")]
    UnknownFLVTagType(u8),
    #[error("unknown audio sound format: {0}")]
    UnknownAudioSoundFormat(u8),
    #[error("unknown audio sound rate: {0}")]
    UnknownAudioSoundRate(u8),
    #[error("inconsistent header: {0}")]
    InconsistentHeader(String),
    #[error("unknown video frame type: {0}")]
    UnknownVideoFrameType(u8),
    #[error("unknown video codec id: {0}")]
    UnknownCodecID(u8),
    #[error("unknown avc packet type: {0}")]
    UnknownAVCPacketType(u8),
    #[error("amf meta error: {0:?}")]
    AMFError(#[from] amf_formats::errors::AmfError),
    #[error("unexpected value: {0}")]
    UnexpectedValue(String),
    #[error("selective encryption reserved bits must be zero, got {0:#04x}")]
    ReservedSelectiveEncryptionBits(u8),
    #[error("unknown fourcc: {0}")]
    UnknownFourCC(String),
    #[error("unknown audio packet type: {0}")]
    UnknownAudioPacketType(u8),
    #[error("unknown multi track type: {0}")]
    UnknownMultiTrackType(u8),
    #[error("duplicate audio track id: {0}")]
    DuplicateAudioTrackId(u8),
    #[error("duplicate video track id: {0}")]
    DuplicateVideoTrackId(u8),
    #[error("unknown audio channel order: {0}")]
    UnknownChannelOrder(u8),
    #[error("unknown audio channel: {0}")]
    UnknownAudioChannel(u8),
    #[error("invalid channel count {count} for audio channel order {order}, expected 1..={max}")]
    InvalidChannelCount { order: u8, count: usize, max: usize },
    #[error(
        "channel {channel} at index {index} cannot be represented in audio channel order {order}"
    )]
    InvalidChannelMapping {
        order: u8,
        index: usize,
        channel: u8,
    },
    #[error("unsupported reserved bits in native audio channel mask: {0:#04x}")]
    ReservedChannelFlags(u8),
    #[error("native audio channel mask has {actual} speakers, declared {declared}")]
    ChannelCountMismatch { declared: u8, actual: u8 },
    #[error("unknown audio packet mod ex type: {0}")]
    UnknownAudioPacketModExType(u8),
    #[error("invalid audio timestamp offset size: {0} bytes, expected 3")]
    InvalidAudioTimestampOffsetSize(usize),
    #[error("unknown video packet mod ex type: {0}")]
    UnknownVideoPacketModExType(u8),
    #[error("expected an enhanced video header, IsExHeader was clear")]
    MissingExVideoHeaderFlag,
    #[error("invalid video timestamp offset size: {0} bytes, expected at least 3")]
    InvalidVideoTimestampOffsetSize(usize),
    #[error("video timestamp offset {0} ns is not less than one millisecond")]
    InvalidVideoTimestampOffset(u32),
    #[error("unknown video command type: {0}")]
    UnknownVideoCommandType(u8),
    #[error("unknown video packet type: {0}")]
    UnknownVideoPacketType(u8),
    #[error("video packet wrapper {0} cannot be the final track packet type")]
    UnexpectedVideoPacketWrapper(u8),
    #[error("invalid onMetaData: {0}")]
    InvalidOnMetaData(String),
}

impl Diagnostic for FLVError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref error) => return error.diagnostic(),
            Self::Wire(ref error) => return error.diagnostic(),
            Self::AMFError(ref error) => return error.diagnostic(),
            Self::UnknownSignature(_) => reason!("flv.signature"),
            Self::InvalidDataOffset(actual) => reason!("flv.header_offset", actual),
            Self::InvalidPreviousTagSize { expected, actual } => {
                reason!("flv.previous_tag_size", expected, actual)
            }
            Self::InconsistentHeader(_) => reason!("flv.inconsistent_header"),
            Self::UnexpectedValue(_) => reason!("flv.unexpected_value"),
            Self::ReservedSelectiveEncryptionBits(bits) => {
                reason!("flv.reserved_selective_encryption_bits", bits)
            }
            Self::UnknownFourCC(_) => reason!("flv.unknown_fourcc"),
            Self::InvalidOnMetaData(_) => reason!("flv.invalid_metadata"),
            Self::UnknownFLVTagType(tag_type) => reason!("flv.tag_type", tag_type),
            Self::UnknownAudioSoundFormat(format) => reason!("flv.sound_format", format),
            Self::UnknownAudioSoundRate(rate) => reason!("flv.sound_rate", rate),
            Self::UnknownVideoFrameType(frame_type) => reason!("flv.frame_type", frame_type),
            Self::UnknownCodecID(codec_id) => reason!("flv.codec_id", codec_id),
            Self::UnknownAVCPacketType(packet_type) => reason!("flv.avc_packet_type", packet_type),
            Self::UnknownAudioPacketType(packet_type) => {
                reason!("flv.audio_packet_type", packet_type)
            }
            Self::UnknownMultiTrackType(value) => reason!("flv.multitrack_type", value),
            Self::DuplicateAudioTrackId(track_id) => {
                reason!("flv.duplicate_audio_track_id", track_id)
            }
            Self::DuplicateVideoTrackId(track_id) => {
                reason!("flv.duplicate_video_track_id", track_id)
            }
            Self::UnknownChannelOrder(value) => reason!("flv.channel_order", value),
            Self::UnknownAudioChannel(channel) => reason!("flv.audio_channel", channel),
            Self::InvalidChannelCount { order, count, max } => {
                reason!("flv.channel_count", order, count, max)
            }
            Self::InvalidChannelMapping {
                order,
                index,
                channel,
            } => {
                reason!("flv.channel_mapping", order, index, channel)
            }
            Self::ReservedChannelFlags(flags) => reason!("flv.reserved_channel_flags", flags),
            Self::ChannelCountMismatch { declared, actual } => {
                reason!("flv.native_channel_count", declared, actual)
            }
            Self::UnknownAudioPacketModExType(value) => reason!("flv.audio_modex_type", value),
            Self::InvalidAudioTimestampOffsetSize(size) => {
                reason!("flv.audio_timestamp_offset_size", size)
            }
            Self::UnknownVideoPacketModExType(value) => reason!("flv.video_modex_type", value),
            Self::MissingExVideoHeaderFlag => reason!("flv.missing_ex_video_header_flag"),
            Self::InvalidVideoTimestampOffsetSize(size) => {
                reason!("flv.video_timestamp_offset_size", size)
            }
            Self::InvalidVideoTimestampOffset(offset_ns) => {
                reason!("flv.video_timestamp_offset", offset_ns)
            }
            Self::UnknownVideoCommandType(value) => reason!("flv.video_command", value),
            Self::UnknownVideoPacketType(packet_type) => {
                reason!("flv.video_packet_type", packet_type)
            }
            Self::UnexpectedVideoPacketWrapper(packet_type) => {
                reason!("flv.unexpected_video_packet_wrapper", packet_type)
            }
        })
    }
}

pub type FLVResult<T> = Result<T, FLVError>;
