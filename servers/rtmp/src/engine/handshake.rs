use std::time::Duration;

use rtmp_formats::handshake::{
    C0S0Packet, C1S1Packet, C2S2Packet, RTMP_VERSION,
    consts::{
        RTMP_HANDSHAKE_SIZE, RTMP_SERVER_KEY, RTMP_SERVER_KEY_FIRST_HALF, RTMP_SERVER_VERSION,
        SHA256_DIGEST_SIZE,
    },
    digest::{make_digest, make_message, validate_c1_digest},
    errors::{DigestError, HandshakeError, HandshakeResult},
};
use tokio_util::bytes::{Buf, BytesMut};
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

pub const RTMP_C0C1_LEN: usize = 1 + RTMP_HANDSHAKE_SIZE;
pub const RTMP_S0S1S2_LEN: usize = 1 + 2 * RTMP_HANDSHAKE_SIZE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtmpHandshakeMode {
    Complex,
    Simple,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtmpServerHandshakePhase {
    WaitingC0C1,
    WaitingC2 { mode: RtmpHandshakeMode },
    Done { mode: RtmpHandshakeMode },
}

/// Pure Sans-I/O RTMP server handshake state machine (Adobe RTMP v1.0 Simple + FP9 Complex HMAC-SHA256).
#[derive(Debug, Clone)]
pub struct RtmpServerHandshakeEngine {
    phase: RtmpServerHandshakePhase,
    complex_only: bool,
}

impl RtmpServerHandshakeEngine {
    pub fn new(complex_only: bool) -> Self {
        Self {
            phase: RtmpServerHandshakePhase::WaitingC0C1,
            complex_only,
        }
    }

    #[inline]
    pub fn phase(&self) -> RtmpServerHandshakePhase {
        self.phase
    }

    #[inline]
    pub fn is_done(&self) -> bool {
        matches!(self.phase, RtmpServerHandshakePhase::Done { .. })
    }

    #[inline]
    pub fn mode(&self) -> Option<RtmpHandshakeMode> {
        match self.phase {
            RtmpServerHandshakePhase::WaitingC0C1 => None,
            RtmpServerHandshakePhase::WaitingC2 { mode }
            | RtmpServerHandshakePhase::Done { mode } => Some(mode),
        }
    }

    /// Advance the server handshake state machine over `in_buf` and append any S0+S1+S2 bytes to `out_buf`.
    ///
    /// Returns `Ok(true)` once C2 has been consumed and the session is ready to read RTMP chunks
    /// (preserving any pipelined post-C2 chunk bytes in `in_buf`).
    pub fn step(
        &mut self,
        now_epoch_ms: u32,
        s1_entropy: &[u8; 1528],
        s2_entropy: &[u8; 1528],
        in_buf: &mut BytesMut,
        out_buf: &mut BytesMut,
    ) -> HandshakeResult<bool> {
        if let RtmpServerHandshakePhase::WaitingC0C1 = self.phase {
            if in_buf.len() < RTMP_C0C1_LEN {
                return Ok(false);
            }

            // Validate C0 version before mutating `in_buf`.
            let _c0 = C0S0Packet::decode(&mut ByteReader::from_slice(&in_buf[..1]))?;

            let mut c1 = [0u8; RTMP_HANDSHAKE_SIZE];
            c1.copy_from_slice(&in_buf[1..RTMP_C0C1_LEN]);
            in_buf.advance(RTMP_C0C1_LEN);

            let c1_timestamp = u32::from_be_bytes([c1[0], c1[1], c1[2], c1[3]]);

            let mode = match validate_c1_digest(&c1) {
                Ok(c1_digest) => {
                    if c1_digest.len() != SHA256_DIGEST_SIZE {
                        return Err(HandshakeError::DigestError(DigestError::WrongLength {
                            length: c1_digest.len(),
                        }));
                    }
                    self.encode_complex_s0s1s2(
                        now_epoch_ms,
                        c1_timestamp,
                        &c1_digest,
                        s1_entropy,
                        s2_entropy,
                        out_buf,
                    )?;
                    RtmpHandshakeMode::Complex
                }
                Err(err) => {
                    if self.complex_only {
                        return Err(HandshakeError::DigestError(err));
                    }
                    let fallback = HandshakeError::DigestError(err);
                    yams_diagnostics::log_failure!(
                        TRACE,
                        "rtmp.handshake",
                        &fallback,
                        yams_diagnostics::Diagnostic::diagnostic_or(&fallback, "rtmp.digest"),
                        "Using a simple RTMP handshake"
                    );
                    self.encode_simple_s0s1s2(
                        now_epoch_ms,
                        c1_timestamp,
                        &c1,
                        s1_entropy,
                        out_buf,
                    )?;
                    RtmpHandshakeMode::Simple
                }
            };

            self.phase = RtmpServerHandshakePhase::WaitingC2 { mode };
        }

        if let RtmpServerHandshakePhase::WaitingC2 { mode } = self.phase {
            if in_buf.len() < RTMP_HANDSHAKE_SIZE {
                return Ok(false);
            }
            in_buf.advance(RTMP_HANDSHAKE_SIZE);
            self.phase = RtmpServerHandshakePhase::Done { mode };
            return Ok(true);
        }

        Ok(self.is_done())
    }

    fn encode_complex_s0s1s2(
        &self,
        now_epoch_ms: u32,
        c1_timestamp: u32,
        c1_digest: &[u8],
        s1_entropy: &[u8; 1528],
        s2_entropy: &[u8; 1528],
        out_buf: &mut BytesMut,
    ) -> HandshakeResult<()> {
        out_buf.reserve(RTMP_S0S1S2_LEN);

        C0S0Packet {
            version: RTMP_VERSION,
        }
        .encode(&mut ByteWriter::new(out_buf))?;

        let s1_packet = C1S1Packet {
            timestamp: Duration::from_millis(u64::from(now_epoch_ms)),
            zeros: RTMP_SERVER_VERSION.into(),
            random_bytes: *s1_entropy,
        }
        .encode_to_bytes()?;
        let mut s1_raw = [0u8; RTMP_HANDSHAKE_SIZE];
        s1_raw.copy_from_slice(&s1_packet);
        // S1 uses the 36-byte server name. Only S2 derives its challenge
        // key from the full key including the binary suffix.
        let s1_signed = make_message(RTMP_SERVER_KEY_FIRST_HALF.as_bytes(), &s1_raw)?;
        out_buf.extend_from_slice(&s1_signed);

        let s2_packet = C2S2Packet {
            timestamp: Duration::from_millis(u64::from(now_epoch_ms)),
            timestamp2: Duration::from_millis(u64::from(c1_timestamp)),
            random_echo: *s2_entropy,
        }
        .encode_to_bytes()?;
        let mut s2_raw = [0u8; RTMP_HANDSHAKE_SIZE];
        s2_raw.copy_from_slice(&s2_packet);
        let s2_key = make_digest(&RTMP_SERVER_KEY, c1_digest)?;
        let s2_prefix = &s2_raw[..RTMP_HANDSHAKE_SIZE - SHA256_DIGEST_SIZE];
        let s2_digest = make_digest(&s2_key, s2_prefix)?;
        out_buf.extend_from_slice(s2_prefix);
        out_buf.extend_from_slice(&s2_digest);

        Ok(())
    }

    fn encode_simple_s0s1s2(
        &self,
        now_epoch_ms: u32,
        c1_timestamp: u32,
        c1_bytes: &[u8; RTMP_HANDSHAKE_SIZE],
        s1_entropy: &[u8; 1528],
        out_buf: &mut BytesMut,
    ) -> HandshakeResult<()> {
        out_buf.reserve(RTMP_S0S1S2_LEN);

        C0S0Packet {
            version: RTMP_VERSION,
        }
        .encode(&mut ByteWriter::new(out_buf))?;

        C1S1Packet {
            timestamp: Duration::from_millis(u64::from(now_epoch_ms)),
            zeros: 0,
            random_bytes: *s1_entropy,
        }
        .encode(&mut ByteWriter::new(out_buf))?;

        let mut c1_random = [0u8; 1528];
        c1_random.copy_from_slice(&c1_bytes[8..RTMP_HANDSHAKE_SIZE]);
        C2S2Packet {
            timestamp: Duration::from_millis(u64::from(c1_timestamp)),
            timestamp2: Duration::from_millis(u64::from(now_epoch_ms)),
            random_echo: c1_random,
        }
        .encode(&mut ByteWriter::new(out_buf))?;

        Ok(())
    }
}

impl Default for RtmpServerHandshakeEngine {
    fn default() -> Self {
        Self::new(false)
    }
}

#[cfg(test)]
mod tests {
    use rtmp_formats::handshake::{
        Version,
        consts::{RTMP_CLIENT_KEY, RTMP_CLIENT_VERSION},
    };

    use super::*;

    #[test]
    fn simple_handshake_byte_by_byte_and_pipelined_trailing_bytes() {
        let mut hs = RtmpServerHandshakeEngine::new(false);
        let mut in_buf = BytesMut::new();
        let mut out_buf = BytesMut::new();
        let s1_entropy = [0xAA; 1528];
        let s2_entropy = [0xBB; 1528];

        // Build Simple C0 + C1 + C2 + 5 trailing chunk bytes
        let mut client_wire = BytesMut::new();
        C0S0Packet {
            version: Version::V3,
        }
        .encode(&mut ByteWriter::new(&mut client_wire))
        .unwrap();
        let c1_random = [0x42; 1528];
        C1S1Packet {
            timestamp: Duration::from_millis(1234),
            zeros: 0,
            random_bytes: c1_random,
        }
        .encode(&mut ByteWriter::new(&mut client_wire))
        .unwrap();
        let c2 = [0x99; RTMP_HANDSHAKE_SIZE];
        client_wire.extend_from_slice(&c2);
        let trailing = [0x02, 0x00, 0x00, 0x00, 0x04];
        client_wire.extend_from_slice(&trailing);

        let mut completed_at = None;
        for (idx, b) in client_wire.iter().copied().enumerate() {
            in_buf.extend_from_slice(&[b]);
            let done = hs
                .step(5678, &s1_entropy, &s2_entropy, &mut in_buf, &mut out_buf)
                .unwrap();
            if idx == RTMP_C0C1_LEN - 1 {
                assert!(!done);
                assert_eq!(out_buf.len(), RTMP_S0S1S2_LEN);
                assert_eq!(
                    hs.phase(),
                    RtmpServerHandshakePhase::WaitingC2 {
                        mode: RtmpHandshakeMode::Simple
                    }
                );
            }
            if done && completed_at.is_none() {
                completed_at = Some(idx);
            }
        }

        assert_eq!(completed_at, Some(RTMP_C0C1_LEN + RTMP_HANDSHAKE_SIZE - 1));
        assert_eq!(hs.mode(), Some(RtmpHandshakeMode::Simple));
        // Trailing pipelined chunk bytes after C2 MUST remain intact in `in_buf`!
        assert_eq!(&in_buf[..], &trailing);

        // Verify S0 + S1 + S2 layout
        let mut r = ByteReader::from_slice(&out_buf);
        let s0 = C0S0Packet::decode(&mut r).unwrap();
        assert_eq!(s0.version, Version::V3);
        let s1 = C1S1Packet::decode(&mut r).unwrap();
        assert_eq!(s1.timestamp, Duration::from_millis(5678));
        assert_eq!(s1.zeros, 0);
        assert_eq!(s1.random_bytes, s1_entropy);
        let s2 = C2S2Packet::decode(&mut r).unwrap();
        assert_eq!(s2.timestamp, Duration::from_millis(1234));
        assert_eq!(s2.timestamp2, Duration::from_millis(5678));
        assert_eq!(s2.random_echo, c1_random);
    }

    #[test]
    fn complex_handshake_validates_c1_and_signs_s1_and_s2() {
        let mut hs = RtmpServerHandshakeEngine::new(true);
        let mut in_buf = BytesMut::new();
        let mut out_buf = BytesMut::new();
        let s1_entropy = [0x11; 1528];
        let s2_entropy = [0x22; 1528];

        // Build FP9 Complex C0 + signed C1 (using RTMP_CLIENT_KEY[..30]) + C2
        C0S0Packet {
            version: Version::V3,
        }
        .encode(&mut ByteWriter::new(&mut in_buf))
        .unwrap();

        let c1_unsigned = C1S1Packet {
            timestamp: Duration::from_millis(777),
            zeros: RTMP_CLIENT_VERSION.into(),
            random_bytes: [0x33; 1528],
        }
        .encode_to_bytes()
        .unwrap();
        let mut c1_arr = [0u8; RTMP_HANDSHAKE_SIZE];
        c1_arr.copy_from_slice(&c1_unsigned);
        let c1_signed = make_message(&RTMP_CLIENT_KEY[..30], &c1_arr).unwrap();
        let mut c1_signed_arr = [0u8; RTMP_HANDSHAKE_SIZE];
        c1_signed_arr.copy_from_slice(&c1_signed);
        let expected_c1_digest = validate_c1_digest(&c1_signed_arr).unwrap();

        in_buf.extend_from_slice(&c1_signed);
        assert!(
            !hs.step(999, &s1_entropy, &s2_entropy, &mut in_buf, &mut out_buf)
                .unwrap()
        );
        assert_eq!(hs.mode(), Some(RtmpHandshakeMode::Complex));
        assert_eq!(out_buf.len(), RTMP_S0S1S2_LEN);

        // A permissive internal reader also accepts the full server key on
        // S1. Verify the actual bytes required by an independent FP9 reader.
        let s1 = &out_buf[1..1 + RTMP_HANDSHAKE_SIZE];
        let offset = 776 + s1[772..776].iter().map(|v| usize::from(*v)).sum::<usize>() % 728;
        let signed = [&s1[..offset], &s1[offset + SHA256_DIGEST_SIZE..]].concat();
        let digest = make_digest(&RTMP_SERVER_KEY[..36], &signed).unwrap();
        assert_eq!(&s1[offset..offset + SHA256_DIGEST_SIZE], digest.as_slice());

        // Verify S2 HMAC-SHA256 signature against `HMAC(RTMP_SERVER_KEY, c1_digest)`
        let s2_slice = &out_buf[1 + RTMP_HANDSHAKE_SIZE..RTMP_S0S1S2_LEN];
        let s2_key = make_digest(&RTMP_SERVER_KEY, &expected_c1_digest).unwrap();
        let expected_s2_sig = make_digest(
            &s2_key,
            &s2_slice[..RTMP_HANDSHAKE_SIZE - SHA256_DIGEST_SIZE],
        )
        .unwrap();
        assert_eq!(
            &s2_slice[RTMP_HANDSHAKE_SIZE - SHA256_DIGEST_SIZE..],
            expected_s2_sig.as_slice()
        );

        // Feed C2 in one shot
        in_buf.extend_from_slice(&[0x55; RTMP_HANDSHAKE_SIZE]);
        assert!(
            hs.step(999, &s1_entropy, &s2_entropy, &mut in_buf, &mut out_buf)
                .unwrap()
        );
        assert!(hs.is_done());
    }

    #[test]
    fn bad_c0_version_returns_error_without_consuming_buffer() {
        let mut hs = RtmpServerHandshakeEngine::new(false);
        let mut in_buf = BytesMut::from(&vec![99u8; RTMP_C0C1_LEN][..]);
        let mut out_buf = BytesMut::new();
        let err = hs
            .step(0, &[0; 1528], &[0; 1528], &mut in_buf, &mut out_buf)
            .unwrap_err();
        assert!(matches!(err, HandshakeError::BadVersion(99)));
        assert_eq!(in_buf.len(), RTMP_C0C1_LEN);
    }
}
