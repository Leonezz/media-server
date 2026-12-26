use std::{
    net::{IpAddr, Ipv4Addr},
    num::NonZeroUsize,
    time::Duration,
};

use moq_proto::moqt_engine::DEFAULT_PENDING_VIDEO_GROUPS;
use moq_quinn_proto::{IdleTimeout, VarInt};
pub use server_utils::tls::{CertificateSource, InvalidCertificatePair, PemFiles};

#[derive(Clone)]
pub struct MoqServerConfig {
    pub address: IpAddr,
    pub port: u16,
    pub webtransport_path: String,
    pub certificate: CertificateSource,
    pub max_concurrent_sessions: NonZeroUsize,
    pub max_pending_video_groups: NonZeroUsize,
    pub setup_timeout: Duration,
    pub idle_timeout: IdleTimeout,
}

impl Default for MoqServerConfig {
    fn default() -> Self {
        Self {
            address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: 4443,
            webtransport_path: "/moq".to_owned(),
            certificate: CertificateSource::Ephemeral,
            max_concurrent_sessions: NonZeroUsize::new(2048).unwrap(),
            max_pending_video_groups: DEFAULT_PENDING_VIDEO_GROUPS,
            setup_timeout: Duration::from_secs(5),
            idle_timeout: VarInt::from_u32(30_000).into(),
        }
    }
}
