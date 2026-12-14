//! Strongly-typed ISO/IEC 23009-1 MPEG-DASH and LL-DASH MPD format crate.

pub mod errors;
pub mod mpd;
pub mod parser;
pub mod types;
pub mod writer;

pub use errors::{DashFormatError, DashFormatResult};
pub use mpd::Mpd;
pub use parser::parse_mpd;
pub use writer::{render_mpd, write_mpd};
