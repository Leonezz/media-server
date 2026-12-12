//! Backpressure belongs to the session loop, never to an inline socket wait.

use std::{collections::VecDeque, future::pending, io, net::SocketAddr, sync::Arc, time::Duration};

use tokio::{net::UdpSocket, sync::mpsc, time};
use tokio_util::bytes::Bytes;

use super::TransportId;

/// Terminal failures are surfaced to the session instead of silently dropping
/// a connectivity check, handshake flight or RTCP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.reason())]
pub enum WriteError {
    Closed,
    Full,
    Timeout,
}

impl WriteError {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Closed => "tcp_writer_closed",
            Self::Full => "control_queue_full",
            Self::Timeout => "transport_write_timeout",
        }
    }
}

// This is the overflow allowance after the socket writer's own queue fills.
// Keep room for STUN, DTLS and RTCP even during a burst of UDP media.
const MAX_PENDING: usize = 32;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

enum Destination {
    Tcp(mpsc::Sender<Bytes>),
    Udp(Arc<UdpSocket>, SocketAddr),
}

struct PendingWrite {
    destination: Destination,
    bytes: Bytes,
    deadline: time::Instant,
}

/// Session-owned fallback queue. Both endpoints first attempt a synchronous
/// write and poll flush_one alongside network reads, timers and cancellation.
#[derive(Default)]
pub struct WriteQueue(VecDeque<PendingWrite>);

impl WriteQueue {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// A connectivity check may race a socket closing or refer to a previous
    /// ICE generation. Discard its retries, failing only for the selected path.
    pub fn reconcile_tcp(
        &mut self,
        selected: Option<TransportId>,
        is_open: impl FnOnce(u64) -> bool,
    ) -> Result<(), WriteError> {
        self.0
            .retain(|write| !matches!(&write.destination, Destination::Tcp(tx) if tx.is_closed()));
        if let Some(TransportId::Tcp(id)) = selected
            && !is_open(id)
        {
            return Err(WriteError::Closed);
        }
        Ok(())
    }

    /// Returns false when a media packet was shed under backpressure.
    pub fn send_tcp(
        &mut self,
        sender: &mpsc::Sender<Bytes>,
        bytes: Bytes,
        is_media: bool,
    ) -> Result<bool, WriteError> {
        let queued = self.0.iter().any(
            |entry| matches!(&entry.destination, Destination::Tcp(s) if s.same_channel(sender)),
        );
        if !queued {
            match sender.try_reserve() {
                Ok(permit) => {
                    permit.send(bytes);
                    return Ok(true);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return Err(WriteError::Closed),
                Err(mpsc::error::TrySendError::Full(_)) => {}
            }
        }
        if is_media {
            return Ok(false);
        }
        self.defer(Destination::Tcp(sender.clone()), bytes)?;
        Ok(true)
    }

    pub fn send_udp(
        &mut self,
        socket: &Arc<UdpSocket>,
        dst: SocketAddr,
        bytes: Bytes,
        is_media: bool,
    ) -> Result<(), WriteError> {
        let queued = self.0.iter().any(|entry| {
            matches!(&entry.destination, Destination::Udp(s, addr) if Arc::ptr_eq(s, socket) && *addr == dst)
        });
        if !queued {
            match socket.try_send_to(&bytes, dst) {
                Ok(_) => return Ok(()),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => {
                    tracing::debug!(%dst, %err, "UDP send failed");
                    return Ok(());
                }
            }
        }
        if is_media && self.0.len() >= MAX_PENDING / 2 {
            return Ok(());
        }
        self.defer(Destination::Udp(socket.clone(), dst), bytes)
    }

    fn defer(&mut self, destination: Destination, bytes: Bytes) -> Result<(), WriteError> {
        if self.0.len() >= MAX_PENDING {
            return Err(WriteError::Full);
        }
        self.0.push_back(PendingWrite {
            destination,
            bytes,
            deadline: time::Instant::now() + WRITE_TIMEOUT,
        });
        Ok(())
    }

    pub async fn flush_one(&mut self) -> Result<(), WriteError> {
        let Some(write) = self.0.front() else {
            return pending().await;
        };
        // Both socket writes and channel reservations are cancellation safe.
        // Do not pop the packet until the send finishes.
        time::timeout_at(write.deadline, async {
            match &write.destination {
                Destination::Tcp(sender) => {
                    let permit = sender.reserve().await.map_err(|_| WriteError::Closed)?;
                    permit.send(write.bytes.clone());
                }
                Destination::Udp(sock, dst) => {
                    if let Err(err) = sock.send_to(&write.bytes, dst).await {
                        tracing::debug!(%dst, %err, "UDP retry failed");
                    }
                }
            }
            Ok::<(), WriteError>(())
        })
        .await
        .map_err(|_| WriteError::Timeout)??;
        self.0.pop_front();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn blocked_control_retains_order_and_deadline_across_select_retries() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut queue = WriteQueue::default();
        let data = |n| Bytes::from(vec![n]);
        assert!(queue.send_tcp(&tx, data(1), true).unwrap());
        assert!(queue.send_tcp(&tx, data(2), false).unwrap());
        assert_eq!(rx.recv().await.unwrap(), data(1));
        assert!(!queue.send_tcp(&tx, data(3), true).unwrap());
        assert!(queue.send_tcp(&tx, data(4), false).unwrap());
        queue.flush_one().await.unwrap();
        let start = time::Instant::now();
        for _ in 0..3 {
            tokio::select! {
                _ = time::sleep(Duration::from_secs(1)) => {}
                result = queue.flush_one() => panic!("writer not ready: {result:?}"),
            }
        }
        assert_eq!(queue.flush_one().await, Err(WriteError::Timeout));
        assert_eq!(start.elapsed(), WRITE_TIMEOUT);
        assert_eq!(rx.recv().await.unwrap(), data(2));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn control_queue_reports_pressure_and_disconnection() {
        let (tx, rx) = mpsc::channel(1);
        let mut queue = WriteQueue::default();
        for _ in 0..=MAX_PENDING {
            assert!(queue.send_tcp(&tx, Bytes::new(), false).unwrap());
        }
        assert_eq!(
            queue.send_tcp(&tx, Bytes::new(), false),
            Err(WriteError::Full)
        );
        drop(rx);
        assert_eq!(queue.flush_one().await, Err(WriteError::Closed));
    }
}
