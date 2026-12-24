//! Error types and result alias for `rtmp-client`.

use std::time::Duration;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum RtmpClientError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),
    #[error("rtmp handshake error: {0}")]
    Handshake(#[from] rtmp_formats::handshake::errors::HandshakeError),
    #[context(from = rtmp_formats::chunk::errors::ChunkMessageError, diagnostic)]
    #[error("RTMP chunk processing failed")]
    ChunkMessage,
    #[context(from = flv_formats::errors::FLVError, diagnostic)]
    #[error("RTMP FLV tag encoding failed")]
    FlvFormat,
    #[context(from = flv_adapter::errors::FlvAdapterError, diagnostic)]
    #[error("RTMP FLV media conversion failed")]
    FlvAdapter,
    #[context(from = amf_formats::errors::AmfError, diagnostic)]
    #[error("AMF processing failed")]
    Amf,
    #[error("wire codec error: {0}")]
    WireCodec(#[from] wire_codec::WireCodecError),
    #[error("invalid RTMP URL: {0}")]
    InvalidUrl(&'static str),
    #[error("RTMP playback temporarily unavailable ({stage})")]
    PlayBusy { stage: &'static str },
    #[error("RTMP stream not found ({stage})")]
    PlayNotFound { stage: &'static str },
    #[error("RTMP publication temporarily unavailable ({stage})")]
    PublishBusy {
        stage: &'static str,
        code: &'static str,
    },
    #[error("RTMP server rejected command ({stage}): code={code}")]
    CommandRejected {
        stage: &'static str,
        code: &'static str,
    },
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

impl Diagnostic for RtmpClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Io(e) => return e.diagnostic(),
            Self::ClientUtils(e) => e.reason(),
            Self::Handshake(e) => return e.diagnostic(),
            Self::ChunkMessage(e) => e.diagnostic_or("rtmp.chunk"),
            Self::FlvFormat(e) => e.diagnostic_or("rtmp.flv_tag"),
            Self::FlvAdapter(e) => e.diagnostic_or("rtmp.flv_adapter"),
            Self::Amf(e) => e.diagnostic_or("rtmp.amf"),
            Self::WireCodec(e) => return e.diagnostic(),
            Self::InvalidUrl(_) => reason!("rtmp.url"),
            Self::PlayBusy { stage } => reason!("rtmp.play_busy", stage = *stage),
            Self::PlayNotFound { stage } => reason!("rtmp.play_not_found", stage = *stage),
            Self::PublishBusy { stage, code } => {
                reason!("rtmp.publish_busy", stage = *stage, status = *code)
            }
            Self::CommandRejected { stage, code } => {
                reason!("rtmp.command_rejected", stage = *stage, status = *code)
            }
            Self::Protocol(_) => reason!("rtmp.protocol"),
            Self::ReadIdleTimeout(timeout) => {
                reason!("rtmp.read_idle", timeout_ms = millis(*timeout))
            }
            Self::WriteStallTimeout(timeout) => {
                reason!("rtmp.write_stall", timeout_ms = millis(*timeout))
            }
            Self::UnexpectedEof(stage) => reason!("rtmp.unexpected_eof", stage = *stage),
        })
    }
}

fn millis(timeout: Duration) -> u64 {
    timeout.as_millis().try_into().unwrap_or(u64::MAX)
}
