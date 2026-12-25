use std::{io, time::Duration};

use client_utils::errors::ClientUtilsError;
use mpegts_adapter::MpegTsAdapterError;
use mpegts_formats::MpegTsFormatError;
use rtp_adapter::mp2t::BridgeError;
use rtp_formats::errors::RtpError;
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum MpegTsClientError {
    #[error("client utils error: {0}")]
    ClientUtils(#[from] ClientUtilsError),

    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("mpegts adapter error: {0}")]
    Adapter(#[from] MpegTsAdapterError),

    #[error("mpegts format error: {0}")]
    Format(#[from] MpegTsFormatError),

    #[error("rtp format error: {0}")]
    Rtp(#[from] RtpError),

    #[error("rtp mp2t bridge error: {0}")]
    Bridge(#[from] BridgeError),

    #[error("invalid MPEG-TS target URL: {0}")]
    InvalidUrl(&'static str),

    #[error("invalid MPEG-TS client configuration: {0}")]
    InvalidConfig(&'static str),

    #[error("read idle timeout after {0:?}")]
    ReadIdleTimeout(Duration),

    #[error("unexpected HTTP status {0} pulling MPEG-TS stream")]
    HttpStatus(u16),

    #[error("invalid UDP MPEG-TS datagram payload ({0} bytes)")]
    InvalidDatagram(usize),
}

pub type MpegTsClientResult<T> = Result<T, MpegTsClientError>;

impl Diagnostic for MpegTsClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::ClientUtils(ref e) => e.reason(),
            Self::Io(ref e) => return e.diagnostic(),
            Self::Adapter(ref e) => return e.diagnostic(),
            Self::Format(ref e) => return e.diagnostic(),
            Self::Rtp(ref e) => return e.diagnostic(),
            Self::Bridge(ref e) => return e.diagnostic(),
            Self::InvalidUrl(_) => reason!("mpegts_client.invalid_url"),
            Self::InvalidConfig(_) => reason!("mpegts_client.invalid_config"),
            Self::ReadIdleTimeout(d) => {
                reason!(
                    "mpegts_client.read_idle_timeout",
                    timeout_ms = d.as_millis() as u64
                )
            }
            Self::HttpStatus(status) => reason!("mpegts_client.http_status", status),
            Self::InvalidDatagram(len) => reason!("mpegts_client.invalid_datagram", len),
        })
    }
}
