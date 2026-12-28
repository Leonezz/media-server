//! Common frame boundaries and independently verified audio information.
use super::{AudioConfig, Bytes, ViewDescriptor};

/// The checked frame supplies its own clock. Do not infer it from the
/// transport timescale or from a declaration on a different track.
#[derive(Debug, Clone)]
pub(crate) struct FrameInfo {
    pub config: AudioConfig,
    pub rate: u32,
    pub samples: u32,
    pub channels: u8,
    pub bitrate: u32,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum FrameError {
    #[error("Invalid audio specific configuration")]
    Aac(#[from] codec_aac::errors::AACCodecError),
    #[error("Invalid Opus record")]
    Opus(#[from] codec_opus::errors::OpusCodecError),
    #[error("Invalid Layer III frame")]
    Mp3(#[from] codec_mp3::Mp3Error),
    #[error("Invalid AC-3 or E-AC-3 access unit")]
    Ac3(#[from] codec_ac3::Ac3Error),
}

impl FrameError {
    /// Recoverable failures stay with their indexed record. Only include
    /// fields explicitly selected by the codec, never the raw error text.
    pub(crate) fn report(&self) -> yams_diagnostics::DiagnosticReport {
        use yams_diagnostics::{Diagnostic, DiagnosticReport};
        DiagnosticReport::capture(self).with_fallback(self.diagnostic_or("audio.frame"))
    }
}

impl yams_diagnostics::Diagnostic for FrameError {
    fn diagnostic(&self) -> Option<yams_diagnostics::Reason> {
        match self {
            Self::Aac(error) => error.diagnostic(),
            Self::Opus(error) => error.diagnostic(),
            Self::Mp3(error) => error.diagnostic(),
            Self::Ac3(error) => error.diagnostic(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Framing {
    pub length: fn(&[u8]) -> Result<Option<usize>, FrameError>,
    pub parse: fn(Bytes) -> Result<ParsedFrame, FrameError>,
    pub views: &'static [ViewDescriptor],
}

/// The header can still locate the next access unit after a checksum failure.
/// Only a verified frame can establish decoder state.
pub(crate) struct ParsedFrame {
    pub info: FrameInfo,
    pub checksum: Result<(), FrameError>,
}

impl ParsedFrame {
    pub fn verified(self) -> Result<FrameInfo, FrameError> {
        self.checksum?;
        Ok(self.info)
    }
}

impl Framing {
    pub fn read(&self, bytes: Bytes) -> Result<FrameInfo, FrameError> {
        (self.parse)(bytes)?.verified()
    }
}
