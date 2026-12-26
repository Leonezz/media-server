//! RIST (VSF TR-06-1 Simple / TR-06-2 Main GRE) pull and push client crate with `WireTap` lineage.

pub mod client;
pub mod errors;

pub use client::{RistClient, RistClientConfig, RistPullReport, RistPushSession};
pub use errors::{RistClientError, RistClientResult};
