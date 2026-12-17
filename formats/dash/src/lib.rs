//! Strongly-typed ISO/IEC 23009-1 MPEG-DASH and LL-DASH MPD format crate.

#![forbid(unsafe_code)]

pub mod errors;
pub mod mpd;
pub mod parser;
pub mod types;
pub mod writer;
