//! Pure Sans-I/O RTMP client handshake engine (`RtmpClientHandshakeEngine`).
//!
//! Supports Adobe RTMP v1.0 Simple handshake and Flash Player 9 Complex HMAC-SHA256 handshake:
//! - `SendC0C1`: Emits `C0` (`0x03`) + `C1` (1536 bytes, either FP9 30-byte HMAC-SHA256 signed or Simple).
//! - `WaitingS0S1S2`: Consumes `S0 + S1 + S2` (3073 bytes), validates `S0` version (`3`) and
//!   (in Complex mode) `S1`/`S2` HMAC-SHA256 digests, emits `C2` (1536 bytes), and preserves any
//!   pipelined server RTMP chunk bytes immediately following `S2` in `in_buf`!

use std::time::{Duration, Instant};

use client_utils::tap::{TapDir, TapEvent, TapHandshakeEvent, WireTap};
use rtmp_formats::handshake::{
    C0S0Packet, C1S1Packet, C2S2Packet, RTMP_VERSION,
    consts::{RTMP_CLIENT_VERSION, RTMP_HANDSHAKE_SIZE, SHA256_DIGEST_SIZE},
    digest::{sign_c1_complex, sign_c2_complex, validate_s1_digest, verify_s2_complex},
    errors::{HandshakeError, HandshakeResult},
};
use tokio_util::bytes::{Buf, Bytes, BytesMut};
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

pub const RTMP_C0C1_LEN: usize = 1 + RTMP_HANDSHAKE_SIZE;
pub const RTMP_S0S1S2_LEN: usize = 1 + 2 * RTMP_HANDSHAKE_SIZE;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RtmpClientHandshakePolicy {
    /// Send FP9 Complex signed `C1`; accept either valid FP9 Complex `S1/S2` or fallback gracefully
    /// if the peer responds with a Simple `S1/S2` (matching FFmpeg / librtmp default behavior).
    #[default]
    ComplexPreferred,
    /// Require valid FP9 Complex HMAC-SHA256 signatures on both `S1` and `S2`.
    ComplexStrict,
    /// Send classic Adobe RTMP v1.0 Simple `C1` (`zeros = 0`) and echo `S1` in `C2`.
    SimpleOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtmpNegotiatedHandshakeMode {
    Complex,
    Simple,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtmpClientHandshakePhase {
    NeedSendC0C1,
    WaitingS0S1S2,
    Done { mode: RtmpNegotiatedHandshakeMode },
}

#[derive(Debug, Clone)]
pub struct RtmpClientHandshakeEngine {
    policy: RtmpClientHandshakePolicy,
    phase: RtmpClientHandshakePhase,
    c1_timestamp_ms: u32,
    c1_digest: Option<[u8; SHA256_DIGEST_SIZE]>,
}

impl Default for RtmpClientHandshakeEngine {
    fn default() -> Self {
        Self::new(RtmpClientHandshakePolicy::ComplexPreferred)
    }
}

impl RtmpClientHandshakeEngine {
    pub fn new(policy: RtmpClientHandshakePolicy) -> Self {
        Self {
            policy,
            phase: RtmpClientHandshakePhase::NeedSendC0C1,
            c1_timestamp_ms: 0,
            c1_digest: None,
        }
    }

    #[inline]
    pub fn phase(&self) -> RtmpClientHandshakePhase {
        self.phase
    }

    #[inline]
    pub fn is_done(&self) -> bool {
        matches!(self.phase, RtmpClientHandshakePhase::Done { .. })
    }

    #[inline]
    pub fn negotiated_mode(&self) -> Option<RtmpNegotiatedHandshakeMode> {
        match self.phase {
            RtmpClientHandshakePhase::Done { mode } => Some(mode),
            _ => None,
        }
    }

    /// Advance the client handshake state machine over `in_buf` and append any `C0+C1` or `C2`
    /// bytes to `out_buf`, emitting [`TapHandshakeEvent::RtmpHandshake`] records when `T::ENABLED`.
    ///
    /// Returns `Ok(true)` once `S0+S1+S2` has been verified and `C2` has been queued into `out_buf`.
    pub fn step<T: WireTap>(
        &mut self,
        now: Instant,
        now_epoch_ms: u32,
        entropy: (&[u8; 1528], &[u8; 1528]),
        in_buf: &mut BytesMut,
        out_buf: &mut BytesMut,
        tap: &mut T,
    ) -> HandshakeResult<bool> {
        let (c1_entropy, c2_entropy) = entropy;
        if self.phase == RtmpClientHandshakePhase::NeedSendC0C1 {
            let start = out_buf.len();
            out_buf.reserve(RTMP_C0C1_LEN);

            C0S0Packet {
                version: RTMP_VERSION,
            }
            .encode(&mut ByteWriter::new(out_buf))?;

            self.c1_timestamp_ms = now_epoch_ms;
            match self.policy {
                RtmpClientHandshakePolicy::SimpleOnly => {
                    C1S1Packet {
                        timestamp: Duration::from_millis(u64::from(now_epoch_ms)),
                        zeros: 0,
                        random_bytes: *c1_entropy,
                    }
                    .encode(&mut ByteWriter::new(out_buf))?;
                    self.c1_digest = None;
                }
                RtmpClientHandshakePolicy::ComplexPreferred
                | RtmpClientHandshakePolicy::ComplexStrict => {
                    let unsigned = C1S1Packet {
                        timestamp: Duration::from_millis(u64::from(now_epoch_ms)),
                        zeros: RTMP_CLIENT_VERSION.into(),
                        random_bytes: *c1_entropy,
                    }
                    .encode_to_bytes()?;
                    let mut c1_arr = [0u8; RTMP_HANDSHAKE_SIZE];
                    c1_arr.copy_from_slice(&unsigned);
                    let (signed_c1, c1_digest) = sign_c1_complex(&c1_arr)?;
                    out_buf.extend_from_slice(&signed_c1);
                    self.c1_digest = Some(c1_digest);
                }
            }

            if T::ENABLED {
                tap.on_event(
                    now,
                    TapEvent::Handshake(TapHandshakeEvent::RtmpHandshake {
                        step: "C0C1",
                        direction: TapDir::Tx,
                        raw: Bytes::copy_from_slice(&out_buf[start..]),
                    }),
                );
            }

            self.phase = RtmpClientHandshakePhase::WaitingS0S1S2;
        }

        if self.phase == RtmpClientHandshakePhase::WaitingS0S1S2 {
            if in_buf.len() < RTMP_S0S1S2_LEN {
                return Ok(false);
            }

            // Validate S0 version (`0x03`) before consuming bytes from `in_buf`.
            let _s0 = C0S0Packet::decode(&mut ByteReader::from_slice(&in_buf[..1]))?;

            let mut s1 = [0u8; RTMP_HANDSHAKE_SIZE];
            s1.copy_from_slice(&in_buf[1..1 + RTMP_HANDSHAKE_SIZE]);
            let mut s2 = [0u8; RTMP_HANDSHAKE_SIZE];
            s2.copy_from_slice(&in_buf[1 + RTMP_HANDSHAKE_SIZE..RTMP_S0S1S2_LEN]);

            // Validate S1/S2 before advancing `in_buf` when `ComplexStrict` is active.
            let s1_timestamp = u32::from_be_bytes([s1[0], s1[1], s1[2], s1[3]]);
            let (mode, c2_bytes) = match (self.policy, &self.c1_digest) {
                (RtmpClientHandshakePolicy::SimpleOnly, _) | (_, None) => {
                    let c2 = Self::build_simple_c2(now_epoch_ms, s1_timestamp, &s1)?;
                    (RtmpNegotiatedHandshakeMode::Simple, c2)
                }
                (policy, Some(c1_digest)) => match validate_s1_digest(&s1) {
                    Ok(s1_digest) => {
                        if let Err(err) = verify_s2_complex(&s2, c1_digest) {
                            if policy == RtmpClientHandshakePolicy::ComplexStrict {
                                return Err(HandshakeError::DigestError(err));
                            }
                            let c2 = Self::build_simple_c2(now_epoch_ms, s1_timestamp, &s1)?;
                            (RtmpNegotiatedHandshakeMode::Simple, c2)
                        } else {
                            let unsigned_c2 = C2S2Packet {
                                timestamp: Duration::from_millis(u64::from(s1_timestamp)),
                                timestamp2: Duration::from_millis(u64::from(now_epoch_ms)),
                                random_echo: *c2_entropy,
                            }
                            .encode_to_bytes()?;
                            let mut c2_arr = [0u8; RTMP_HANDSHAKE_SIZE];
                            c2_arr.copy_from_slice(&unsigned_c2);
                            let signed_c2 = sign_c2_complex(&c2_arr, &s1_digest)?;
                            (RtmpNegotiatedHandshakeMode::Complex, signed_c2)
                        }
                    }
                    Err(err) => {
                        if policy == RtmpClientHandshakePolicy::ComplexStrict {
                            return Err(HandshakeError::DigestError(err));
                        }
                        let c2 = Self::build_simple_c2(now_epoch_ms, s1_timestamp, &s1)?;
                        (RtmpNegotiatedHandshakeMode::Simple, c2)
                    }
                },
            };

            let raw_s0s1s2 = if T::ENABLED {
                Some(Bytes::copy_from_slice(&in_buf[..RTMP_S0S1S2_LEN]))
            } else {
                None
            };
            // Advance `in_buf` by exact 3073 bytes, preserving any trailing server RTMP chunks!
            in_buf.advance(RTMP_S0S1S2_LEN);

            if T::ENABLED
                && let Some(raw_rx) = raw_s0s1s2
            {
                tap.on_event(
                    now,
                    TapEvent::Handshake(TapHandshakeEvent::RtmpHandshake {
                        step: "S0S1S2",
                        direction: TapDir::Rx,
                        raw: raw_rx,
                    }),
                );
            }

            out_buf.extend_from_slice(&c2_bytes);
            if T::ENABLED {
                tap.on_event(
                    now,
                    TapEvent::Handshake(TapHandshakeEvent::RtmpHandshake {
                        step: "C2",
                        direction: TapDir::Tx,
                        raw: Bytes::copy_from_slice(&c2_bytes),
                    }),
                );
            }

            self.phase = RtmpClientHandshakePhase::Done { mode };
            return Ok(true);
        }

        Ok(self.is_done())
    }

    fn build_simple_c2(
        now_epoch_ms: u32,
        s1_timestamp: u32,
        s1_bytes: &[u8; RTMP_HANDSHAKE_SIZE],
    ) -> HandshakeResult<[u8; RTMP_HANDSHAKE_SIZE]> {
        let mut s1_random = [0u8; 1528];
        s1_random.copy_from_slice(&s1_bytes[8..RTMP_HANDSHAKE_SIZE]);
        let raw = C2S2Packet {
            timestamp: Duration::from_millis(u64::from(s1_timestamp)),
            timestamp2: Duration::from_millis(u64::from(now_epoch_ms)),
            random_echo: s1_random,
        }
        .encode_to_bytes()?;
        let mut out = [0u8; RTMP_HANDSHAKE_SIZE];
        out.copy_from_slice(&raw);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use client_utils::tap::MemoryTap;
    use rtmp_server::engine::handshake::RtmpServerHandshakeEngine;

    use super::*;

    #[test]
    fn complex_and_simple_handshake_roundtrip_with_server_engine_and_pipelined_chunks() {
        let now = Instant::now();
        let c1_ent = [0x31; 1528];
        let c2_ent = [0x42; 1528];
        let s1_ent = [0x53; 1528];
        let s2_ent = [0x64; 1528];

        for (policy, server_complex_only, expected_mode) in [
            (
                RtmpClientHandshakePolicy::ComplexStrict,
                true,
                RtmpNegotiatedHandshakeMode::Complex,
            ),
            (
                RtmpClientHandshakePolicy::SimpleOnly,
                false,
                RtmpNegotiatedHandshakeMode::Simple,
            ),
        ] {
            let mut client = RtmpClientHandshakeEngine::new(policy);
            let mut server = RtmpServerHandshakeEngine::new(server_complex_only);
            let mut tap = MemoryTap::new();

            let mut c_in = BytesMut::new();
            let mut c_out = BytesMut::new();
            let mut s_in = BytesMut::new();
            let mut s_out = BytesMut::new();

            // 1. Client emits C0+C1
            assert!(
                !client
                    .step(
                        now,
                        100,
                        (&c1_ent, &c2_ent),
                        &mut c_in,
                        &mut c_out,
                        &mut tap
                    )
                    .unwrap()
            );
            assert_eq!(c_out.len(), RTMP_C0C1_LEN);

            // 2. Server consumes C0+C1 and emits S0+S1+S2 (+ simulate pipelined server SetChunkSize chunk!)
            s_in.extend_from_slice(&c_out.split());
            assert!(
                !server
                    .step(200, &s1_ent, &s2_ent, &mut s_in, &mut s_out)
                    .unwrap()
            );
            let pipelined_server_chunk = [0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x01];
            s_out.extend_from_slice(&pipelined_server_chunk);

            // 3. Feed S0+S1+S2+pipelined chunk 1 byte at a time into client!
            for b in s_out.split() {
                c_in.extend_from_slice(&[b]);
                let _ = client
                    .step(
                        now,
                        300,
                        (&c1_ent, &c2_ent),
                        &mut c_in,
                        &mut c_out,
                        &mut tap,
                    )
                    .unwrap();
            }
            assert!(client.is_done());
            assert_eq!(client.negotiated_mode(), Some(expected_mode));
            // Trailing pipelined server chunk bytes MUST remain intact in `c_in`!
            assert_eq!(&c_in[..], &pipelined_server_chunk);
            assert_eq!(c_out.len(), RTMP_HANDSHAKE_SIZE);

            // 4. Server consumes C2 -> Done!
            s_in.extend_from_slice(&c_out.split());
            assert!(
                server
                    .step(400, &s1_ent, &s2_ent, &mut s_in, &mut s_out)
                    .unwrap()
            );
            assert!(server.is_done());

            // Verify WireTap recorded C0C1(Tx), S0S1S2(Rx), C2(Tx)
            let steps: Vec<(&'static str, TapDir)> = tap
                .snapshot()
                .into_iter()
                .filter_map(|(_, ev)| match ev {
                    TapEvent::Handshake(TapHandshakeEvent::RtmpHandshake {
                        step,
                        direction,
                        ..
                    }) => Some((step, direction)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                steps,
                vec![
                    ("C0C1", TapDir::Tx),
                    ("S0S1S2", TapDir::Rx),
                    ("C2", TapDir::Tx),
                ]
            );
        }
    }
}
