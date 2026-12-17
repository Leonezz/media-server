//! Backpressure belongs to the session loop, never to an inline socket wait.

use std::{collections::VecDeque, future::pending, io, net::SocketAddr, sync::Arc, time::Duration};

use futures::{StreamExt, stream::FuturesUnordered};
use rtp_formats::packet::RtpTrivialPacket;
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
    Datagram,
}

impl WriteError {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Closed => "tcp_writer_closed",
            Self::Full => "control_queue_full",
            Self::Timeout => "transport_write_timeout",
            Self::Datagram => "udp_write_failed",
        }
    }
}

// This is the overflow allowance after the socket writer's own queue fills.
// Keep room for STUN, DTLS and RTCP even during a burst of UDP media.
const MAX_PENDING: usize = 32;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

enum Destination {
    Tcp(u64, mpsc::Sender<Bytes>),
    Udp(Arc<UdpSocket>, SocketAddr),
}

impl Destination {
    fn same_path(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Tcp(a, _), Self::Tcp(b, _)) => a == b,
            (Self::Udp(a, left), Self::Udp(b, right)) => Arc::ptr_eq(a, b) && left == right,
            _ => false,
        }
    }
    fn active(&self, selected: Option<TransportId>) -> bool {
        match (self, selected) {
            (_, None) => true,
            (Self::Tcp(id, _), Some(path)) => path == TransportId::Tcp(*id),
            (Self::Udp(_, _), Some(TransportId::Tcp(_))) => false,
            _ => true,
        }
    }
}

struct PendingWrite {
    destination: Destination,
    bytes: Bytes,
    deadline: Option<time::Instant>,
    history: Option<Box<RtpTrivialPacket>>,
}

/// Session-owned fallback queue. Both endpoints first attempt a synchronous
/// write and poll flush_one alongside network reads, timers and cancellation.
#[derive(Default)]
pub struct WriteQueue {
    timed_tcp_writer: Option<Duration>,
    pending: VecDeque<PendingWrite>,
    selected: Option<TransportId>,
    sent: Option<Box<RtpTrivialPacket>>,
}

impl WriteQueue {
    /// The TCP writer enforces the idle timeout at the socket and drops
    /// its receiver on failure. Waiting for a slot must not impose a
    /// second, shorter wall-clock limit on an entire queue of packets.
    pub fn with_timed_tcp_writer(idle: Duration) -> Self {
        Self {
            timed_tcp_writer: Some(idle),
            ..Self::default()
        }
    }

    pub fn select(&mut self, selected: Option<TransportId>) {
        self.selected = selected;
    }

    pub fn can_queue_media(&self) -> bool {
        !self
            .pending
            .iter()
            .any(|write| write.destination.active(self.selected))
    }

    pub fn take_sent_rtp(&mut self) -> Option<Box<RtpTrivialPacket>> {
        self.sent.take()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Drain only the selected physical route at EOF. Stale ICE checks must
    /// not hold the session open until their individual retry deadlines.
    pub async fn finish(
        &mut self,
        route: Option<(TransportId, SocketAddr)>,
    ) -> Result<(), WriteError> {
        self.selected = route.map(|(id, _)| id);
        self.pending
            .retain(|write| match (&write.destination, route) {
                (Destination::Tcp(id, _), Some((TransportId::Tcp(selected), _))) => *id == selected,
                (
                    Destination::Udp(_, dst),
                    Some((TransportId::UdpV4 | TransportId::UdpV6, peer)),
                ) => *dst == peer,
                _ => false,
            });
        while !self.pending.is_empty() {
            self.flush_one().await?;
        }
        Ok(())
    }

    /// A connectivity check may race a socket closing or refer to a previous
    /// ICE generation. Discard its retries, failing only for the selected path.
    pub fn reconcile_tcp(
        &mut self,
        selected: Option<TransportId>,
        is_open: impl FnOnce(u64) -> bool,
    ) -> Result<(), WriteError> {
        self.pending.retain(
            |write| !matches!(&write.destination, Destination::Tcp(_, tx) if tx.is_closed()),
        );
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
        id: u64,
        sender: &mpsc::Sender<Bytes>,
        bytes: Bytes,
        is_media: bool,
    ) -> Result<bool, WriteError> {
        let queued = self.pending.iter().any(
            |entry| matches!(&entry.destination, Destination::Tcp(_, s) if s.same_channel(sender)),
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
        let target = Destination::Tcp(id, sender.clone());
        if !target.active(self.selected) && self.pending.len() >= MAX_PENDING / 2 {
            tracing::debug!(
                id,
                "dropping blocked connectivity check on a non-selected path"
            );
            return Ok(true);
        }
        self.defer(target, bytes, None)?;
        Ok(true)
    }

    pub fn send_udp(
        &mut self,
        socket: &Arc<UdpSocket>,
        dst: SocketAddr,
        bytes: Bytes,
        is_media: bool,
        history: Option<Box<RtpTrivialPacket>>,
    ) -> Result<(), WriteError> {
        let target = Destination::Udp(socket.clone(), dst);
        if !self
            .pending
            .iter()
            .any(|entry| entry.destination.same_path(&target))
        {
            match socket.try_send_to(&bytes, dst) {
                Ok(_) => {
                    self.sent = history;
                    return Ok(());
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => {
                    tracing::warn!(%dst, %err, "UDP send failed");
                    return Err(WriteError::Datagram);
                }
            }
        }
        if is_media && self.pending.len() >= MAX_PENDING / 2 {
            tracing::debug!(%dst, "UDP media packet dropped under backpressure");
            return Ok(());
        }
        self.defer(target, bytes, history)
    }

    fn defer(
        &mut self,
        destination: Destination,
        bytes: Bytes,
        history: Option<Box<RtpTrivialPacket>>,
    ) -> Result<(), WriteError> {
        if self.pending.len() >= MAX_PENDING {
            return Err(WriteError::Full);
        }
        let deadline = match (&destination, self.timed_tcp_writer) {
            (Destination::Tcp(..), Some(_)) => None,
            (_, limit) => Some(
                time::Instant::now()
                    .checked_add(limit.unwrap_or(WRITE_TIMEOUT))
                    .ok_or(WriteError::Timeout)?,
            ),
        };
        self.pending.push_back(PendingWrite {
            destination,
            bytes,
            deadline,
            history,
        });
        Ok(())
    }

    pub async fn flush_one(&mut self) -> Result<(), WriteError> {
        if self.pending.is_empty() {
            return pending().await;
        }
        // Poll exactly the first write of each path. Losing a select race
        // leaves all bytes and their original deadlines in the owned queue.
        let (index, result) = {
            let mut ready = FuturesUnordered::new();
            for (index, write) in self.pending.iter().enumerate() {
                if self
                    .pending
                    .iter()
                    .take(index)
                    .any(|w| w.destination.same_path(&write.destination))
                {
                    continue;
                }
                ready.push(async move {
                    let send = async {
                        match &write.destination {
                            Destination::Tcp(_, sender) => {
                                let permit =
                                    sender.reserve().await.map_err(|_| WriteError::Closed)?;
                                permit.send(write.bytes.clone());
                            }
                            Destination::Udp(sock, dst) => {
                                sock.send_to(&write.bytes, dst)
                                    .await
                                    .map_err(|_| WriteError::Datagram)?;
                            }
                        }
                        Ok(())
                    };
                    let result = match write.deadline {
                        Some(deadline) => time::timeout_at(deadline, send)
                            .await
                            .unwrap_or(Err(WriteError::Timeout)),
                        None => send.await,
                    };
                    (index, result)
                });
            }
            ready.next().await.expect("nonempty queue has a path head")
        };
        let write = self.pending.remove(index).expect("polled entry exists");
        if let Err(error) = result {
            if write.destination.active(self.selected) {
                return Err(error);
            }
            self.pending
                .retain(|w| !w.destination.same_path(&write.destination));
            tracing::debug!(%error, "retiring blocked writes for an unselected path");
        } else {
            self.sent = write.history;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn finishing_drains_only_the_selected_tcp_writer() {
        let (probe, _held) = mpsc::channel(1);
        let (active, mut rx) = mpsc::channel(1);
        let mut queue = WriteQueue::default();
        for (id, sender) in [(1, &probe), (2, &active)] {
            sender.try_send(Bytes::new()).unwrap();
            queue
                .send_tcp(id, sender, Bytes::from_static(b"tail"), false)
                .unwrap();
        }
        rx.recv().await.unwrap();
        let start = time::Instant::now();
        queue
            .finish(Some((TransportId::Tcp(2), "127.0.0.1:80".parse().unwrap())))
            .await
            .unwrap();
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(rx.try_recv().unwrap(), Bytes::from_static(b"tail"));
        assert!(queue.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn blocked_control_retains_order_and_deadline_across_select_retries() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut queue = WriteQueue::default();
        let data = |n| Bytes::from(vec![n]);
        assert!(queue.send_tcp(1, &tx, data(1), true).unwrap());
        assert!(queue.send_tcp(1, &tx, data(2), false).unwrap());
        assert_eq!(rx.recv().await.unwrap(), data(1));
        assert!(!queue.send_tcp(1, &tx, data(3), true).unwrap());
        assert!(queue.send_tcp(1, &tx, data(4), false).unwrap());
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

    #[tokio::test(start_paused = true)]
    async fn unselected_tcp_pressure_cannot_block_or_expire_the_selected_path() {
        let (stale, _held) = mpsc::channel(1);
        let (active, mut rx) = mpsc::channel(1);
        stale.try_send(Bytes::new()).unwrap();
        active.try_send(Bytes::new()).unwrap();
        let mut queue = WriteQueue::default();
        queue.select(Some(TransportId::UdpV4));
        queue.send_tcp(1, &stale, Bytes::new(), false).unwrap();
        assert!(queue.can_queue_media());
        queue.select(Some(TransportId::Tcp(2)));
        queue
            .send_tcp(2, &active, Bytes::from_static(b"live"), false)
            .unwrap();
        assert!(!queue.can_queue_media());
        rx.recv().await.unwrap();
        queue.flush_one().await.unwrap();
        assert_eq!(rx.try_recv().unwrap(), Bytes::from_static(b"live"));
        assert!(queue.can_queue_media());
        queue.flush_one().await.unwrap();
        assert!(queue.is_empty());
    }

    #[tokio::test]
    async fn control_queue_reports_pressure_and_disconnection() {
        let (tx, rx) = mpsc::channel(1);
        let mut queue = WriteQueue::default();
        for _ in 0..=MAX_PENDING {
            assert!(queue.send_tcp(1, &tx, Bytes::new(), false).unwrap());
        }
        assert_eq!(
            queue.send_tcp(1, &tx, Bytes::new(), false),
            Err(WriteError::Full)
        );
        drop(rx);
        assert_eq!(queue.flush_one().await, Err(WriteError::Closed));
    }
}
