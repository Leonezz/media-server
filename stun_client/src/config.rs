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
        if self.server.trim().is_empty() {
            return Err(AppError::InvalidServer);
        }
        if self.ca_cert.is_some() && self.insecure {
            return Err(AppError::ConflictingTlsOptions);
        }
        Ok(())
    }
}
