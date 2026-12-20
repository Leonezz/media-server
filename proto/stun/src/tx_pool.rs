//! Sans-I/O RFC 8489 §7.2.1 STUN Client Transaction Pool.
//!
//! Manages in-flight STUN requests, exponential RTO retransmission backoff,
//! final `Rm * RTO` wait window, `TransactionId` matching, and Karn-compliant
//! RTT measurement without spawning Tokio tasks or holding locks.

use std::{
    collections::HashMap,
    net::SocketAddr,
    time::{Duration, Instant},
};

use tokio_util::bytes::Bytes;

use stun_formats::{
    header::{STUN_MAGIC_COOKIE, TransactionId},
    message::Message,
};

/// Encode a 32-bit routing tag into the upper 4 bytes of a 96-bit STUN `TransactionId`,
/// preserving 64 bits of cryptographic randomness in the lower 8 bytes.
///
/// Used by single-port multiplexed servers (`WebRtcServer`) to route inbound STUN
/// Responses (which lack `USERNAME`) back to their originating session in $O(1)$.
#[inline]
pub fn encode_tagged_transaction_id(session_tag: u32, random_tail: [u8; 8]) -> TransactionId {
    let mut bytes = [0u8; 12];
    bytes[..4].copy_from_slice(&session_tag.to_be_bytes());
    bytes[4..].copy_from_slice(&random_tail);
    TransactionId::new(bytes)
}

/// Extract the 32-bit `session_tag` from the upper 4 bytes of a raw STUN packet's
/// `TransactionId` (bytes `8..12` of the 20-byte RFC 8489 header) after verifying
/// the STUN magic cookie.
#[inline]
pub fn extract_transaction_tag(raw_stun: &[u8]) -> Option<u32> {
    if raw_stun.len() < 20 {
        return None;
    }
    let cookie = u32::from_be_bytes([raw_stun[4], raw_stun[5], raw_stun[6], raw_stun[7]]);
    if cookie != STUN_MAGIC_COOKIE {
        return None;
    }
    Some(u32::from_be_bytes([
        raw_stun[8],
        raw_stun[9],
        raw_stun[10],
        raw_stun[11],
    ]))
}

#[derive(Debug, Clone, Copy)]
pub struct StunTxConfig {
    /// Initial retransmission timeout (`RTO`, default 500ms per RFC 8489 §7.2.1).
    pub initial_rto: Duration,
    /// Maximum number of transmissions `Rc` over unreliable transport (`7` = 1 initial + 6 retransmits).
    pub max_transmissions: u32,
    /// Final wait multiplier `Rm` after the last transmission (default `16`).
    pub rm_multiplier: u32,
    /// Timeout for reliable stream transports (`TCP` / `TLS`, default `39.5s` per RFC 8489 §7.2.2).
    pub reliable_timeout: Duration,
}

impl Default for StunTxConfig {
    fn default() -> Self {
        Self {
            initial_rto: Duration::from_millis(500),
            max_transmissions: 7,
            rm_multiplier: 16,
            reliable_timeout: Duration::from_millis(39_500),
        }
    }
}

impl StunTxConfig {
    const CLOCK_HEADROOM: Duration = Duration::from_secs(3600);

    /// Return `true` when every timer deadline derived from this configuration
    /// is positive and fits within `i64` nanoseconds and the monotonic `Instant`
    /// range with headroom across the full transaction backoff schedule.
    pub fn is_representable(&self, reliable: bool) -> bool {
        let total_nanos = if reliable {
            if self.reliable_timeout.is_zero() {
                return false;
            }
            self.reliable_timeout.as_nanos()
        } else {
            if self.initial_rto.is_zero() {
                return false;
            }
            let total_mult = if self.max_transmissions <= 1 {
                u128::from(self.rm_multiplier)
            } else {
                let exp_waits = self.max_transmissions - 1;
                let uncapped = exp_waits.min(11);
                let capped = exp_waits - uncapped;
                ((1u128 << uncapped) - 1)
                    + u128::from(capped) * 1024
                    + u128::from(self.rm_multiplier)
            };
            if total_mult == 0 {
                return false;
            }
            let Some(nanos) = self.initial_rto.as_nanos().checked_mul(total_mult) else {
                return false;
            };
            nanos
        };
        let Some(with_headroom_nanos) = total_nanos.checked_add(Self::CLOCK_HEADROOM.as_nanos())
        else {
            return false;
        };
        if i64::try_from(with_headroom_nanos).is_err() {
            return false;
        }
        let Ok(nanos_u64) = u64::try_from(with_headroom_nanos) else {
            return false;
        };
        Instant::now()
            .checked_add(Duration::from_nanos(nanos_u64))
            .is_some()
    }
}

#[derive(Debug, Clone)]
pub struct StunTransmit {
    pub tx_id: TransactionId,
    pub dst: SocketAddr,
    pub bytes: Bytes,
}

#[derive(Debug, Clone)]
pub struct CompletedStunTx<Tag> {
    pub tx_id: TransactionId,
    pub src: SocketAddr,
    pub response: Message,
    /// Unambiguous RTT per Karn's algorithm (`Some` iff zero retransmissions occurred).
    pub rtt: Option<Duration>,
    pub elapsed: Duration,
    pub transmissions: u32,
    pub tag: Tag,
}

#[derive(Debug, Clone)]
pub enum StunTxTimeoutEvent<Tag> {
    Retransmit(StunTransmit),
    TimedOut {
        tx_id: TransactionId,
        dst: SocketAddr,
        tag: Tag,
    },
}

#[derive(Debug, Clone)]
struct PendingStunTx<Tag> {
    dst: SocketAddr,
    bytes: Bytes,
    started_at: Instant,
    deadline: Option<Instant>,
    transmissions: u32,
    reliable: bool,
    tag: Tag,
}

/// Sans-I/O pool of in-flight STUN client transactions.
#[derive(Debug)]
pub struct StunTransactionPool<Tag> {
    config: StunTxConfig,
    in_flight: HashMap<TransactionId, PendingStunTx<Tag>>,
}

impl<Tag> Default for StunTransactionPool<Tag> {
    fn default() -> Self {
        Self::new(StunTxConfig::default())
    }
}

impl<Tag> StunTransactionPool<Tag> {
    pub fn new(config: StunTxConfig) -> Self {
        Self {
            config,
            in_flight: HashMap::new(),
        }
    }

    pub fn config(&self) -> &StunTxConfig {
        &self.config
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn is_empty(&self) -> bool {
        self.in_flight.is_empty()
    }

    pub fn contains(&self, tx_id: &TransactionId) -> bool {
        self.in_flight.contains_key(tx_id)
    }

    /// Register a new outbound STUN request and return its initial [`StunTransmit`].
    pub fn start_request(
        &mut self,
        now: Instant,
        tx_id: TransactionId,
        dst: SocketAddr,
        bytes: impl Into<Bytes>,
        reliable: bool,
        tag: Tag,
    ) -> StunTransmit {
        let bytes = bytes.into();
        let first_wait = if reliable {
            self.config.reliable_timeout
        } else if self.config.max_transmissions <= 1 {
            self.config
                .initial_rto
                .saturating_mul(self.config.rm_multiplier)
        } else {
            self.config.initial_rto
        };
        let entry = PendingStunTx {
            dst,
            bytes: bytes.clone(),
            started_at: now,
            deadline: now.checked_add(first_wait),
            transmissions: 1,
            reliable,
            tag,
        };
        self.in_flight.insert(tx_id, entry);
        StunTransmit { tx_id, dst, bytes }
    }

    /// Match an incoming STUN Success or Error Response against in-flight transactions.
    pub fn on_response(
        &mut self,
        now: Instant,
        src: SocketAddr,
        response: Message,
    ) -> Option<CompletedStunTx<Tag>> {
        if !matches!(
            response.message_class(),
            stun_formats::header::MessageClass::SuccessResponse
                | stun_formats::header::MessageClass::ErrorResponse
        ) {
            return None;
        }
        let tx_id = *response.transaction_id();
        let entry = self.in_flight.remove(&tx_id)?;
        let elapsed = now.saturating_duration_since(entry.started_at);
        let rtt = if entry.transmissions == 1 {
            Some(elapsed)
        } else {
            None
        };
        Some(CompletedStunTx {
            tx_id,
            src,
            response,
            rtt,
            elapsed,
            transmissions: entry.transmissions,
            tag: entry.tag,
        })
    }

    /// Peek at the tag of an in-flight transaction without removing it (e.g. to verify
    /// `MESSAGE-INTEGRITY` before accepting a response, per RFC 8489 §7.2.5).
    pub fn get_tag(&self, tx_id: &TransactionId) -> Option<&Tag> {
        self.in_flight.get(tx_id).map(|e| &e.tag)
    }

    /// Remove all transactions matching `predicate`.
    pub fn cancel_by(&mut self, mut predicate: impl FnMut(&Tag) -> bool) {
        self.in_flight.retain(|_, v| !predicate(&v.tag));
    }

    pub fn clear(&mut self) {
        self.in_flight.clear();
    }

    /// Earliest deadline across all in-flight transactions.
    pub fn next_timeout(&self) -> Option<Instant> {
        self.in_flight.values().filter_map(|tx| tx.deadline).min()
    }

    /// Advance timers to `now`, emitting retransmissions or final timeouts.
    pub fn handle_timeout(&mut self, now: Instant) -> Vec<StunTxTimeoutEvent<Tag>> {
        let mut events = Vec::new();
        let cfg = self.config;
        let mut expired_ids = Vec::new();

        for (tx_id, entry) in &mut self.in_flight {
            let Some(deadline) = entry.deadline else {
                expired_ids.push(*tx_id);
                continue;
            };
            if deadline > now {
                continue;
            }
            if entry.reliable || entry.transmissions >= cfg.max_transmissions {
                expired_ids.push(*tx_id);
                continue;
            }
            // RFC 8489 §7.2.1 exponential backoff: RTO, 2*RTO, 4*RTO, ..., then Rm*RTO after last send.
            entry.transmissions += 1;
            let next_wait = if entry.transmissions >= cfg.max_transmissions {
                cfg.initial_rto.saturating_mul(cfg.rm_multiplier)
            } else {
                let shift = (entry.transmissions - 1).min(10);
                cfg.initial_rto.saturating_mul(1u32 << shift)
            };
            let Some(next_deadline) = now.checked_add(next_wait) else {
                expired_ids.push(*tx_id);
                continue;
            };
            entry.deadline = Some(next_deadline);
            events.push(StunTxTimeoutEvent::Retransmit(StunTransmit {
                tx_id: *tx_id,
                dst: entry.dst,
                bytes: entry.bytes.clone(),
            }));
        }

        for tx_id in expired_ids {
            if let Some(entry) = self.in_flight.remove(&tx_id) {
                events.push(StunTxTimeoutEvent::TimedOut {
                    tx_id,
                    dst: entry.dst,
                    tag: entry.tag,
                });
            }
        }

        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stun_formats::{builder::Signing, methods::StunMethod};

    #[test]
    fn test_tagged_transaction_id_roundtrip() {
        let tx_id = encode_tagged_transaction_id(0xDEAD_BEEF, [1, 2, 3, 4, 5, 6, 7, 8]);
        let msg = Message::request(StunMethod::BINDING, tx_id)
            .finish(Signing::default())
            .unwrap()
            .encode()
            .unwrap();
        assert_eq!(extract_transaction_tag(&msg), Some(0xDEAD_BEEF));
    }

    #[test]
    fn test_tx_pool_exponential_backoff_and_karn_rtt() {
        let t0 = Instant::now();
        let mut pool = StunTransactionPool::new(StunTxConfig {
            initial_rto: Duration::from_millis(500),
            max_transmissions: 3,
            rm_multiplier: 4,
            reliable_timeout: Duration::from_secs(5),
        });
        let dst: SocketAddr = "192.0.2.1:3478".parse().unwrap();

        let id1 = TransactionId::new_random();
        let request = Message::request(StunMethod::BINDING, id1)
            .finish(Signing::default())
            .unwrap();
        pool.start_request(t0, id1, dst, request.encode().unwrap(), false, "first");
        let resp1 = Message::success_response(&request)
            .finish(Signing::default())
            .unwrap();
        let done1 = pool
            .on_response(t0 + Duration::from_millis(42), dst, resp1)
            .unwrap();
        assert_eq!(done1.rtt, Some(Duration::from_millis(42)));
        assert_eq!(done1.transmissions, 1);

        let id2 = TransactionId::new_random();
        pool.start_request(t0, id2, dst, vec![0u8; 20], false, "second");
        assert_eq!(pool.next_timeout(), Some(t0 + Duration::from_millis(500)));

        let ev1 = pool.handle_timeout(t0 + Duration::from_millis(500));
        assert!(matches!(
            ev1.as_slice(),
            [StunTxTimeoutEvent::Retransmit(_)]
        ));
        assert_eq!(pool.next_timeout(), Some(t0 + Duration::from_millis(1500)));

        let ev2 = pool.handle_timeout(t0 + Duration::from_millis(1500));
        assert!(matches!(
            ev2.as_slice(),
            [StunTxTimeoutEvent::Retransmit(_)]
        ));
        assert_eq!(pool.next_timeout(), Some(t0 + Duration::from_millis(3500)));

        let ev3 = pool.handle_timeout(t0 + Duration::from_millis(3500));
        assert!(matches!(
            ev3.as_slice(),
            [StunTxTimeoutEvent::TimedOut { tag: "second", .. }]
        ));
        assert!(pool.is_empty());
    }

    #[test]
    fn unrepresentable_tx_config_is_detected_and_never_panics_pool() {
        let now = Instant::now();
        let dst: SocketAddr = "192.0.2.1:3478".parse().unwrap();

        assert!(StunTxConfig::default().is_representable(false));
        assert!(StunTxConfig::default().is_representable(true));

        for bad in [
            StunTxConfig {
                initial_rto: Duration::ZERO,
                ..Default::default()
            },
            StunTxConfig {
                initial_rto: Duration::from_millis(500),
                max_transmissions: 1,
                rm_multiplier: 0,
                ..Default::default()
            },
            StunTxConfig {
                initial_rto: Duration::MAX,
                ..Default::default()
            },
            StunTxConfig {
                initial_rto: Duration::from_secs(1 << 25),
                rm_multiplier: u32::MAX,
                ..Default::default()
            },
            // Each individual retransmit fits in i64::MAX ns, but cumulative 79 * RTO overflows.
            StunTxConfig {
                initial_rto: Duration::from_secs(250_000_000),
                max_transmissions: 7,
                rm_multiplier: 16,
                ..Default::default()
            },
            StunTxConfig {
                initial_rto: Duration::from_secs(9_000_000),
                max_transmissions: u32::MAX,
                rm_multiplier: 16,
                ..Default::default()
            },
        ] {
            assert!(!bad.is_representable(false), "{bad:?}");
        }

        for bad_tcp in [
            StunTxConfig {
                reliable_timeout: Duration::ZERO,
                ..Default::default()
            },
            StunTxConfig {
                reliable_timeout: Duration::MAX,
                ..Default::default()
            },
        ] {
            assert!(!bad_tcp.is_representable(true), "{bad_tcp:?}");
        }

        // Even if an unvalidated caller passes an overflowing config directly to the pool,
        // transactions never panic and expire cleanly instead of leaking in `in_flight` forever.
        let mut pool = StunTransactionPool::new(StunTxConfig {
            initial_rto: Duration::MAX,
            ..Default::default()
        });
        pool.start_request(
            now,
            TransactionId::new_random(),
            dst,
            vec![0u8; 20],
            false,
            "initial-overflow",
        );
        assert_eq!(pool.next_timeout(), None);
        let evs = pool.handle_timeout(now);
        assert!(matches!(
            evs.as_slice(),
            [StunTxTimeoutEvent::TimedOut {
                tag: "initial-overflow",
                ..
            }]
        ));
        assert!(pool.is_empty());

        let mut huge_retransmit_pool = StunTransactionPool::new(StunTxConfig {
            initial_rto: Duration::from_secs(1 << 35),
            max_transmissions: 2,
            rm_multiplier: u32::MAX,
            reliable_timeout: Duration::from_secs(1),
        });
        huge_retransmit_pool.start_request(
            now,
            TransactionId::new_random(),
            dst,
            vec![0u8; 20],
            false,
            "retransmit-overflow",
        );
        let evs = huge_retransmit_pool.handle_timeout(now + Duration::from_secs(1 << 35));
        assert!(matches!(
            evs.as_slice(),
            [StunTxTimeoutEvent::TimedOut {
                tag: "retransmit-overflow",
                ..
            }]
        ));
        assert!(huge_retransmit_pool.is_empty());
    }
}
