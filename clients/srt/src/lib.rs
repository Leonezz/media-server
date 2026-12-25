//! SRT v1.5 pull and push client crate with `WireTap` redaction and MPEG-TS lineage.

pub mod client;
pub mod errors;

pub use client::{SrtClient, SrtClientConfig, SrtPullReport, SrtPushSession};
pub use errors::{SrtClientError, SrtClientResult};
