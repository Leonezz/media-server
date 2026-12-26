use std::{
    fmt,
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::Duration,
};

use server_utils::auth::AuthCredential;
use sip_formats::{GbDeviceId, GbMediaTransport};
use sip_proto::{DigestAlgorithm, Gb35114Verifier};

use crate::errors::{Gb28181ServerError, Gb28181ServerResult};

/// Validated configuration for [`crate::Gb28181Server`]. Password and credential are redacted in `Debug`.
#[derive(Clone)]
pub struct Gb28181ServerConfig {
    pub address: IpAddr,
    pub sip_port: u16,
    pub server_id: GbDeviceId,
    pub domain: String,
    pub realm: String,
    pub shared_password: Option<String>,
    pub publish_credential: Option<AuthCredential>,
    pub digest_algorithm: DigestAlgorithm,
    pub nonce_ttl: Duration,
    pub keepalive_timeout: Duration,
    pub auto_invite_channels: bool,
    pub preferred_media_transport: GbMediaTransport,
    pub announced_media_ip: Option<IpAddr>,
    pub app_name: String,
    pub gb35114_verifier: Option<Arc<dyn Gb35114Verifier>>,
}

impl Default for Gb28181ServerConfig {
    fn default() -> Self {
        Self {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            sip_port: 5060,
            server_id: GbDeviceId::try_new("34020000002000000001").expect("valid default id"),
            domain: "3402000000".to_owned(),
            realm: "3402000000".to_owned(),
            shared_password: None,
            publish_credential: None,
            digest_algorithm: DigestAlgorithm::Md5,
            nonce_ttl: Duration::from_secs(60),
            keepalive_timeout: Duration::from_secs(60),
            auto_invite_channels: true,
            preferred_media_transport: GbMediaTransport::Udp,
            announced_media_ip: None,
            app_name: "gb28181".to_owned(),
            gb35114_verifier: None,
        }
    }
}

impl Gb28181ServerConfig {
    pub fn validate(&self) -> Gb28181ServerResult<()> {
        if self.domain.is_empty() || self.realm.is_empty() || self.app_name.is_empty() {
            return Err(Gb28181ServerError::InvalidConfig(
                "domain, realm, and app_name must be non-empty",
            ));
        }
        if self.keepalive_timeout.is_zero() || self.nonce_ttl.is_zero() {
            return Err(Gb28181ServerError::InvalidConfig(
                "keepalive_timeout and nonce_ttl must be positive",
            ));
        }
        if let Some(ip) = self.announced_media_ip
            && (ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_ipv4() != self.address.is_ipv4()
                || matches!(ip, IpAddr::V4(v4) if v4.is_broadcast()))
        {
            return Err(Gb28181ServerError::InvalidConfig(
                "announced_media_ip must be a unicast address in the listener address family",
            ));
        }
        if self.address.is_unspecified() && self.announced_media_ip.is_none() {
            return Err(Gb28181ServerError::InvalidConfig(
                "announced_media_ip must be explicitly set when binding an unspecified address",
            ));
        }
        Ok(())
    }

    pub fn media_ip_for(&self, bound_ip: IpAddr) -> IpAddr {
        self.announced_media_ip.unwrap_or(bound_ip)
    }
}

impl fmt::Debug for Gb28181ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Gb28181ServerConfig")
            .field("address", &self.address)
            .field("sip_port", &self.sip_port)
            .field("server_id", &self.server_id)
            .field("domain", &self.domain)
            .field("realm", &self.realm)
            .field("has_password", &self.shared_password.is_some())
            .field("has_publish_credential", &self.publish_credential.is_some())
            .field("digest_algorithm", &self.digest_algorithm)
            .field("keepalive_timeout", &self.keepalive_timeout)
            .field("auto_invite_channels", &self.auto_invite_channels)
            .field("preferred_media_transport", &self.preferred_media_transport)
            .field("announced_media_ip", &self.announced_media_ip)
            .field("app_name", &self.app_name)
            .field("has_gb35114_verifier", &self.gb35114_verifier.is_some())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_unspecified_bind_without_announced_media_ip() {
        let mut cfg = Gb28181ServerConfig {
            address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            announced_media_ip: None,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());

        for ip in ["0.0.0.0", "224.0.0.5", "255.255.255.255", "::1"] {
            cfg.announced_media_ip = Some(ip.parse().unwrap());
            assert!(cfg.validate().is_err(), "{ip}");
        }
        cfg.announced_media_ip = Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)));
        assert!(cfg.validate().is_ok());
        assert_eq!(
            cfg.media_ip_for(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10))
        );
    }
}
