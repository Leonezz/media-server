//! Sans-IO DTLS 1.2 server wrapper built on `dimpl` (pure-Rust `rust-crypto` backend).

use std::{sync::Arc, time::Instant};

use dimpl::{
    Config, Dtls, DtlsCertificate, KeyingMaterial, Output, SrtpProfile, crypto::rust_crypto,
};

use crate::{
    cert::format_sha256_fingerprint,
    errors::{WebRtcServerError, WebRtcServerResult},
};

/// Result of driving the DTLS state machine on an incoming packet or timeout.
#[derive(Debug, Default)]
pub struct DtlsPollResult {
    /// Outgoing DTLS records to send on the UDP socket.
    pub outgoing_packets: Vec<Vec<u8>>,
    /// Next retransmission timeout deadline, if any.
    pub next_timeout: Option<Instant>,
    /// Peer leaf certificate SHA-256 fingerprint (uppercase colon-separated), once received.
    pub peer_fingerprint: Option<String>,
    /// Exported DTLS-SRTP keying material & negotiated profile, once handshake completes.
    pub srtp_keys: Option<(Vec<u8>, SrtpProfile)>,
    /// True once `Output::Connected` is emitted.
    pub connected: bool,
    /// True if peer sent `close_notify`.
    pub closed: bool,
}

/// Sans-IO DTLS endpoint for a single WebRTC session.
pub struct DtlsSession {
    dtls: Dtls,
    is_server: bool,
    connected: bool,
    peer_fingerprint: Option<String>,
    poll_buf: Vec<u8>,
}

impl DtlsSession {
    /// Create a DTLS 1.2 server session (`a=setup:passive`).
    pub fn new_server(cert: DtlsCertificate) -> WebRtcServerResult<Self> {
        let config = Arc::new(
            Config::builder()
                .with_crypto_provider(rust_crypto::default_provider())
                .build()
                .map_err(|e| WebRtcServerError::Dtls(format!("dtls config failed: {}", e)))?,
        );
        let dtls = Dtls::new_12(config, cert, Instant::now());
        Ok(Self {
            dtls,
            is_server: true,
            connected: false,
            peer_fingerprint: None,
            poll_buf: vec![0u8; 4096],
        })
    }

    /// Create a DTLS 1.2 client session (`a=setup:active`), used when the Offer specifies
    /// `a=setup:passive` (RFC 8122 §4) as well as for loopback integration testing.
    pub fn new_client(cert: DtlsCertificate) -> WebRtcServerResult<Self> {
        let config = Arc::new(
            Config::builder()
                .with_crypto_provider(rust_crypto::default_provider())
                .build()
                .map_err(|e| WebRtcServerError::Dtls(format!("dtls config failed: {}", e)))?,
        );
        let mut dtls = Dtls::new_12(config, cert, Instant::now());
        dtls.set_active(true);
        Ok(Self {
            dtls,
            is_server: false,
            connected: false,
            peer_fingerprint: None,
            poll_buf: vec![0u8; 4096],
        })
    }

    pub fn is_server(&self) -> bool {
        self.is_server
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn peer_fingerprint(&self) -> Option<&str> {
        self.peer_fingerprint.as_deref()
    }

    /// Feed an incoming DTLS UDP datagram and drain all pending outputs.
    pub fn handle_packet(&mut self, packet: &[u8]) -> WebRtcServerResult<DtlsPollResult> {
        self.dtls
            .handle_timeout(Instant::now())
            .map_err(|e| WebRtcServerError::Dtls(format!("dtls timeout update failed: {}", e)))?;
        self.dtls
            .handle_packet(packet)
            .map_err(|e| WebRtcServerError::Dtls(format!("dtls handle_packet failed: {}", e)))?;
        self.drain_output()
    }

    /// Drive timers/retransmissions and drain pending outputs.
    pub fn handle_timeout(&mut self, now: Instant) -> WebRtcServerResult<DtlsPollResult> {
        self.dtls
            .handle_timeout(now)
            .map_err(|e| WebRtcServerError::Dtls(format!("dtls handle_timeout failed: {}", e)))?;
        self.drain_output()
    }

    fn drain_output(&mut self) -> WebRtcServerResult<DtlsPollResult> {
        let mut result = DtlsPollResult::default();
        loop {
            match self.dtls.poll_output(&mut self.poll_buf) {
                Output::Packet(bytes) => {
                    result.outgoing_packets.push(bytes.to_vec());
                }
                Output::BufferTooSmall { needed } => {
                    self.poll_buf.resize(needed, 0);
                }
                Output::Timeout(deadline) => {
                    result.next_timeout = Some(deadline);
                    break;
                }
                Output::Connected => {
                    self.connected = true;
                    result.connected = true;
                }
                Output::PeerCert(der) => {
                    let fp = format_sha256_fingerprint(der);
                    self.peer_fingerprint = Some(fp.clone());
                    result.peer_fingerprint = Some(fp);
                }
                Output::KeyingMaterial(km, profile) => {
                    result.srtp_keys = Some((extract_km(&km), profile));
                }
                Output::CloseNotify => {
                    result.closed = true;
                    break;
                }
                _ => {}
            }
        }
        Ok(result)
    }
}

fn extract_km(km: &KeyingMaterial) -> Vec<u8> {
    km.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cert::ServerCertificate;

    #[test]
    fn test_dtls12_loopback_handshake_and_srtp_key_export() {
        let server_cert = ServerCertificate::generate().unwrap();
        let client_cert = ServerCertificate::generate().unwrap();

        let mut server = DtlsSession::new_server(server_cert.dtls_cert.clone()).unwrap();
        let mut client = DtlsSession::new_client(client_cert.dtls_cert.clone()).unwrap();

        let mut server_keys = None;
        let mut client_keys = None;

        // Kick off client flight 1 (ClientHello)
        let mut to_server = client
            .handle_timeout(Instant::now())
            .unwrap()
            .outgoing_packets;
        let mut to_client = Vec::new();

        for _ in 0..16 {
            for pkt in to_server.drain(..) {
                let res = server.handle_packet(&pkt).unwrap();
                to_client.extend(res.outgoing_packets);
                if let Some(k) = res.srtp_keys {
                    server_keys = Some(k);
                }
            }
            for pkt in to_client.drain(..) {
                let res = client.handle_packet(&pkt).unwrap();
                to_server.extend(res.outgoing_packets);
                if let Some(k) = res.srtp_keys {
                    client_keys = Some(k);
                }
            }
            if server.is_connected() && client.is_connected() {
                break;
            }
        }

        assert!(server.is_connected());
        assert!(client.is_connected());
        assert_eq!(
            server.peer_fingerprint(),
            Some(client_cert.sha256_fingerprint.as_str())
        );
        assert_eq!(
            client.peer_fingerprint(),
            Some(server_cert.sha256_fingerprint.as_str())
        );

        let (sk, sp) = server_keys.expect("server exported SRTP keys");
        let (ck, cp) = client_keys.expect("client exported SRTP keys");
        assert_eq!(sp, cp);
        assert_eq!(sk, ck);
        assert_eq!(sk.len(), sp.keying_material_len());
    }
}
