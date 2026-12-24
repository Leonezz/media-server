//! One protocol client and one owned stream-center resource per transfer.
//!
//! Each transfer owns its media bridge and confirms local resource release.
//! Protocol clients own their bounded transport cleanup.

mod endpoint;
mod error;
mod pull;
mod push;
mod session;

pub use endpoint::{Pull, Push};
pub use error::RelayError;
pub use session::{SessionEnd, SessionReport};
