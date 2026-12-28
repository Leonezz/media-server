//! Enhanced AC-3 (ETSI TS 102 366, Annex E and Annex F.6).
//! The shared sync word and bitstream-ID position do not imply the
//! legacy AC-3 size, CRC partitions or fixed six-block frame length.
mod bsi;
mod config;
mod frame;
mod mixing;
mod packet;

pub use packet::{Eac3Aggregate, Eac3Packet};

pub use bsi::EnhancedBitStreamInfo;
pub use frame::{Eac3Frame, Eac3StreamType};

pub use config::{Eac3Config, IndependentSubstream};

use crate::Ac3Error;

fn bitstream_id(value: u64) -> Result<u8, Ac3Error> {
    match value {
        11..=16 => Ok(value as u8),
        _ => Err(Ac3Error::UnsupportedEac3Bsid(value as u8)),
    }
}
