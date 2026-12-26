//! Pure Sans-I/O DTLS 1.2 endpoint wrapper built on `dimpl` (pure-Rust `rust-crypto` backend)
//! driven exclusively by caller-supplied monotonic [`Instant`] timestamps.

use std::{sync::Arc, time::Instant};

use dimpl::{
    Config, Dtls, DtlsCertificate, KeyingMaterial, Output, SrtpProfile, crypto::rust_crypto,
};

use yams_diagnostics::{ResultExt, frame, reason};

use crate::{
    cert::format_sha256_fingerprint,
    errors::{WebRtcProtoError, WebRtcProtoResult},
};

/// Result of driving the DTLS state machine on an incoming packet or timeout.
#[derive(Default)]
pub struct DtlsPollResult {
    /// Outgoing DTLS records to send on the active peer transport.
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

impl std::fmt::Debug for DtlsPollResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DtlsPollResult")
            .field("outgoing_packets", &self.outgoing_packets.len())
            .field("has_keys", &self.srtp_keys.is_some())
            .field("connected", &self.connected)
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

/// Pure Sans-I/O DTLS endpoint for a single WebRTC session.
pub struct DtlsSession {
    dtls: Dtls,
    is_server: bool,
    connected: bool,
    closed: bool,
    next_timeout: Option<Instant>,
    peer_fingerprint: Option<String>,
    peer_cert_len: Option<usize>,
    poll_buf: Vec<u8>,
}

impl DtlsSession {
    /// Create a DTLS 1.2 server session (`a=setup:passive`) anchored at `now`.
    pub fn new_server(cert: DtlsCertificate, now: Instant) -> WebRtcProtoResult<Self> {
        let config = Arc::new(
            Config::builder()
                .with_crypto_provider(rust_crypto::default_provider())
                .build()
                .ctx(WebRtcProtoError::Dtls, |_| {
                    frame!("dtls.configure").with_reason(reason!("dtls.config"))
                })?,
        );
        let dtls = Dtls::new_12(config, cert, now);
        Ok(Self {
            dtls,
            is_server: true,
            connected: false,
            closed: false,
            next_timeout: None,
            peer_fingerprint: None,
            peer_cert_len: None,
            poll_buf: vec![0u8; 4096],
        })
    }

    /// Create a DTLS 1.2 client session (`a=setup:active`) anchored at `now`, used by WebRTC
    /// clients as well as when a remote Offer specifies `a=setup:passive` (RFC 8122 §4).
    pub fn new_client(cert: DtlsCertificate, now: Instant) -> WebRtcProtoResult<Self> {
        let config = Arc::new(
            Config::builder()
                .with_crypto_provider(rust_crypto::default_provider())
                .build()
                .ctx(WebRtcProtoError::Dtls, |_| {
                    frame!("dtls.configure").with_reason(reason!("dtls.config"))
                })?,
        );
        let mut dtls = Dtls::new_12(config, cert, now);
        dtls.set_active(true);
        Ok(Self {
            dtls,
            is_server: false,
            connected: false,
            closed: false,
            next_timeout: Some(now),
            peer_fingerprint: None,
            peer_cert_len: None,
            poll_buf: vec![0u8; 4096],
        })
    }

    #[inline]
    pub fn is_server(&self) -> bool {
        self.is_server
    }

    #[inline]
    pub fn is_connected(&self) -> bool {
        self.connected
    }

    #[inline]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    #[inline]
    pub fn next_timeout(&self) -> Option<Instant> {
        if self.closed || self.connected {
            None
        } else {
            self.next_timeout
        }
    }

    #[inline]
    pub fn peer_fingerprint(&self) -> Option<&str> {
        self.peer_fingerprint.as_deref()
    }

    #[inline]
    pub fn peer_cert_len(&self) -> Option<usize> {
        self.peer_cert_len
    }

    /// Feed an incoming DTLS datagram at `now` and drain all pending outputs.
    pub fn handle_packet(
        &mut self,
        now: Instant,
        packet: &[u8],
    ) -> WebRtcProtoResult<DtlsPollResult> {
        self.dtls
            .handle_timeout(now)
            .ctx(WebRtcProtoError::Dtls, |_| {
                frame!("dtls.advance", server = self.is_server).with_reason(reason!("dtls.timer"))
            })?;
        self.dtls
            .handle_packet(packet)
            .ctx(WebRtcProtoError::Dtls, |_| {
                frame!(
                    "dtls.receive",
                    server = self.is_server,
                    bytes = packet.len()
                )
                .with_reason(reason!("dtls.packet"))
            })?;
        self.drain_output()
    }

    /// Drive timers/retransmissions at `now` and drain pending outputs.
    pub fn handle_timeout(&mut self, now: Instant) -> WebRtcProtoResult<DtlsPollResult> {
        self.dtls
            .handle_timeout(now)
            .ctx(WebRtcProtoError::Dtls, |_| {
                frame!("dtls.advance", server = self.is_server).with_reason(reason!("dtls.timer"))
            })?;
        self.drain_output()
    }

    pub(crate) fn close_notify(&mut self) -> WebRtcProtoResult<Vec<Vec<u8>>> {
        self.dtls.close().ctx(WebRtcProtoError::Dtls, |_| {
            frame!("dtls.close", server = self.is_server).with_reason(reason!("dtls.close_notify"))
        })?;
        self.closed = true;
        Ok(self.drain_output()?.outgoing_packets)
    }

    fn drain_output(&mut self) -> WebRtcProtoResult<DtlsPollResult> {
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
                    self.next_timeout = Some(deadline);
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
                    self.peer_cert_len = Some(der.len());
                    result.peer_fingerprint = Some(fp);
                }
                Output::KeyingMaterial(km, profile) => {
                    result.srtp_keys = Some((extract_km(&km), profile));
                }
                Output::CloseNotify => {
                    self.closed = true;
                    self.next_timeout = None;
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
    use std::time::Duration;

    use super::*;
    use crate::cert::WebRtcCertificate;

    #[test]
    fn test_dtls12_loopback_handshake_and_srtp_key_export() {
        let t0 = Instant::now();
        let server_cert = WebRtcCertificate::generate().unwrap();
        let client_cert = WebRtcCertificate::generate().unwrap();

        let mut server = DtlsSession::new_server(server_cert.dtls_cert.clone(), t0).unwrap();
        let mut client = DtlsSession::new_client(client_cert.dtls_cert.clone(), t0).unwrap();

        let mut server_keys = None;
        let mut client_keys = None;

        let mut now = t0;
        let mut to_server = client.handle_timeout(now).unwrap().outgoing_packets;
        let mut to_client = Vec::new();

        for _ in 0..16 {
            now += Duration::from_millis(5);
            for pkt in to_server.drain(..) {
                let res = server.handle_packet(now, &pkt).unwrap();
                to_client.extend(res.outgoing_packets);
                if let Some(k) = res.srtp_keys {
                    server_keys = Some(k);
                }
            }
            for pkt in to_client.drain(..) {
                let res = client.handle_packet(now, &pkt).unwrap();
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
        assert!(server.next_timeout().is_none());
        assert!(client.next_timeout().is_none());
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

    #[test]
    fn test_dtls12_virtual_clock_retransmission_on_dropped_flight() {
        let t0 = Instant::now();
        let client_cert = WebRtcCertificate::generate().unwrap();
        let mut client = DtlsSession::new_client(client_cert.dtls_cert, t0).unwrap();

        let flight1 = client.handle_timeout(t0).unwrap();
        assert!(!flight1.outgoing_packets.is_empty());
        let deadline = client
            .next_timeout()
            .expect("client must arm DTLS flight 1 retransmit timer");
        assert!(deadline > t0);

        let early = client
            .handle_timeout(t0 + Duration::from_millis(1))
            .unwrap();
        assert!(early.outgoing_packets.is_empty());

        let retrans = client.handle_timeout(deadline).unwrap();
        assert_eq!(retrans.outgoing_packets.len(), 1);
        assert_eq!(flight1.outgoing_packets[0][10], 0);
        assert_eq!(retrans.outgoing_packets[0][10], 1);
        assert_eq!(
            &retrans.outgoing_packets[0][11..],
            &flight1.outgoing_packets[0][11..]
        );
    }
}
