//! Backpressure belongs to the session loop, never to an inline socket wait.

use std::{collections::VecDeque, future::pending, io, net::SocketAddr, sync::Arc, time::Duration};

use bytes::Bytes;
use futures::{StreamExt, stream::FuturesUnordered};
use rtp_formats::packet::RtpTrivialPacket;
use tokio::{net::UdpSocket, sync::mpsc, time};
use yams_diagnostics::{
    Diagnostic, FailureCount, Reason, ResultExt, find_source, frame, log_failure, with_context,
};

use super::TransportId;

/// Terminal failures are surfaced to the session instead of silently dropping
/// a connectivity check, handshake flight or RTCP packet.
#[with_context]
#[derive(Debug, thiserror::Error)]
#[error("{}", self.reason())]
pub enum WriteError {
    Closed,
    Full,
    TunnelClosed,
    TunnelFull,
    #[context]
    Tunnel,
    DeadlineOverflow,
    #[context]
    Timeout,
    #[context]
    Datagram,
    #[context]
    Tcp,
    #[context]
    Worker,
}

impl WriteError {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Closed => "tcp_writer_closed",
            Self::Full => "control_queue_full",
            Self::TunnelClosed => "ice_tunnel_closed",
            Self::TunnelFull => "ice_tunnel_queue_full",
            Self::Tunnel(_) => "ice_tunnel_io_failed",
            Self::Timeout(_) | Self::DeadlineOverflow => "transport_write_timeout",
            Self::Datagram(_) => "udp_write_failed",
            Self::Tcp(_) | Self::Worker(_) => "tcp_writer_closed",
        }
    }
}

impl Diagnostic for WriteError {
    fn diagnostic(&self) -> Option<Reason> {
        find_source::<io::Error>(self)
            .and_then(Diagnostic::diagnostic)
            .or_else(|| Some(Reason::new(self.reason())))
    }
}

// This is the overflow allowance after the socket writer's own queue fills.
// Keep room for STUN, DTLS and RTCP even during a burst of UDP media.
const MAX_PENDING: usize = 32;
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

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
    udp_bytes_sent: u64,
    udp_dropped: FailureCount,
    tcp_dropped: FailureCount,
    probe_dropped: FailureCount,
    retired: FailureCount,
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

    /// Release deferred writes for precisely this retired socket. Completed
    /// writes still belong to the owner of their send acknowledgement.
    /// Returns the number of unsent datagrams discarded.
    pub fn retire_udp(&mut self, socket: &Arc<UdpSocket>) -> usize {
        let before = self.pending.len();
        self.pending.retain(|write| {
            !matches!(&write.destination, Destination::Udp(bound, _) if Arc::ptr_eq(bound, socket))
        });
        before - self.pending.len()
    }

    pub fn take_sent_rtp(&mut self) -> Option<Box<RtpTrivialPacket>> {
        self.sent.take()
    }

    pub fn udp_bytes_sent(&self) -> u64 {
        self.udp_bytes_sent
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
            if let Some(count) = self
                .tcp_dropped
                .record_at(tokio::time::Instant::now().into_std())
            {
                tracing::warn!(
                    operation = "webrtc.tcp.send",
                    code = "queue.full",
                    count,
                    connection_id = id,
                    bytes = bytes.len(),
                    "TCP media dropped under backpressure"
                );
            }
            return Ok(false);
        }
        let target = Destination::Tcp(id, sender.clone());
        if !target.active(self.selected) && self.pending.len() >= MAX_PENDING / 2 {
            if let Some(count) = self
                .probe_dropped
                .record_at(tokio::time::Instant::now().into_std())
            {
                tracing::debug!(
                    operation = "webrtc.tcp.check",
                    code = "queue.full",
                    count,
                    connection_id = id,
                    "Discarding blocked connectivity check on an unselected path"
                );
            }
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
                Ok(n) => {
                    self.udp_bytes_sent = self.udp_bytes_sent.saturating_add(n as u64);
                    self.sent = history;
                    return Ok(());
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => {
                    return Err(err).ctx(WriteError::Datagram, |e| {
                        frame!(
                            "webrtc.udp.send",
                            bytes = bytes.len(),
                            ipv6 = dst.is_ipv6(),
                            is_media
                        )
                        .with_reason(e.diagnostic())
                    });
                }
            }
        }
        if is_media && self.pending.len() >= MAX_PENDING / 2 {
            if let Some(count) = self
                .udp_dropped
                .record_at(tokio::time::Instant::now().into_std())
            {
                tracing::warn!(
                    operation = "webrtc.udp.send",
                    code = "queue.full",
                    count,
                    pending = self.pending.len(),
                    bytes = bytes.len(),
                    "UDP media dropped under backpressure"
                );
            }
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
                    .ok_or(WriteError::DeadlineOverflow)?,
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
                                let n = sock.send_to(&write.bytes, dst).await.ctx(
                                    WriteError::Datagram,
                                    |e| {
                                        frame!(
                                            "webrtc.udp.flush",
                                            bytes = write.bytes.len(),
                                            ipv6 = dst.is_ipv6()
                                        )
                                        .with_reason(e.diagnostic())
                                    },
                                )?;
                                return Ok(Some(n as u64));
                            }
                        }
                        Ok(None)
                    };
                    let result = match write.deadline {
                        Some(deadline) => time::timeout_at(deadline, send)
                            .await
                            .ctx(WriteError::Timeout, |_| {
                                frame!(
                                    "webrtc.queue.flush",
                                    bytes = write.bytes.len(),
                                    tcp = matches!(write.destination, Destination::Tcp(..))
                                )
                            })
                            .and_then(|result| result),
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
            if let Some(count) = self
                .retired
                .record_at(tokio::time::Instant::now().into_std())
            {
                log_failure!(
                    DEBUG,
                    "webrtc.retire_path",
                    &error,
                    error.diagnostic_or(error.reason()),
                    "Retired blocked writes for an unselected path",
                    count = count
                );
            }
        } else {
            if let Ok(Some(sent_bytes)) = result {
                self.udp_bytes_sent = self.udp_bytes_sent.saturating_add(sent_bytes);
            }
            self.sent = write.history;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn retiring_udp_only_releases_unwritten_packets_on_that_socket() {
        use rtp_formats::header::{PayloadType, RtpHeaderBuilder};

        let old = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let current = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let dst = current.local_addr().unwrap();
        let mut queue = WriteQueue::default();
        let history = |seq| {
            Some(Box::new(RtpTrivialPacket::new(
                RtpHeaderBuilder::new(PayloadType::try_from(96u8).unwrap())
                    .sequence_number(seq)
                    .build(),
                Bytes::from_static(b"frame"),
            )))
        };
        old.writable().await.unwrap();
        queue
            .send_udp(&old, dst, Bytes::from_static(b"sent"), true, history(1))
            .unwrap();
        queue
            .defer(
                Destination::Udp(old.clone(), dst),
                Bytes::from_static(b"stale"),
                history(2),
            )
            .unwrap();
        queue
            .defer(
                Destination::Udp(current.clone(), dst),
                Bytes::from_static(b"new"),
                history(3),
            )
            .unwrap();
        let (tx, mut rx) = mpsc::channel(1);
        queue
            .defer(Destination::Tcp(1, tx), Bytes::from_static(b"tcp"), None)
            .unwrap();

        assert_eq!(queue.retire_udp(&old), 1);
        assert_eq!(queue.retire_udp(&old), 0);
        assert_eq!(Arc::strong_count(&old), 1);
        assert_eq!(queue.udp_bytes_sent(), 4);
        assert_eq!(queue.take_sent_rtp().unwrap().header.sequence_number, 1);
        let mut sent = Vec::new();
        while !queue.is_empty() {
            queue.flush_one().await.unwrap();
            if let Some(packet) = queue.take_sent_rtp() {
                sent.push(packet.header.sequence_number);
            }
        }
        assert_eq!(sent, [3]);
        assert_eq!(queue.udp_bytes_sent(), 7);
        assert_eq!(rx.try_recv().unwrap(), Bytes::from_static(b"tcp"));
    }

    #[tokio::test]
    async fn immediate_and_deferred_datagram_failures_keep_the_io_source_and_stage() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let dst = socket.local_addr().unwrap();
        let oversize = Bytes::from(vec![0u8; 65536]);
        let mut queue = WriteQueue::default();
        socket.writable().await.unwrap();
        let immediate = queue
            .send_udp(&socket, dst, oversize.clone(), false, None)
            .unwrap_err();
        queue
            .defer(Destination::Udp(socket, dst), oversize, None)
            .unwrap();
        let deferred = queue.flush_one().await.unwrap_err();
        for (error, stage) in [
            (immediate, "webrtc.udp.send"),
            (deferred, "webrtc.udp.flush"),
        ] {
            assert!(matches!(error, WriteError::Datagram(_)));
            assert_eq!(error.reason(), "udp_write_failed");
            assert!(find_source::<io::Error>(&error).is_some());
            let report = yams_diagnostics::DiagnosticReport::capture(&error);
            assert_eq!(report.frames()[0].operation(), stage);
            assert!(report.to_string().contains("bytes=65536"));
            assert!(!report.to_string().contains("127.0.0.1"));
        }
        assert!(queue.is_empty());
    }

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
        let timeout = queue.flush_one().await.unwrap_err();
        assert!(matches!(timeout, WriteError::Timeout(_)));
        assert!(find_source::<time::error::Elapsed>(&timeout).is_some());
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
        assert!(matches!(
            queue.send_tcp(1, &tx, Bytes::new(), false),
            Err(WriteError::Full)
        ));
        drop(rx);
        assert!(matches!(queue.flush_one().await, Err(WriteError::Closed)));
    }
}
