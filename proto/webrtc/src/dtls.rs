//! Pure Sans-I/O DTLS 1.2 / 1.3 endpoint wrapper built on `dimpl` (pure-Rust `rust-crypto` backend)
//! driven exclusively by caller-supplied monotonic [`Instant`] timestamps.

use std::{sync::Arc, time::Instant};

use dimpl::{
    Config, Dtls, DtlsCertificate, KeyingMaterial, Output, ProtocolVersion, SrtpProfile,
    crypto::rust_crypto,
};
use tokio_util::bytes::Bytes;

use yams_diagnostics::{ResultExt, frame, reason};

use crate::{
    cert::format_sha256_fingerprint,
    errors::{WebRtcProtoError, WebRtcProtoResult},
};

/// Negotiated DTLS wire version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DtlsVersion {
    Dtls12,
    Dtls13,
}

impl DtlsVersion {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dtls12 => "DTLS 1.2",
            Self::Dtls13 => "DTLS 1.3",
        }
    }

    fn from_dimpl(version: ProtocolVersion) -> Option<Self> {
        match version {
            ProtocolVersion::DTLS1_2 => Some(Self::Dtls12),
            ProtocolVersion::DTLS1_3 => Some(Self::Dtls13),
            _ => None,
        }
    }
}

/// Configured DTLS version negotiation policy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DtlsVersionPolicy {
    /// Auto-negotiate DTLS 1.3 with transparent fallback to DTLS 1.2 (RFC 9147).
    #[default]
    Auto,
    Dtls12Only,
    Dtls13Only,
}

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
    /// Negotiated DTLS protocol version once resolved.
    pub negotiated_version: Option<DtlsVersion>,
    /// Decrypted DTLS application data records (e.g. SCTP packets).
    pub app_data: Vec<Bytes>,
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
            .field("version", &self.negotiated_version)
            .field("app_data", &self.app_data.len())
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
    /// Create a DTLS server session (`a=setup:passive`) with auto DTLS 1.3/1.2 negotiation.
    pub fn new_server(cert: DtlsCertificate, now: Instant) -> WebRtcProtoResult<Self> {
        Self::new_server_with_policy(cert, now, DtlsVersionPolicy::Auto)
    }

    /// Create a DTLS server session (`a=setup:passive`) with explicit version policy.
    pub fn new_server_with_policy(
        cert: DtlsCertificate,
        now: Instant,
        policy: DtlsVersionPolicy,
    ) -> WebRtcProtoResult<Self> {
        let config = Arc::new(
            Config::builder()
                .with_crypto_provider(rust_crypto::default_provider())
                .build()
                .ctx(WebRtcProtoError::Dtls, |_| {
                    frame!("dtls.configure").with_reason(reason!("dtls.config"))
                })?,
        );
        let dtls = match policy {
            DtlsVersionPolicy::Auto => Dtls::new_auto(config, cert, now),
            DtlsVersionPolicy::Dtls12Only => Dtls::new_12(config, cert, now),
            DtlsVersionPolicy::Dtls13Only => Dtls::new_13(config, cert, now),
        };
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

    /// Create a DTLS client session (`a=setup:active`) with auto DTLS 1.3/1.2 negotiation.
    pub fn new_client(cert: DtlsCertificate, now: Instant) -> WebRtcProtoResult<Self> {
        Self::new_client_with_policy(cert, now, DtlsVersionPolicy::Auto)
    }

    /// Create a DTLS client session (`a=setup:active`) with explicit version policy.
    pub fn new_client_with_policy(
        cert: DtlsCertificate,
        now: Instant,
        policy: DtlsVersionPolicy,
    ) -> WebRtcProtoResult<Self> {
        let config = Arc::new(
            Config::builder()
                .with_crypto_provider(rust_crypto::default_provider())
                .build()
                .ctx(WebRtcProtoError::Dtls, |_| {
                    frame!("dtls.configure").with_reason(reason!("dtls.config"))
                })?,
        );
        let mut dtls = match policy {
            DtlsVersionPolicy::Auto => Dtls::new_auto(config, cert, now),
            DtlsVersionPolicy::Dtls12Only => Dtls::new_12(config, cert, now),
            DtlsVersionPolicy::Dtls13Only => Dtls::new_13(config, cert, now),
        };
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
    pub fn version(&self) -> Option<DtlsVersion> {
        self.dtls
            .protocol_version()
            .and_then(DtlsVersion::from_dimpl)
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
        if self.closed { None } else { self.next_timeout }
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

    /// Encrypt and queue application data (e.g. an SCTP datagram) over the DTLS session.
    pub fn send_application_data(
        &mut self,
        now: Instant,
        data: &[u8],
    ) -> WebRtcProtoResult<DtlsPollResult> {
        if self.closed {
            return Err(WebRtcProtoError::DtlsClosed(
                crate::peer::CloseReason::CloseNotify,
            ));
        }
        self.dtls
            .handle_timeout(now)
            .ctx(WebRtcProtoError::Dtls, |_| {
                frame!("dtls.advance", server = self.is_server).with_reason(reason!("dtls.timer"))
            })?;
        self.dtls
            .send_application_data(data)
            .ctx(WebRtcProtoError::Dtls, |_| {
                frame!("dtls.send_app", bytes = data.len()).with_reason(reason!("dtls.app_data"))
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
                    self.next_timeout =
                        if self.connected && self.version() == Some(DtlsVersion::Dtls12) {
                            None
                        } else {
                            Some(deadline)
                        };
                    result.next_timeout = self.next_timeout;
                    break;
                }
                Output::Connected => {
                    self.connected = true;
                    result.connected = true;
                    result.negotiated_version = self.version();
                }
                Output::ApplicationData(bytes) => {
                    result.app_data.push(Bytes::copy_from_slice(bytes));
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

    struct HandshakeOutcome {
        server: DtlsSession,
        client: DtlsSession,
        server_cert: WebRtcCertificate,
        client_cert: WebRtcCertificate,
        server_keys: (Vec<u8>, SrtpProfile),
        client_keys: (Vec<u8>, SrtpProfile),
        now: Instant,
    }

    fn run_handshake(
        server_policy: DtlsVersionPolicy,
        client_policy: DtlsVersionPolicy,
    ) -> HandshakeOutcome {
        let t0 = Instant::now();
        let server_cert = WebRtcCertificate::generate().unwrap();
        let client_cert = WebRtcCertificate::generate().unwrap();

        let mut server =
            DtlsSession::new_server_with_policy(server_cert.dtls_cert.clone(), t0, server_policy)
                .unwrap();
        let mut client =
            DtlsSession::new_client_with_policy(client_cert.dtls_cert.clone(), t0, client_policy)
                .unwrap();

        let mut server_keys = None;
        let mut client_keys = None;

        let mut now = t0;
        let mut to_server = client.handle_timeout(now).unwrap().outgoing_packets;
        let mut to_client = Vec::new();

        for _ in 0..24 {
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
        HandshakeOutcome {
            server,
            client,
            server_cert,
            client_cert,
            server_keys: server_keys.expect("server exported SRTP keys"),
            client_keys: client_keys.expect("client exported SRTP keys"),
            now,
        }
    }

    #[test]
    fn test_dtls12_loopback_handshake_and_srtp_key_export() {
        let HandshakeOutcome {
            server,
            client,
            server_cert,
            client_cert,
            server_keys: (sk, sp),
            client_keys: (ck, cp),
            ..
        } = run_handshake(DtlsVersionPolicy::Dtls12Only, DtlsVersionPolicy::Dtls12Only);
        assert_eq!(server.version(), Some(DtlsVersion::Dtls12));
        assert_eq!(client.version(), Some(DtlsVersion::Dtls12));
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
        assert_eq!(sp, cp);
        assert_eq!(sk, ck);
        assert_eq!(sk.len(), sp.keying_material_len());
    }

    #[test]
    fn test_dtls13_loopback_auto_fallback_and_app_data() {
        // DTLS 1.3 <-> DTLS 1.3
        let HandshakeOutcome {
            mut server,
            mut client,
            server_keys: (sk, sp),
            client_keys: (ck, cp),
            mut now,
            ..
        } = run_handshake(DtlsVersionPolicy::Auto, DtlsVersionPolicy::Auto);
        assert_eq!(server.version(), Some(DtlsVersion::Dtls13));
        assert_eq!(client.version(), Some(DtlsVersion::Dtls13));
        assert_eq!(sp, cp);
        assert_eq!(sk, ck);

        // Application data roundtrip (e.g. SCTP packets over DTLS 1.3)
        now += Duration::from_millis(5);
        let c_out = client.send_application_data(now, b"sctp-ping").unwrap();
        assert!(!c_out.outgoing_packets.is_empty());
        let mut got_ping = Vec::new();
        for pkt in c_out.outgoing_packets {
            let s_in = server.handle_packet(now, &pkt).unwrap();
            got_ping.extend(s_in.app_data);
        }
        assert_eq!(got_ping, vec![Bytes::from_static(b"sctp-ping")]);

        // Auto server <-> DTLS 1.2 client fallback
        let fb1 = run_handshake(DtlsVersionPolicy::Auto, DtlsVersionPolicy::Dtls12Only);
        assert_eq!(fb1.server.version(), Some(DtlsVersion::Dtls12));
        assert_eq!(fb1.client.version(), Some(DtlsVersion::Dtls12));
        assert_eq!(fb1.server_keys.1, fb1.client_keys.1);
        assert_eq!(fb1.server_keys.0, fb1.client_keys.0);

        // DTLS 1.2 server <-> Auto client fallback
        let fb2 = run_handshake(DtlsVersionPolicy::Dtls12Only, DtlsVersionPolicy::Auto);
        assert_eq!(fb2.server.version(), Some(DtlsVersion::Dtls12));
        assert_eq!(fb2.client.version(), Some(DtlsVersion::Dtls12));
        assert_eq!(fb2.server_keys.1, fb2.client_keys.1);
        assert_eq!(fb2.server_keys.0, fb2.client_keys.0);
    }

    #[test]
    fn test_dtls13_post_handshake_dropped_flight_retransmits() {
        let t0 = Instant::now();
        let server_cert = WebRtcCertificate::generate().unwrap();
        let client_cert = WebRtcCertificate::generate().unwrap();
        let mut server = DtlsSession::new_server_with_policy(
            server_cert.dtls_cert,
            t0,
            DtlsVersionPolicy::Dtls13Only,
        )
        .unwrap();
        let mut client = DtlsSession::new_client_with_policy(
            client_cert.dtls_cert,
            t0,
            DtlsVersionPolicy::Dtls13Only,
        )
        .unwrap();

        let flight1 = client.handle_timeout(t0).unwrap();
        assert!(!flight1.outgoing_packets.is_empty());
        let deadline = client
            .next_timeout()
            .expect("DTLS 1.3 client must arm flight 1 retransmit timer");
        assert!(deadline > t0);
        // Drop flight 1 and verify retransmission drives handshake to completion.
        let mut to_server = client.handle_timeout(deadline).unwrap().outgoing_packets;
        assert!(!to_server.is_empty());
        let mut to_client = Vec::new();
        let mut now = deadline;
        for _ in 0..24 {
            now += Duration::from_millis(5);
            for pkt in to_server.drain(..) {
                to_client.extend(server.handle_packet(now, &pkt).unwrap().outgoing_packets);
            }
            for pkt in to_client.drain(..) {
                to_server.extend(client.handle_packet(now, &pkt).unwrap().outgoing_packets);
            }
            if server.is_connected() && client.is_connected() {
                break;
            }
        }
        assert!(server.is_connected() && client.is_connected());
        assert_eq!(server.version(), Some(DtlsVersion::Dtls13));
        assert_eq!(client.version(), Some(DtlsVersion::Dtls13));
    }

    #[test]
    fn test_dtls12_virtual_clock_retransmission_on_dropped_flight() {
        let t0 = Instant::now();
        let client_cert = WebRtcCertificate::generate().unwrap();
        let mut client = DtlsSession::new_client_with_policy(
            client_cert.dtls_cert,
            t0,
            DtlsVersionPolicy::Dtls12Only,
        )
        .unwrap();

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
