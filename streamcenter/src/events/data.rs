//! Bounded sidecar DataChannel fan-out completely decoupled from `GopQueue` and A/V delivery.

use std::{
    fmt,
    sync::{Arc, Mutex},
    time::Instant,
};

use thiserror::Error;
use tokio::sync::mpsc;
use tokio_util::bytes::Bytes;

use stream_types::SubscriptionId;

pub const MAX_DATA_MESSAGE_BYTES: usize = 16 * 1024;
pub const MAX_DATA_LABEL_BYTES: usize = 256;
pub const MAX_DATA_PROTOCOL_BYTES: usize = 256;
pub const DATA_SUBSCRIBER_QUEUE_CAP: usize = 64;
const DATA_RATE_MSGS_PER_SEC: f64 = 64.0;
const DATA_RATE_BYTES_PER_SEC: f64 = 256.0 * 1024.0;

#[derive(Clone, PartialEq, Eq)]
pub enum TimedDataPayload {
    Text(String),
    Binary(Bytes),
}

impl TimedDataPayload {
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Text(s) => s.len(),
            Self::Binary(b) => b.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl fmt::Debug for TimedDataPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(s) => f.debug_struct("Text").field("bytes", &s.len()).finish(),
            Self::Binary(b) => f.debug_struct("Binary").field("bytes", &b.len()).finish(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct TimedDataMessage {
    pub label: String,
    pub protocol: String,
    pub payload: TimedDataPayload,
    pub timestamp_ms: u64,
}

impl TimedDataMessage {
    #[inline]
    pub fn total_bytes(&self) -> usize {
        self.label
            .len()
            .saturating_add(self.protocol.len())
            .saturating_add(self.payload.len())
    }
}

// Never leak user DataChannel contents in logs or panic messages.
impl fmt::Debug for TimedDataMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TimedDataMessage")
            .field("label_bytes", &self.label.len())
            .field("protocol_bytes", &self.protocol.len())
            .field("payload", &self.payload)
            .field("timestamp_ms", &self.timestamp_ms)
            .finish()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SlowDataSubscriberPolicy {
    #[default]
    DropNewest,
    CloseSubscription,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PublishDataError {
    #[error("data message exceeds maximum size ({len} > {max})")]
    TooLarge { len: usize, max: usize },
    #[error("data channel publication rate limit exceeded")]
    RateLimited,
    #[error("data channel hub is closed")]
    Closed,
}

impl PublishDataError {
    pub fn reason(&self) -> yams_diagnostics::Reason {
        match self {
            Self::TooLarge { .. } => yams_diagnostics::reason!("datachannel.too_large"),
            Self::RateLimited => yams_diagnostics::reason!("datachannel.rate_limited"),
            Self::Closed => yams_diagnostics::reason!("datachannel.closed"),
        }
    }
}

struct SubscriberSlot {
    id: SubscriptionId,
    tx: mpsc::Sender<TimedDataMessage>,
    policy: SlowDataSubscriberPolicy,
}

struct DataHubInner {
    subscribers: Vec<SubscriberSlot>,
    msg_tokens: f64,
    byte_tokens: f64,
    last_refill: Instant,
    closed: bool,
}

impl DataHubInner {
    fn refill(&mut self, now: Instant) {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            self.msg_tokens =
                (self.msg_tokens + elapsed * DATA_RATE_MSGS_PER_SEC).min(DATA_RATE_MSGS_PER_SEC);
            self.byte_tokens =
                (self.byte_tokens + elapsed * DATA_RATE_BYTES_PER_SEC).min(DATA_RATE_BYTES_PER_SEC);
            self.last_refill = now;
        }
    }
}

/// Thread-safe bounded sidecar fan-out scoped to a single `Publication` lifetime.
#[derive(Clone)]
pub(crate) struct DataChannelHub(Arc<Mutex<DataHubInner>>);

impl fmt::Debug for DataChannelHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.0.lock().map(|g| g.subscribers.len()).unwrap_or(0);
        f.debug_struct("DataChannelHub")
            .field("subscribers", &count)
            .finish()
    }
}

impl DataChannelHub {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(DataHubInner {
            subscribers: Vec::new(),
            msg_tokens: DATA_RATE_MSGS_PER_SEC,
            byte_tokens: DATA_RATE_BYTES_PER_SEC,
            last_refill: Instant::now(),
            closed: false,
        })))
    }

    pub(crate) fn subscribe(
        &self,
        id: SubscriptionId,
        policy: SlowDataSubscriberPolicy,
    ) -> mpsc::Receiver<TimedDataMessage> {
        let (tx, rx) = mpsc::channel(DATA_SUBSCRIBER_QUEUE_CAP);
        if let Ok(mut inner) = self.0.lock()
            && !inner.closed
        {
            inner.subscribers.push(SubscriberSlot { id, tx, policy });
        }
        rx
    }

    pub(crate) fn unsubscribe(&self, id: SubscriptionId) {
        if let Ok(mut inner) = self.0.lock() {
            inner
                .subscribers
                .retain(|s| s.id != id && !s.tx.is_closed());
        }
    }

    pub(crate) fn publish(
        &self,
        now: Instant,
        msg: TimedDataMessage,
    ) -> Result<usize, PublishDataError> {
        if msg.label.len() > MAX_DATA_LABEL_BYTES {
            return Err(PublishDataError::TooLarge {
                len: msg.label.len(),
                max: MAX_DATA_LABEL_BYTES,
            });
        }
        if msg.protocol.len() > MAX_DATA_PROTOCOL_BYTES {
            return Err(PublishDataError::TooLarge {
                len: msg.protocol.len(),
                max: MAX_DATA_PROTOCOL_BYTES,
            });
        }
        let total_len = msg.total_bytes();
        if total_len > MAX_DATA_MESSAGE_BYTES {
            return Err(PublishDataError::TooLarge {
                len: total_len,
                max: MAX_DATA_MESSAGE_BYTES,
            });
        }
        let mut inner = self.0.lock().map_err(|_| PublishDataError::Closed)?;
        if inner.closed {
            return Err(PublishDataError::Closed);
        }
        inner.refill(now);
        let cost_bytes = total_len as f64;
        if inner.msg_tokens < 1.0 || inner.byte_tokens < cost_bytes {
            return Err(PublishDataError::RateLimited);
        }
        inner.msg_tokens -= 1.0;
        inner.byte_tokens -= cost_bytes;

        let mut delivered = 0usize;
        inner
            .subscribers
            .retain(|slot| match slot.tx.try_send(msg.clone()) {
                Ok(()) => {
                    delivered += 1;
                    true
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    matches!(slot.policy, SlowDataSubscriberPolicy::DropNewest)
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            });
        Ok(delivered)
    }

    pub(crate) fn close(&self) {
        if let Ok(mut inner) = self.0.lock() {
            inner.closed = true;
            inner.subscribers.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_enforces_size_rate_and_slow_subscriber_policies() {
        let hub = DataChannelHub::new();
        let id_drop = SubscriptionId::from(uuid::Uuid::now_v7());
        let id_close = SubscriptionId::from(uuid::Uuid::now_v7());
        let mut rx_drop = hub.subscribe(id_drop, SlowDataSubscriberPolicy::DropNewest);
        let rx_close = hub.subscribe(id_close, SlowDataSubscriberPolicy::CloseSubscription);
        let now = Instant::now();

        let big = TimedDataMessage {
            label: "meta".into(),
            protocol: String::new(),
            payload: TimedDataPayload::Binary(Bytes::from(vec![0u8; MAX_DATA_MESSAGE_BYTES + 1])),
            timestamp_ms: 0,
        };
        assert!(matches!(
            hub.publish(now, big),
            Err(PublishDataError::TooLarge { .. })
        ));

        // Exhaust 64-message bucket; 65th message is rate-limited.
        for i in 0..DATA_SUBSCRIBER_QUEUE_CAP {
            let msg = TimedDataMessage {
                label: "meta".into(),
                protocol: String::new(),
                payload: TimedDataPayload::Text(format!("m{i}")),
                timestamp_ms: i as u64,
            };
            assert_eq!(hub.publish(now, msg).unwrap(), 2);
        }
        let extra = TimedDataMessage {
            label: "meta".into(),
            protocol: String::new(),
            payload: TimedDataPayload::Text("overflow".into()),
            timestamp_ms: 99,
        };
        assert_eq!(
            hub.publish(now, extra.clone()),
            Err(PublishDataError::RateLimited)
        );
        // Advance 100ms -> refills ~6 messages; rx_close gets evicted when full, rx_drop stays open.
        assert_eq!(
            hub.publish(now + std::time::Duration::from_millis(100), extra)
                .unwrap(),
            0
        );
        assert!(rx_drop.try_recv().is_ok());
        assert!(rx_close.is_closed());
        hub.close();
    }

    #[test]
    fn sidecar_caps_label_protocol_and_charges_them_to_byte_budgets() {
        let hub = DataChannelHub::new();
        let id = SubscriptionId::from(uuid::Uuid::now_v7());
        let _rx = hub.subscribe(id, SlowDataSubscriberPolicy::DropNewest);
        let now = Instant::now();

        let bad_label = TimedDataMessage {
            label: "l".repeat(MAX_DATA_LABEL_BYTES + 1),
            protocol: String::new(),
            payload: TimedDataPayload::Binary(Bytes::new()),
            timestamp_ms: 0,
        };
        assert_eq!(
            hub.publish(now, bad_label),
            Err(PublishDataError::TooLarge {
                len: MAX_DATA_LABEL_BYTES + 1,
                max: MAX_DATA_LABEL_BYTES,
            })
        );

        let bad_proto = TimedDataMessage {
            label: "ok".into(),
            protocol: "p".repeat(MAX_DATA_PROTOCOL_BYTES + 1),
            payload: TimedDataPayload::Binary(Bytes::new()),
            timestamp_ms: 0,
        };
        assert_eq!(
            hub.publish(now, bad_proto),
            Err(PublishDataError::TooLarge {
                len: MAX_DATA_PROTOCOL_BYTES + 1,
                max: MAX_DATA_PROTOCOL_BYTES,
            })
        );

        // payload fits alone (16 KiB), but label + protocol push total_bytes over MAX_DATA_MESSAGE_BYTES.
        let combined_overflow = TimedDataMessage {
            label: "m".into(),
            protocol: String::new(),
            payload: TimedDataPayload::Binary(Bytes::from(vec![0u8; MAX_DATA_MESSAGE_BYTES])),
            timestamp_ms: 0,
        };
        assert_eq!(
            hub.publish(now, combined_overflow),
            Err(PublishDataError::TooLarge {
                len: MAX_DATA_MESSAGE_BYTES + 1,
                max: MAX_DATA_MESSAGE_BYTES,
            })
        );

        // Charge label + protocol bytes against byte_tokens (256 KiB bucket).
        // 15 messages of (MAX_DATA_MESSAGE_BYTES - 256) payload + 128 label + 128 protocol = 240 KiB.
        for i in 0..16 {
            let msg = TimedDataMessage {
                label: "l".repeat(128),
                protocol: "p".repeat(128),
                payload: TimedDataPayload::Binary(Bytes::from(vec![
                    0u8;
                    MAX_DATA_MESSAGE_BYTES - 256
                ])),
                timestamp_ms: i,
            };
            assert_eq!(hub.publish(now, msg).unwrap(), 1);
        }
        // Exactly 256 KiB consumed now; even a tiny message with label bytes must be rate-limited.
        let tiny = TimedDataMessage {
            label: "x".into(),
            protocol: String::new(),
            payload: TimedDataPayload::Binary(Bytes::new()),
            timestamp_ms: 17,
        };
        assert_eq!(hub.publish(now, tiny), Err(PublishDataError::RateLimited));
        hub.close();
    }
}
