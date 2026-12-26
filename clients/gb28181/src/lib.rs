//! GB/T 28181 SIP device/camera client pushing PS-RTP (`MP2P`) over UDP or RFC 4571 TCP.

pub mod client;
pub mod errors;

pub use client::{Gb28181ClientConfig, Gb28181DeviceClient, Gb28181TargetUrl};
pub use errors::{Gb28181ClientError, Gb28181ClientResult};
