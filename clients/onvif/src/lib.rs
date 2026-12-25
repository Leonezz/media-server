//! ONVIF WS-Discovery, Profile S/T SOAP 1.2 client with SSRF origin checks, PTZ control,
//! and RTSP pull URI resolution.

pub mod client;
pub mod discovery;
pub mod errors;

pub use client::{OnvifClient, OnvifClientConfig};
pub use discovery::{
    DiscoveryOptions, MAX_DISCOVERED_DEVICES, MAX_DISCOVERY_DATAGRAM_BYTES, discover_onvif_devices,
};
pub use errors::{OnvifClientError, OnvifClientResult};
