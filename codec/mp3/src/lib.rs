//! MPEG-1/2 Audio Layer III frame syntax, including the low-rate MPEG-2.5 extension.
//!
//! A physical frame can carry bytes for a later frame and borrow bytes from earlier
//! frames. Parsing a frame therefore does not claim that it is independently decodable.

#[cfg(feature = "decode")]
pub mod decode;
mod error;
mod frame;
mod header;
mod side_info;

pub use error::Mp3Error;
pub use frame::Mp3Frame;
pub use header::{ChannelMode, Emphasis, Mp3Config, Mp3Header, MpegVersion};
pub use side_info::{BlockType, GranuleChannel, SideInfo, Window};

#[cfg(test)]
mod tests;
