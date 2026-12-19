use std::net::IpAddr;

use utils::net::protocol::Protocol;

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub protocol: Protocol,
    pub local_addr: IpAddr,
    pub local_port: u16,
}
