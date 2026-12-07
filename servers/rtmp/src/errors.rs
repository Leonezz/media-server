use std::{backtrace::Backtrace, io};

use flv_adapter::errors::FlvAdapterError;
use rtmp_formats::{chunk::errors::ChunkMessageError, handshake::errors::HandshakeError};
use stream_center::errors::StreamCenterError;
use thiserror::Error;
use wire_codec::WireCodecError;

#[derive(Debug, Error)]
pub enum RtmpServerError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("handshake failed: {0:?}")]
    HandshakeFailed(#[from] HandshakeError),
    #[error("chunk message read failed: {0:?}")]
    ChunkMessageReadFailed(#[from] ChunkMessageError),
    #[error("flv tag demux error: {0}")]
    FlvDemuxError(#[from] flv_formats::errors::FLVError),
    #[error("flv adapter error: {0}")]
    FlvAdapterError(#[from] FlvAdapterError),
    #[error("stream center operation error")]
    StreamCenterError(#[from] StreamCenterError),
    #[error("channel send data failed, {backtrace}")]
    ChannelSendFailed { backtrace: Backtrace },
    #[error("invalid stream param: {0}")]
    InvalidStreamParam(String),
    #[error("stream is gone")]
    StreamIsGone,
    #[error("video codec demux failed: {0}")]
    VideoCodecDemuxFailed(String),
    #[error("video codec mux failed: {0}")]
    VideoCodecMuxFailed(String),
    #[error("authentication denied: {0}")]
    AuthDenied(String),
}

pub type RtmpServerResult<T> = Result<T, RtmpServerError>;
