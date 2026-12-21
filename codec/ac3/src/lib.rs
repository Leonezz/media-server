//! AC-3 sync frames and ISO BMFF decoder configuration (ETSI TS 102 366).
//! The frame parser exposes BSI and integrity information without decoding PCM.

mod bsi;
mod config;
#[cfg(feature = "decode")]
pub mod decode;
mod error;
mod frame;

pub use bsi::{BitStreamInfo, ProgramInfo};
pub use config::Ac3Config;
pub use error::Ac3Error;
pub use frame::Ac3Frame;

/// Six 256-sample audio blocks per AC-3 sync frame, per channel.
pub const SAMPLES_PER_FRAME: u32 = 1536;
