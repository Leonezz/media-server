//! SRT v1.5 UDP ingest and egress server crate.

pub mod config;
pub mod errors;
pub mod obs;
pub mod server;
pub mod session;

pub use config::SrtServerConfig;
pub use errors::{SrtServerError, SrtServerResult};
pub use obs::{SrtSessionNode, SrtSessionObs, SrtSessionSnapshot};
pub use server::PreparedSrtServer;
