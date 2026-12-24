use std::{net::IpAddr, path::PathBuf};

use utils::net::protocol::Protocol;

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub protocol: Protocol,
    pub local_addr: IpAddr,
    pub local_port: u16,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
}
