//! Address selection shared by datagram clients that dial a single peer.

use std::net::{IpAddr, SocketAddr};

use tokio::net::lookup_host;
use yams_diagnostics::ResultExt;

use crate::errors::{ClientUtilsError, ClientUtilsResult};

/// Keep name lookup failures distinct from socket I/O. The protocol decides
/// how to report a successful lookup that returned no addresses.
pub async fn datagram_peer(host: &str, port: u16) -> ClientUtilsResult<Option<SocketAddr>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(Some(SocketAddr::new(ip, port)));
    }
    Ok(lookup_host((host, port))
        .await
        .at(ClientUtilsError::DatagramResolve)?
        .next())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn datagram_resolution_keeps_literals_and_wraps_only_lookup_errors() {
        for ip in ["127.0.0.1", "::1"] {
            assert_eq!(
                datagram_peer(ip, 5000).await.unwrap(),
                Some(SocketAddr::new(ip.parse().unwrap(), 5000))
            );
        }
        // An embedded NUL fails in the local resolver before any DNS I/O.
        let error = datagram_peer("invalid\0name", 5000).await.unwrap_err();
        assert!(matches!(error, ClientUtilsError::DatagramResolve(_)));
        assert!(yams_diagnostics::find_source::<std::io::Error>(&error).is_some());
    }
}
