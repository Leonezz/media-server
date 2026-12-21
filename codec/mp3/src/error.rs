use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::MpegVersion;

#[derive(Debug, Error)]
pub enum Mp3Error {
    #[error("MPEG audio wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("Layer III CRC {actual:#06x} does not match calculated {expected:#06x}")]
    Crc { expected: u16, actual: u16 },
    #[error("invalid MPEG sync word {0:#x}, expected 0x7ff")]
    InvalidSync(u16),
    #[error("reserved MPEG audio version 1")]
    ReservedVersion,
    #[error("reserved MPEG audio layer 0")]
    ReservedLayer,
    #[error("unsupported MPEG audio Layer {0}, expected Layer III")]
    UnsupportedLayer(u8),
    #[error("free-format MPEG audio needs an external frame boundary")]
    UnsupportedFreeFormat,
    #[error("invalid MPEG bitrate index 15")]
    InvalidBitrate,
    #[error("reserved MPEG sampling frequency index 3")]
    InvalidFrequency,
    #[error("{sample_rate} Hz is not a valid {version:?} sample rate")]
    InvalidSampleRate {
        version: MpegVersion,
        sample_rate: u32,
    },
    #[error("invalid Layer III channel count {0}, expected 1 or 2")]
    InvalidChannels(u8),
    #[error("reserved MPEG audio emphasis 2")]
    ReservedEmphasis,
    #[error("Layer III big_values {0} exceeds 288 sample pairs")]
    InvalidBigValues(u16),
    #[error("Layer III switched block must have nonzero block_type")]
    InvalidBlockType,
    #[error(
        "Layer III main data needs {required_bits} bits, frame and reservoir provide {available_bits}"
    )]
    MainDataOverflow {
        required_bits: usize,
        available_bits: usize,
    },
}

impl Diagnostic for Mp3Error {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref err) => return err.diagnostic(),
            Self::Crc { expected, actual } => reason!("mp3.crc", expected, actual),
            Self::InvalidSync(sync) => reason!("mp3.sync", sync),
            Self::ReservedVersion => reason!("mp3.reserved_version"),
            Self::ReservedLayer => reason!("mp3.reserved_layer"),
            Self::UnsupportedLayer(layer) => reason!("mp3.unsupported_layer", layer),
            Self::UnsupportedFreeFormat => reason!("mp3.free_format"),
            Self::InvalidBitrate => reason!("mp3.bitrate_index"),
            Self::InvalidFrequency => reason!("mp3.sampling_frequency_index"),
            Self::InvalidSampleRate {
                version,
                sample_rate,
            } => {
                reason!("mp3.sample_rate", version_id = version as u8, sample_rate)
            }
            Self::InvalidChannels(channels) => reason!("mp3.channels", channels),
            Self::ReservedEmphasis => reason!("mp3.emphasis"),
            Self::InvalidBigValues(pairs) => reason!("mp3.big_values", pairs),
            Self::InvalidBlockType => reason!("mp3.block_type"),
            Self::MainDataOverflow {
                required_bits,
                available_bits,
            } => {
                reason!("mp3.main_data_overflow", required_bits, available_bits)
            }
        })
    }
}
