//! Apple Lossless syntax. Callers establish the byte boundaries of the
//! configuration and of each independent packet.
mod audio;
mod config;
#[cfg(feature = "decode")]
mod decode;
mod error;
mod layout;
mod packet;
mod residual;

pub use audio::{
    AudioData, AudioElement, ChannelMix, Compressed, PredictionMode, Predictor, ShiftedBytes,
    Verbatim,
};
pub use config::{BitDepth, CompatibleVersion, MagicCookie, SpecificConfig};
pub use error::AlacError;
pub use layout::{ChannelLayoutInfo, ChannelLayoutTag};
pub use packet::{DataStream, Element, ElementBody, ElementKind, Fill, Packet};
pub use residual::{GolombCode, Residual, ResidualStream};

#[cfg(test)]
mod tests;
