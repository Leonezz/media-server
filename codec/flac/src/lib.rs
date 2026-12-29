//! FLAC syntax from RFC 9639. One grammar serves the reader and inspector.
//! A frame header describes the decoded block, not the encoded frame length.
mod codes;
mod error;
mod header;
mod streaminfo;

pub use codes::{BlockCode, ChannelAssignment, DepthCode, RateCode};
pub use error::FlacError;
pub use header::{CodedNumber, FrameBoundary, FrameHeader};
pub use streaminfo::{AudioFormat, StreamInfo};

#[cfg(test)]
mod tests;
