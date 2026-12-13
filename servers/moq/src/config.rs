use std::{
    net::{IpAddr, Ipv4Addr},
    num::NonZeroUsize,
    path::PathBuf,
    time::Duration,
};

use moq_proto::moqt_engine::DEFAULT_PENDING_VIDEO_GROUPS;
use quinn_proto::{IdleTimeout, VarInt};

#[derive(Clone, Default)]
pub enum CertificateSource {
    #[default]
    Ephemeral,
    Pem(PemFiles),
}

#[derive(Clone)]
pub struct PemFiles {
    pub(crate) cert: PathBuf,
    pub(crate) key: PathBuf,
}

#[derive(Debug, thiserror::Error)]
#[error("certificate and private key paths must be specified together and nonempty")]
pub struct InvalidCertificatePair;

impl TryFrom<(Option<PathBuf>, Option<PathBuf>)> for CertificateSource {
    type Error = InvalidCertificatePair;

    fn try_from(paths: (Option<PathBuf>, Option<PathBuf>)) -> Result<Self, Self::Error> {
        match paths {
            (None, None) => Ok(Self::Ephemeral),
            (Some(cert), Some(key))
                if !cert.as_os_str().is_empty() && !key.as_os_str().is_empty() =>
            {
                Ok(Self::Pem(PemFiles { cert, key }))
            }
            _ => Err(InvalidCertificatePair),
        }
    }
}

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
