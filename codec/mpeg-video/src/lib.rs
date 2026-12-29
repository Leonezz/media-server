//! MPEG elementary video syntax. The caller supplies a bounded sample
//! or configuration record and chooses the syntax from stream evidence.
//! Start-code values are local to that syntax.
mod codepoint;
mod dc;
mod error;
pub mod h262;
mod motion;
mod raster;
mod start;
#[cfg(feature = "decode")]
mod transform;
pub mod visual;

pub use error::{VideoError, VideoResult};
