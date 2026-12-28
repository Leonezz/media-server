//! AC-3 and Enhanced AC-3 sync frames and ISO BMFF decoder configuration (ETSI TS 102 366).
//! The frame parser exposes BSI and integrity information without decoding PCM.

mod bsi;
mod channel;
mod config;
#[cfg(feature = "decode")]
pub mod decode;
mod eac3;
mod error;
mod frame;
mod trailer;

pub use bsi::{BitStreamInfo, ProgramInfo};
pub use channel::{Channel, Eac3ChannelLocations, Eac3ChannelMap};
pub use config::Ac3Config;
pub use eac3::{
    Eac3Config, Eac3Frame, Eac3Packet, Eac3Program, Eac3ProgramId, Eac3Route, Eac3StreamType,
    EnhancedBitStreamInfo, IndependentSubstream,
};
pub use error::Ac3Error;
#[cfg(feature = "decode")]
pub use error::Eac3Feature;
pub use frame::Ac3Frame;

/// Six 256-sample audio blocks per AC-3 sync frame, per channel.
pub const SAMPLES_PER_FRAME: u32 = 1536;
