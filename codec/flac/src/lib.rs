//! FLAC syntax from RFC 9639. One grammar serves the reader and inspector.
//! A frame header describes the decoded block, not the encoded frame length.
mod codes;
mod comments;
#[cfg(feature = "decode")]
mod decode;
mod error;
mod frame;
mod header;
mod layout;
mod residual;
mod streaminfo;
mod subframe;

pub use codes::{BlockCode, ChannelAssignment, DepthCode, RateCode, ResidualMethod};
pub use comments::{Comment, VorbisComment};
pub use error::FlacError;
pub use frame::Frame;
pub use header::{CodedNumber, FrameBoundary, FrameHeader};
pub use layout::{ChannelMask, Speaker};
pub use residual::{Partition, Residual, ResidualCoding};
pub use streaminfo::{AudioFormat, StreamInfo};
pub use subframe::{LinearPrediction, Prediction, Samples, Subframe};

#[cfg(test)]
mod tests;
