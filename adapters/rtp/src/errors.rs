use codec_common::errors::CodecCommonError;
use rtp_formats::{
    codec::{h264::paramters::errors::H264SDPError, mpeg4_generic::errors::RtpMpeg4Error},
    errors::RtpError,
};
use sdp_formats::errors::SDPError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RtpAdapterError {
    #[error("rtp format error: {0}")]
    Rtp(#[from] RtpError),
    #[error("h264 sdp fmtp error: {0}")]
    H264Sdp(#[from] H264SDPError),
    #[error("mpeg4-generic sdp fmtp error: {0}")]
    Mpeg4Sdp(#[from] RtpMpeg4Error),
    #[error("sdp format error: {0}")]
    Sdp(#[from] SDPError),
    #[error("codec common error: {0}")]
    CodecCommon(#[from] CodecCommonError),
    #[error("unsupported rtp encoding name: {0}")]
    UnsupportedEncoding(String),
    #[error("a previous RTP sample is still pending")]
    PendingSample,
    #[error("RTP sample exceeds packetization limits")]
    SampleTooLarge,
    #[error("RTP batch budget cannot hold the next packet ({0} bytes)")]
    BatchTooSmall(usize),
    #[error("invalid media configuration: {0}")]
    InvalidMediaConfiguration(String),
}

pub type RtpAdapterResult<T> = Result<T, RtpAdapterError>;
