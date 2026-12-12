use std::io;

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
    #[error("stream center operation error: {0}")]
    StreamCenterError(#[from] StreamCenterError),
    #[error("media publication failed: {0}")]
    Publish(#[from] stream_center::events::PublishError),
    #[error("invalid stream param: {0}")]
    InvalidStreamParam(String),
    #[error("authentication denied: {0}")]
    AuthDenied(String),
}

pub type RtmpServerResult<T> = Result<T, RtmpServerError>;
