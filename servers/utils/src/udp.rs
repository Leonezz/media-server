//! Shared UDP socket error classification helpers for single-loop server listeners.

use std::io;

/// Returns `true` for transient per-datagram / ICMP-induced UDP `recv_from` errors
/// that must not terminate a shared server listener loop.
#[inline]
pub fn is_transient_udp_recv_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_transient_vs_fatal_udp_recv_errors() {
        for kind in [
            io::ErrorKind::WouldBlock,
            io::ErrorKind::Interrupted,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::HostUnreachable,
            io::ErrorKind::NetworkUnreachable,
        ] {
            assert!(
                is_transient_udp_recv_error(&io::Error::new(kind, "transient")),
                "expected transient for {kind:?}"
            );
        }
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::InvalidInput,
            io::ErrorKind::BrokenPipe,
        ] {
            assert!(
                !is_transient_udp_recv_error(&io::Error::new(kind, "fatal")),
                "expected fatal for {kind:?}"
            );
        }
    }
}
