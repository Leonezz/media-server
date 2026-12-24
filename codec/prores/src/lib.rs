//! Apple ProRes compressed frames, SMPTE RDD 36:2015.
//!
//! A coded frame has one progressive picture or two ordered fields. Component
//! offsets are relative to the start of the frame, including its size field.
#[cfg(feature = "decode")]
pub mod decode;
mod error;
mod frame;
mod header;
mod picture;
mod slice;

pub use error::ProResError;
pub use frame::ProResFrame;
pub use header::{Alpha, Chroma, FieldOrder, FrameHeader};
pub use picture::{Field, Picture};
pub use slice::{Component, Slice};
