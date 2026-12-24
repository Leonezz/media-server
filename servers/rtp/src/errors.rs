use std::io;
use thiserror::Error;
use yams_diagnostics::{Diagnostic, FailureCount, Reason, log_failure};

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
    pub fn malformed(
        &mut self,
        track_index: usize,
        rtcp: bool,
        bytes: usize,
        error: &RtpSessionError,
    ) {
        let failures = if rtcp { &mut self.rtcp } else { &mut self.rtp };
        if let Some(count) = failures.record() {
            log_failure!(
                DEBUG,
                "rtp.decode",
                error,
                error.diagnostic_or("rtp.malformed"),
                "Discarding malformed track packet",
                track_index = track_index,
                rtcp = rtcp,
                bytes = bytes,
                count = count
            );
        }
    }
}

pub type RtpSessionResult<T> = Result<T, RtpSessionError>;
