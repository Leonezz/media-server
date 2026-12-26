use std::io;
use thiserror::Error;
use yams_diagnostics::{Diagnostic, FailureCount, Reason};

#[derive(Debug, Error)]
pub enum RtpSessionError {
    #[error("io error: {0}")]
    IoError(#[from] io::Error),
    #[error("RTP format error: {0}")]
    RtpFormatError(#[from] rtp_formats::errors::RtpError),
    #[error("SRTP error: {0}")]
    Srtp(#[from] crate::srtp::SrtpError),
}

impl Diagnostic for RtpSessionError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::IoError(e) => e.diagnostic(),
            Self::RtpFormatError(e) => e.diagnostic(),
            Self::Srtp(e) => e.diagnostic(),
        }
    }
}

/// Each track samples malformed RTP and RTCP independently. Call only when
/// the packet is discarded here and the session will continue.
#[derive(Debug, Default)]
pub struct PacketDrops {
    rtp: FailureCount,
    rtcp: FailureCount,
}

impl PacketDrops {
    /// Return the cumulative count when the driver should emit a sample.
    pub fn record(&mut self, rtcp: bool) -> Option<u64> {
        if rtcp {
            self.rtcp.record()
        } else {
            self.rtp.record()
        }
    }
}

pub type RtpSessionResult<T> = Result<T, RtpSessionError>;
