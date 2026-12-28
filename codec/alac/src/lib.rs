//! Apple Lossless syntax. The caller owns container framing and passes
//! the bounded magic cookie without a sample entry or FullBox header.
mod config;
mod error;
mod layout;

pub use config::{BitDepth, CompatibleVersion, MagicCookie, SpecificConfig};
pub use error::AlacError;
pub use layout::{ChannelLayoutInfo, ChannelLayoutTag};

#[cfg(test)]
mod tests;
