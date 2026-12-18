//! Error types and result alias for `rtmp-client`.

use std::time::Duration;

use thiserror::Error;
use yams_diagnostics::with_context;

#[with_context]
#[derive(Debug, Error)]
pub enum RtmpClientError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),
    #[error("rtmp handshake error: {0}")]
    Handshake(#[from] rtmp_formats::handshake::errors::HandshakeError),
    #[error("RTMP chunk processing failed")]
    ChunkMessage,
    #[context(from = flv_formats::errors::FLVError)]
    #[error("RTMP FLV tag encoding failed")]
    FlvFormat,
    #[context(from = flv_adapter::errors::FlvAdapterError)]
    #[error("RTMP FLV media conversion failed")]
    FlvAdapter,
    #[error("AMF processing failed")]
    Amf,
    #[error("wire codec error: {0}")]
    WireCodec(#[from] wire_codec::WireCodecError),
    #[error("invalid RTMP URL: {0}")]
    InvalidUrl(&'static str),
    #[error("RTMP server rejected command ({stage}): code={code}")]
    CommandRejected { stage: &'static str, code: String },
    #[error("RTMP protocol violation: {0}")]
    Protocol(String),
    #[error("RTMP read idle timeout after {0:?}")]
    ReadIdleTimeout(Duration),
    #[error("RTMP write stall timeout after {0:?}")]
    WriteStallTimeout(Duration),
    #[error("unexpected EOF during RTMP {0}")]
    UnexpectedEof(&'static str),
}

pub type RtmpClientResult<T> = Result<T, RtmpClientError>;

// Neither diagnostics nor source chains may include untrusted AMF fields.
impl From<rtmp_formats::chunk::errors::ChunkMessageError> for RtmpClientError {
    fn from(_: rtmp_formats::chunk::errors::ChunkMessageError) -> Self {
        Self::ChunkMessage
    }
}

impl From<amf_formats::errors::AmfError> for RtmpClientError {
    fn from(_: amf_formats::errors::AmfError) -> Self {
        Self::Amf
    }
}
