use crate::errors::AppError;
use std::{net::IpAddr, path::PathBuf};
use utils::net::protocol::Protocol;

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub server: String,
    pub protocol: Protocol,
    pub local_addr: IpAddr,
    pub local_port: u16,
    pub tls: bool,
    pub ca_cert: Option<PathBuf>,
    pub insecure: bool,
    pub server_name: Option<String>,
}

impl AppConfig {
    pub fn validate(&self) -> Result<(), AppError> {
        self.validated_target().map(drop)
    }

    pub(super) fn validated_target(&self) -> Result<super::Target, AppError> {
        let target = super::parse_target(&self.server, self.tls)?;
        if self.ca_cert.is_some() && self.insecure {
            return Err(AppError::ConflictingTlsOptions);
        }
        Ok(target)
    }
}
