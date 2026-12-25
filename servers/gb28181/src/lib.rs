//! GB/T 28181 / GB 35114 SIP server with UDP/TCP signaling, RFC 4571 TCP/UDP PS-RTP ingest,
//! typed control handle, and RAII `StreamCenter` publication ownership.

pub mod config;
pub mod errors;
pub mod server;

pub use config::Gb28181ServerConfig;
pub use errors::{Gb28181ServerError, Gb28181ServerResult};
pub use server::{Gb28181ControlHandle, Gb28181Server, LiveInviteInfo, PreparedGb28181Server};
pub use sip_formats::GbMediaTransport;
