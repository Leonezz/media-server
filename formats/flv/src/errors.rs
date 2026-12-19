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
    #[error("unknown fourcc: {0}")]
    UnknownFourCC(String),
    #[error("unknown audio packet type: {0}")]
    UnknownAudioPacketType(u8),
    #[error("unknown multi track type: {0}")]
    UnknownMultiTrackType(u8),
    #[error("unknown audio channel order: {0}")]
    UnknownChannelOrder(u8),
    #[error("unknown audio channel: {0}")]
    UnknownAudioChannel(u8),
    #[error("unknown audio packet mod ex type: {0}")]
    UnknownAudioPacketModExType(u8),
    #[error("unknown video packet mod ex type: {0}")]
    UnknownVideoPacketModExType(u8),
    #[error("unknown video command type: {0}")]
    UnknownVideoCommandType(u8),
    #[error("unknown video packet type: {0}")]
    UnknownVideoPacketType(u8),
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
            Self::InconsistentHeader(_) => reason!("flv.inconsistent_header"),
            Self::UnexpectedValue(_) => reason!("flv.unexpected_value"),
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
            Self::UnknownChannelOrder(value) => reason!("flv.channel_order", value),
            Self::UnknownAudioChannel(channel) => reason!("flv.audio_channel", channel),
            Self::UnknownAudioPacketModExType(value) => reason!("flv.audio_modex_type", value),
            Self::UnknownVideoPacketModExType(value) => reason!("flv.video_modex_type", value),
            Self::UnknownVideoCommandType(value) => reason!("flv.video_command", value),
            Self::UnknownVideoPacketType(packet_type) => {
                reason!("flv.video_packet_type", packet_type)
            }
        })
    }
}

pub type FLVResult<T> = Result<T, FLVError>;
