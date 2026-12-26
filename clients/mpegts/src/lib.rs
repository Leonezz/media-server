//! HTTP/HTTPS-TS and UDP/RTP `MP2T` pull clients with `WireTap` lineage.

mod datagram;
pub mod engine;
pub mod errors;
pub mod http_client;
pub mod udp_client;

pub use datagram::DatagramTsDelivery;
pub use engine::MpegTsTapDemuxEngine;
pub use errors::{MpegTsClientError, MpegTsClientResult};
pub use http_client::{HttpTsClient, HttpTsClientConfig, HttpTsPullReport};
pub use udp_client::{UdpTsClient, UdpTsClientConfig, UdpTsMode, UdpTsPullReport};
