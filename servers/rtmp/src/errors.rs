use std::io;

use codec_common::video::VideoCodecCommon;
use rtmp_formats::{chunk::errors::ChunkMessageError, handshake::errors::HandshakeError};
use stream_center::errors::StreamCenterError;
use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

use crate::engine::RtmpTimeoutKind;

#[with_context]
#[derive(Debug, Error)]
pub enum RtmpServerError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("RTMP session timeout: {0}")]
    Timeout(#[from] RtmpTimeoutKind),
    #[error("RTMP {stage} timed out")]
    OperationTimeout { stage: &'static str },
    #[error("RTMP output budget of {limit_bytes} bytes exceeded")]
    OutputLimit {
        required_bytes: usize,
        pending_bytes: usize,
        limit_bytes: usize,
    },
    #[context]
    #[error("RTMP output flush failed")]
    Flush,
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("RTMP handshake failed")]
    HandshakeFailed(#[from] HandshakeError),
    #[context(from = ChunkMessageError, diagnostic)]
    #[error("RTMP chunk processing failed")]
    ChunkMessage,
    #[context]
    #[error("RTMP aggregate sub-tag failed")]
    Aggregate,
    #[context]
    #[error("RTMP media demultiplexing failed")]
    FlvDemux,
    #[context]
    #[error("RTMP media multiplexing failed")]
    FlvMux,
    #[context]
    #[error("RTMP viewer did not negotiate the audio codec")]
    UnsupportedPlaybackAudio,
    #[error("RTMP cannot carry the selected video codec {0:?}")]
    UnsupportedPlaybackVideo(VideoCodecCommon),
    #[context]
    #[error("RTMP media tag encoding failed")]
    EncodeFlvTag,
    #[error("stream center operation error: {0}")]
    StreamCenterError(#[from] StreamCenterError),
    #[error("media publication failed: {0}")]
    Publish(#[from] stream_center::events::PublishError),
    #[error("invalid stream param: {0}")]
    InvalidStreamParam(#[from] server_utils::params::ParamError),
    #[error("RTMP authorization failed")]
    AuthDenied(#[from] server_utils::auth::AuthError),
}

impl RtmpServerError {
    pub(crate) fn reason(&self) -> Reason {
        match self {
            Self::Io(err) => err.diagnostic().unwrap_or_else(|| reason!("rtmp.io")),
            Self::Timeout(RtmpTimeoutKind::ReadIdle) => reason!("rtmp.read_idle"),
            Self::Timeout(RtmpTimeoutKind::WriteStall {
                pending_bytes,
                timeout_ms,
            }) => reason!(
                "rtmp.write_stall",
                pending_bytes = *pending_bytes,
                timeout_ms = *timeout_ms
            ),
            Self::OperationTimeout { stage } => reason!("rtmp.operation_timeout", stage = *stage),
            Self::OutputLimit {
                required_bytes,
                pending_bytes,
                limit_bytes,
            } => reason!(
                "rtmp.output_limit",
                required_bytes = *required_bytes,
                pending_bytes = *pending_bytes,
                limit_bytes = *limit_bytes
            ),
            Self::Flush(_) => reason!("rtmp.flush"),
            Self::Wire(error) => error.diagnostic().unwrap_or_else(|| reason!("rtmp.wire")),
            Self::HandshakeFailed(error) => error.diagnostic_or("rtmp.handshake"),
            Self::ChunkMessage(e) => e.diagnostic_or("rtmp.chunk"),
            Self::Aggregate(e) => e.diagnostic_or("rtmp.invalid_aggregate"),
            Self::FlvDemux(e) => e.diagnostic_or("rtmp.flv_demux"),
            Self::FlvMux(e) | Self::UnsupportedPlaybackAudio(e) => e.diagnostic_or("rtmp.flv_mux"),
            Self::UnsupportedPlaybackVideo(codec) => reason!(
                "rtmp.unsupported_video_codec",
                codec = codec.get_codec_name()
            ),
            Self::EncodeFlvTag(e) => e.diagnostic_or("rtmp.flv_tag"),
            Self::StreamCenterError(error) => error.reason(),
            Self::Publish(error) => error.reason(),
            Self::InvalidStreamParam(e) => e.diagnostic_or("rtmp.invalid_parameter"),
            Self::AuthDenied(e) => e.reason(),
        }
    }
}

impl Diagnostic for RtmpServerError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(self.reason())
    }
}

pub type RtmpServerResult<T> = Result<T, RtmpServerError>;
