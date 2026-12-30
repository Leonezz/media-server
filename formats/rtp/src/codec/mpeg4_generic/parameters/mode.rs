use crate::codec::mpeg4_generic::errors::RtpMpeg4Error;
use std::{fmt, str::FromStr};
use wire_codec::InspectLabel;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "rtp.mpeg4.mode", spec = media_standards::RFC3640, clause = "4.1")]
pub enum Mode {
    /// Generic mode with the access unit layout signaled by format parameters.
    #[default]
    #[inspect(value = "generic", clause = "3.3.2")]
    Generic,
    /// Constant bit rate CELP audio with fixed-size access units.
    #[inspect(value = "CELP-cbr", clause = "3.3.3")]
    CELPcbr,
    /// Variable bit rate CELP audio with per-unit size information.
    #[inspect(value = "CELP-vbr", clause = "3.3.4")]
    CELPvbr,
    /// Low bit rate AAC with six-bit access unit sizes.
    #[inspect(value = "AAC-lbr", clause = "3.3.5")]
    AAClbr,
    /// High bit rate AAC with thirteen-bit access unit sizes.
    #[inspect(value = "AAC-hbr", clause = "3.3.6")]
    AAChbr,
}

impl FromStr for Mode {
    type Err = RtpMpeg4Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "generic" => Ok(Self::Generic),
            "celp-cbr" => Ok(Self::CELPcbr),
            "celp-vbr" => Ok(Self::CELPvbr),
            "aac-lbr" => Ok(Self::AAClbr),
            "aac-hbr" => Ok(Self::AAChbr),
            _ => Err(RtpMpeg4Error::InvalidMode),
        }
    }
}

impl From<&Mode> for &str {
    fn from(value: &Mode) -> Self {
        match value {
            Mode::Generic => "generic",
            Mode::CELPcbr => "CELP-cbr",
            Mode::CELPvbr => "CELP-vbr",
            Mode::AAClbr => "AAC-lbr",
            Mode::AAChbr => "AAC-hbr",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s: &str = self.into();
        write!(f, "{}", s)
    }
}
