use std::{io, time::SystemTimeError};

use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, SourceLocation, reason};

#[derive(Error, Debug)]
pub enum ChunkMessageError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("unexpected fmt bits: {0:#b}")]
    UnexpectedFmt(u8),
    #[error("unknown message type: {type_id}")]
    UnknownMessageType { type_id: u8 },
    #[error("RTMP message type {header_type} does not match the supplied body")]
    ProtocolControlTypeMismatch {
        header_type: u8,
        body_control_type: Option<u8>,
    },
    #[error(
        "RTMP protocol control requires CSID 2 and message stream 0, got CSID {csid} and message stream {message_stream_id}"
    )]
    InvalidControlRoute { csid: u32, message_stream_id: u32 },
    #[error("invalid chunk stream ID: {0}")]
    InvalidBasicHeader(u32),
    #[error("invalid chunk size: {0}")]
    InvalidChunkSize(u32),
    #[error("invalid bandwidth limit type: {0}")]
    InvalidBandwidthLimit(u8),
    #[error("missing previous header for chunk stream {csid}")]
    NeedContext { csid: u32 },
    #[error("unknown event type: {0}")]
    UnknownEventType(u16),
    #[error("unexpected AMF value: {expected}")]
    UnexpectedAmfType {
        expected: &'static str,
        origin: SourceLocation,
    },
    #[error("expected RTMP command {0}")]
    UnexpectedCommandName(&'static str),
    #[error("unknown amf version: {0}")]
    UnknownAmfVersion(u8),
    #[error("AMF processing failed: {0}")]
    Amf(#[from] amf_formats::errors::AmfError),
    #[error("get system time failed: {0}, this is wired")]
    SystemTimeError(#[from] SystemTimeError),
    #[error("RTMP chunk stream {csid} exceeds the {limit} stream limit")]
    ChannelLimit { csid: u32, limit: usize },
    #[error("RTMP chunk stream {csid} would reserve {total_bytes} bytes, exceeding {limit_bytes}")]
    ReassemblyLimit {
        csid: u32,
        total_bytes: usize,
        limit_bytes: usize,
    },
}

impl Diagnostic for ChunkMessageError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::Amf(ref e) => return e.diagnostic(),
            Self::UnexpectedFmt(fmt) => reason!("rtmp.invalid_fmt", fmt),
            Self::UnknownMessageType { type_id } => reason!("rtmp.unknown_message", type_id),
            Self::ProtocolControlTypeMismatch {
                header_type,
                body_control_type,
            } => {
                let reason = reason!("rtmp.control_type_mismatch", header_type);
                match body_control_type {
                    Some(id) => reason.field("body_control_type", id),
                    None => reason.field("body_control_type", "non_control"),
                }
            }
            Self::InvalidControlRoute {
                csid,
                message_stream_id,
            } => {
                reason!("rtmp.invalid_control_route", csid, message_stream_id)
            }
            Self::InvalidBasicHeader(csid) => reason!("rtmp.invalid_csid", csid),
            Self::InvalidChunkSize(chunk_size) => reason!("rtmp.invalid_chunk_size", chunk_size),
            Self::InvalidBandwidthLimit(kind) => reason!("rtmp.invalid_bandwidth_limit", kind),
            Self::NeedContext { csid } => reason!("rtmp.missing_header", csid),
            Self::UnknownEventType(event_type) => reason!("rtmp.unknown_event", event_type),
            Self::UnexpectedAmfType { origin, .. } => {
                reason!("rtmp.unexpected_amf_type").with_origin(origin)
            }
            Self::UnexpectedCommandName(_) => reason!("rtmp.unexpected_command"),
            Self::UnknownAmfVersion(version) => reason!("rtmp.unknown_amf_version", version),
            Self::SystemTimeError(_) => reason!("rtmp.clock"),
            Self::ChannelLimit { csid, limit } => reason!("rtmp.channel_limit", csid, limit),
            Self::ReassemblyLimit {
                csid,
                total_bytes,
                limit_bytes,
            } => reason!("rtmp.reassembly_limit", csid, total_bytes, limit_bytes),
        })
    }
}

pub type ChunkMessageResult<T> = Result<T, ChunkMessageError>;
