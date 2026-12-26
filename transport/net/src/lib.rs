//! Shared transport primitives. No HTTP policy, media delivery or session ownership.

pub mod dial;
#[cfg(feature = "dtls")]
pub mod dtls;
pub mod errors;
pub mod tap;
pub mod tls;
