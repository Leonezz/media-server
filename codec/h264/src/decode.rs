//! Progressive AVC picture decoding (ITU-T H.264, clauses 7–9).
//!
//! The decoder consumes complete, explicitly identified access units, each
//! with its own parameter-set snapshot. It does not own a demuxer or clock.

mod entropy;

use thiserror::Error;
use wire_codec::WireCodecError;

use crate::errors::H264CodecError;

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("AVC picture header")]
    Header(#[from] H264CodecError),
    #[error("AVC slice data")]
    Wire(#[from] WireCodecError),
    #[error("invalid AVC {0}")]
    Invalid(&'static str),
    #[error("unsupported AVC {0}")]
    Unsupported(&'static str),
    #[error("AVC {0} budget exceeded")]
    Limit(&'static str),
    #[error("AVC reference unavailable in L{list} at index {index}")]
    MissingReference { list: usize, index: u8 },
    #[error("AVC picture decode cancelled")]
    Cancelled,
    #[error("AVC slice {slice}, macroblock {address}")]
    Macroblock {
        slice: u32,
        address: usize,
        #[source]
        source: Box<DecodeError>,
    },
}

type Result<T> = std::result::Result<T, DecodeError>;
