//! Address selection shared by datagram clients that dial a single peer.

use std::net::{IpAddr, SocketAddr};

use tokio::net::lookup_host;
use url::Host;
use yams_diagnostics::ResultExt;

use crate::errors::{ClientUtilsError, ClientUtilsResult};

/// Keep name lookup failures distinct from socket I/O. The protocol decides
/// how to report a successful lookup that returned no addresses.
/// Resolve IP literals directly, including the opaque IPv4 hosts of
/// non-special URL schemes. IPv6 brackets belong to the wire authority.
pub async fn datagram_peer(host: &Host, port: u16) -> ClientUtilsResult<Option<SocketAddr>> {
    let name = match host {
        Host::Ipv4(ip) => return Ok(Some(SocketAddr::new((*ip).into(), port))),
        Host::Ipv6(ip) => return Ok(Some(SocketAddr::new((*ip).into(), port))),
        Host::Domain(name) => name.as_str(),
    };
    if let Ok(ip) = name.parse::<IpAddr>() {
        return Ok(Some(SocketAddr::new(ip, port)));
    }
    Ok(lookup_host((name, port))
        .await
        .at(ClientUtilsError::DatagramResolve)?
        .next())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn datagram_resolution_keeps_literals_and_wraps_only_lookup_errors() {
        for (host, ip) in [
            (Host::Ipv4(std::net::Ipv4Addr::LOCALHOST), "127.0.0.1"),
            (Host::Ipv6(std::net::Ipv6Addr::LOCALHOST), "::1"),
            (Host::Domain("127.0.0.1".to_owned()), "127.0.0.1"),
        ] {
            assert_eq!(
                datagram_peer(&host, 5000).await.unwrap(),
                Some(SocketAddr::new(ip.parse().unwrap(), 5000))
            );
        }
        // An embedded NUL fails in the local resolver before any DNS I/O.
        let error = datagram_peer(&Host::Domain("invalid\0name".into()), 5000)
            .await
            .unwrap_err();
        assert!(matches!(error, ClientUtilsError::DatagramResolve(_)));
        assert!(yams_diagnostics::find_source::<std::io::Error>(&error).is_some());
    }
}
