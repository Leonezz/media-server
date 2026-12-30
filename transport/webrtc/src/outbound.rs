//! Backpressure belongs to the session loop, never to an inline socket wait.

use std::{collections::VecDeque, future::pending, io, net::SocketAddr, sync::Arc, time::Duration};

use bytes::{Bytes, BytesMut};
use futures::{StreamExt, stream::FuturesUnordered};
use rtp_formats::packet::RtpTrivialPacket;
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
    time,
};
use tokio_util::codec::Encoder;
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
// Media and unselected TCP checks may borrow this many slots. The rest
// stay available for control traffic on the active path.
const SHARED_LIMIT: usize = MAX_PENDING / 2;
pub(super) const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// One queue per physical RFC 4571 writer. The same limit applies to
/// unobserved completions, even if a fast socket frees all writer slots.
pub const TCP_QUEUE_CAP: usize = 256;

/// The writer takes the bytes and completes the receipt only after writing
/// the entire frame. Dropping it on any short/failed write wakes the owner.
pub struct TcpWrite {
    bytes: Bytes,
    completion: Option<oneshot::Sender<std::time::Instant>>,
}

impl TcpWrite {
    fn new(bytes: Bytes, track: bool) -> (Self, Option<oneshot::Receiver<std::time::Instant>>) {
        let (completion, rx) = track.then(oneshot::channel).unzip();
        (Self { bytes, completion }, rx)
    }

    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }
}

/// One authoritative cursor per RFC 4571 connection. After any write error
/// the caller closes this socket; a partly accepted frame cannot be retried.
pub struct TcpWriter<C> {
    id: u64,
    codec: C,
    buffer: BytesMut,
    idle: Duration,
}

impl<C: Encoder<Bytes, Error = io::Error>> TcpWriter<C> {
    pub fn new(id: u64, codec: C, idle: Duration) -> Self {
        Self {
            id,
            codec,
            buffer: BytesMut::new(),
            idle,
        }
    }

    pub async fn write(
        &mut self,
        socket: &mut (impl tokio::io::AsyncWrite + Unpin),
        write: TcpWrite,
        mut progress: impl FnMut(usize),
    ) -> Result<(), WriteError> {
        use tokio::io::AsyncWriteExt;
        // A retired route may leave frames in the physical writer's FIFO.
        // Discard only untouched frames; once started the cursor must finish
        // this frame or close the connection.
        if write
            .completion
            .as_ref()
            .is_some_and(oneshot::Sender::is_closed)
        {
            return Ok(());
        }
        let len = write.bytes.len();
        self.codec
            .encode(write.bytes, &mut self.buffer)
            .ctx(WriteError::Tcp, |e| {
                frame!("webrtc.tcp.frame", connection_id = self.id, bytes = len)
                    .with_reason(e.diagnostic())
            })?;
        let total = self.buffer.len();
        while !self.buffer.is_empty() {
            let written = total - self.buffer.len();
            let n = time::timeout(self.idle, socket.write_buf(&mut self.buffer))
                .await
                .ctx(WriteError::Timeout, |_| {
                    frame!("webrtc.tcp.write", connection_id = self.id, total, written)
                })?
                .ctx(WriteError::Tcp, |e| {
                    frame!("webrtc.tcp.write", connection_id = self.id, total, written)
                        .with_reason(e.diagnostic())
                })?;
            if n == 0 {
                return Err(io::Error::from(io::ErrorKind::WriteZero)).ctx(WriteError::Tcp, |e| {
                    frame!("webrtc.tcp.write", connection_id = self.id, total, written)
                        .with_reason(e.diagnostic())
                });
            }
            progress(n);
        }
        if let Some(completion) = write.completion {
            let _ = completion.send(time::Instant::now().into_std());
        }
        Ok(())
    }
}

pub enum TcpSend {
    Queued,
    Dropped(Option<Box<RtpTrivialPacket>>),
}

struct PendingTcp {
    written: oneshot::Receiver<std::time::Instant>,
    history: Option<Box<RtpTrivialPacket>>,
}

enum Flushed {
    Tcp(Option<oneshot::Receiver<std::time::Instant>>),
    Udp(u64),
}

enum Destination {
    Tcp(u64, mpsc::Sender<TcpWrite>),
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

    fn unselected_check(&self, selected: Option<TransportId>) -> Option<u64> {
        match self {
            Self::Tcp(id, _) if !self.active(selected) => Some(*id),
            _ => None,
        }
    }
}

fn discard_check(dropped: &mut FailureCount, id: u64) {
    if let Some(count) = dropped.record_at(time::Instant::now().into_std()) {
        tracing::debug!(
            operation = "webrtc.tcp.check",
            code = "queue.full",
            count,
            connection_id = id,
            "Discarding blocked connectivity check on an unselected path"
        );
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
    generation: u64,
    tcp: VecDeque<PendingTcp>,
    sent: Option<(Box<RtpTrivialPacket>, std::time::Instant)>,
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

    pub fn select(&mut self, selected: Option<TransportId>, generation: u64) {
        if self.selected != selected || self.generation != generation {
            // A previously selected writer may still finish after an ICE
            // restart (even on the same connection). Its receipts belong
            // exclusively to the retired selection.
            self.tcp.clear();
            self.pending.retain(|write| match write.destination {
                Destination::Tcp(id, _) => {
                    self.generation == generation && self.selected != Some(TransportId::Tcp(id))
                }
                Destination::Udp(..) => true,
            });
        }
        self.generation = generation;
        self.selected = selected;
    }

    pub fn can_queue_media(&self) -> bool {
        self.tcp.len() < TCP_QUEUE_CAP / 2
            && !self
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

    pub fn take_sent_rtp(&mut self) -> Option<(Box<RtpTrivialPacket>, std::time::Instant)> {
        self.sent.take()
    }

    /// A close notice, route change or cancellation may win a select race
    /// against completed writes. Keep their ordered prefix, leaving any
    /// failed receipt for the normal error path. Bounded by TCP_QUEUE_CAP.
    pub fn record_completed_tcp(
        &mut self,
        mut record: impl FnMut(&RtpTrivialPacket, std::time::Instant),
    ) {
        while self
            .tcp
            .front()
            .is_some_and(|write| !write.written.is_empty())
        {
            let mut write = self.tcp.pop_front().expect("nonempty receipt");
            if let Some(packet) = write.history {
                let at = write
                    .written
                    .try_recv()
                    .expect("only reader of a completed write");
                record(&packet, at);
            }
        }
    }

    pub fn udp_bytes_sent(&self) -> u64 {
        self.udp_bytes_sent
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.tcp.is_empty()
    }

    /// Drain only the selected physical route at EOF. Stale ICE checks must
    /// not hold the session open until their individual retry deadlines.
    pub async fn finish(
        &mut self,
        route: Option<(TransportId, SocketAddr)>,
        mut record: impl FnMut(&RtpTrivialPacket, std::time::Instant),
    ) -> Result<(), WriteError> {
        self.select(route.map(|(id, _)| id), self.generation);
        self.pending
            .retain(|write| match (&write.destination, route) {
                (Destination::Tcp(id, _), Some((TransportId::Tcp(selected), _))) => *id == selected,
                (
                    Destination::Udp(_, dst),
                    Some((TransportId::UdpV4 | TransportId::UdpV6, peer)),
                ) => *dst == peer,
                _ => false,
            });
        while !self.is_empty() {
            self.flush_one().await?;
            if let Some((packet, at)) = self.take_sent_rtp() {
                record(&packet, at);
            }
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

    /// Queue admission never commits RTP history. Only the writer can do that.
    pub fn send_tcp(
        &mut self,
        id: u64,
        sender: &mpsc::Sender<TcpWrite>,
        bytes: Bytes,
        is_media: bool,
        history: Option<Box<RtpTrivialPacket>>,
    ) -> Result<TcpSend, WriteError> {
        let selected = self.selected == Some(TransportId::Tcp(id));
        if is_media && !selected {
            return Ok(TcpSend::Dropped(history));
        }
        let queued = self.pending.iter().any(
            |entry| matches!(&entry.destination, Destination::Tcp(_, s) if s.same_channel(sender)),
        );
        if !queued && (!selected || self.tcp.len() < TCP_QUEUE_CAP) {
            match sender.try_reserve() {
                Ok(permit) => {
                    let (write, receipt) = TcpWrite::new(bytes, selected);
                    if let Some(written) = receipt {
                        self.tcp.push_back(PendingTcp { written, history });
                    }
                    permit.send(write);
                    return Ok(TcpSend::Queued);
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
            return Ok(TcpSend::Dropped(history));
        }
        let target = Destination::Tcp(id, sender.clone());
        if !target.active(self.selected) && self.pending.len() >= SHARED_LIMIT {
            discard_check(&mut self.probe_dropped, id);
            return Ok(TcpSend::Queued);
        }
        self.defer(target, bytes, None)?;
        Ok(TcpSend::Queued)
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
                    self.sent = history.map(|packet| (packet, time::Instant::now().into_std()));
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
        if is_media && !self.reserve_pending_slot(&target, SHARED_LIMIT) {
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

    /// A check queued before nomination can occupy even the control reserve.
    /// Keep the oldest checks that still fit, without moving active writes
    /// or changing their deadlines. An unselected TCP writer has no media.
    fn reserve_pending_slot(&mut self, target: &Destination, limit: usize) -> bool {
        if self.pending.len() < limit {
            return true;
        }
        let selected = self.selected;
        if !target.active(selected) {
            return false;
        }
        let protected = self
            .pending
            .iter()
            .filter(|write| write.destination.unselected_check(selected).is_none())
            .count();
        if protected >= limit {
            return false;
        }
        let mut keep = limit - protected - 1;
        self.pending.retain(|write| {
            let Some(id) = write.destination.unselected_check(selected) else {
                return true;
            };
            if keep > 0 {
                keep -= 1;
                return true;
            }
            discard_check(&mut self.probe_dropped, id);
            false
        });
        true
    }

    fn defer(
        &mut self,
        destination: Destination,
        bytes: Bytes,
        history: Option<Box<RtpTrivialPacket>>,
    ) -> Result<(), WriteError> {
        if !self.reserve_pending_slot(&destination, MAX_PENDING) {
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
        if self.is_empty() {
            return pending().await;
        }
        let selected = self.selected;
        let full = self.tcp.len() >= TCP_QUEUE_CAP;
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
                            Destination::Tcp(id, sender) => {
                                let track = selected == Some(TransportId::Tcp(*id));
                                if track && full {
                                    return pending().await;
                                }
                                let permit =
                                    sender.reserve().await.map_err(|_| WriteError::Closed)?;
                                let (write, receipt) = TcpWrite::new(write.bytes.clone(), track);
                                permit.send(write);
                                Ok(Flushed::Tcp(receipt))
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
                                Ok(Flushed::Udp(n as u64))
                            }
                        }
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
            tokio::select! {
                biased;
                result = async {
                    match self.tcp.front_mut() {
                        Some(write) => (&mut write.written).await,
                        None => pending().await,
                    }
                } => {
                    let write = self.tcp.pop_front().expect("polled a TCP receipt");
                    let at = result.map_err(|_| WriteError::Closed)?;
                    self.sent = write.history.map(|packet| (packet, at));
                    return Ok(());
                }
                Some(item) = ready.next() => item,
            }
        };
        let write = self.pending.remove(index).expect("polled entry exists");
        match result {
            Ok(Flushed::Udp(sent_bytes)) => {
                self.udp_bytes_sent = self.udp_bytes_sent.saturating_add(sent_bytes);
                self.sent = write
                    .history
                    .map(|packet| (packet, time::Instant::now().into_std()));
            }
            Ok(Flushed::Tcp(Some(written))) => self.tcp.push_back(PendingTcp {
                written,
                history: None,
            }),
            Ok(Flushed::Tcp(None)) => {}
            Err(error) => {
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
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use futures::FutureExt;
    use rtp_formats::header::{PayloadType, RtpHeaderBuilder};

    fn history(sequence: u16) -> Option<Box<RtpTrivialPacket>> {
        Some(Box::new(RtpTrivialPacket::new(
            RtpHeaderBuilder::new(PayloadType::try_from(96u8).unwrap())
                .sequence_number(sequence)
                .build(),
            Bytes::from_static(b"frame"),
        )))
    }

    fn acknowledge(write: TcpWrite) {
        write
            .completion
            .unwrap()
            .send(time::Instant::now().into_std())
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn tcp_commits_at_writer_time_once_and_keeps_the_prefix_on_failure() {
        let (tx, mut rx) = mpsc::channel(3);
        let mut queue = WriteQueue::default();
        queue.select(Some(TransportId::Tcp(7)), 0);
        for seq in 1..=3 {
            queue
                .send_tcp(7, &tx, Bytes::new(), true, history(seq))
                .unwrap();
        }
        assert!(queue.take_sent_rtp().is_none());
        assert!(queue.flush_one().now_or_never().is_none());
        let first = rx.try_recv().unwrap();
        assert!(queue.flush_one().now_or_never().is_none());
        let written = time::Instant::now().into_std();
        acknowledge(first);
        time::advance(Duration::from_secs(2)).await;
        queue.flush_one().await.unwrap();
        let (packet, at) = queue.take_sent_rtp().unwrap();
        assert_eq!((packet.header.sequence_number, at), (1, written));
        assert!(queue.take_sent_rtp().is_none());
        acknowledge(rx.try_recv().unwrap());
        drop(rx);
        let mut prefix = Vec::new();
        let route = Some((TransportId::Tcp(7), "127.0.0.1:80".parse().unwrap()));
        let result = queue
            .finish(route, |packet, _| {
                prefix.push(packet.header.sequence_number)
            })
            .await;
        assert!(matches!(result, Err(WriteError::Closed)));
        assert_eq!(prefix, [2]);
    }

    #[tokio::test]
    async fn old_tcp_receipts_neither_commit_nor_block_the_new_selection() {
        let (old, mut old_rx) = mpsc::channel(1);
        let (active, mut rx) = mpsc::channel(2);
        let mut queue = WriteQueue::default();
        queue.select(Some(TransportId::Tcp(1)), 0);
        queue
            .send_tcp(1, &old, Bytes::new(), true, history(1))
            .unwrap();
        queue.select(Some(TransportId::Tcp(2)), 0);
        queue
            .send_tcp(2, &active, Bytes::new(), true, history(2))
            .unwrap();
        queue.select(Some(TransportId::Tcp(2)), 1);
        queue
            .send_tcp(2, &active, Bytes::new(), true, history(3))
            .unwrap();
        for stale in [old_rx.try_recv().unwrap(), rx.try_recv().unwrap()] {
            assert!(
                stale
                    .completion
                    .unwrap()
                    .send(time::Instant::now().into_std())
                    .is_err()
            );
        }
        assert!(queue.flush_one().now_or_never().is_none());
        acknowledge(rx.try_recv().unwrap());
        queue.flush_one().await.unwrap();
        assert_eq!(queue.take_sent_rtp().unwrap().0.header.sequence_number, 3);
        assert!(queue.is_empty());
    }

    #[tokio::test]
    async fn tcp_limits_cover_unobserved_receipts_and_leave_room_for_control() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut queue = WriteQueue::default();
        queue.select(Some(TransportId::Tcp(4)), 0);
        for seq in 0..TCP_QUEUE_CAP {
            assert_eq!(queue.can_queue_media(), seq < TCP_QUEUE_CAP / 2);
            assert!(matches!(
                queue.send_tcp(4, &tx, Bytes::new(), true, history(seq as u16)),
                Ok(TcpSend::Queued)
            ));
            acknowledge(rx.try_recv().unwrap());
        }
        assert!(
            matches!(queue.send_tcp(4, &tx, Bytes::new(), true, history(500)), Ok(TcpSend::Dropped(Some(packet))) if packet.header.sequence_number == 500)
        );
        assert!(matches!(
            queue.send_tcp(4, &tx, Bytes::new(), false, None),
            Ok(TcpSend::Queued)
        ));
        assert!(rx.try_recv().is_err());
        let mut prefix = Vec::new();
        let route = Some((TransportId::Tcp(4), "127.0.0.1:80".parse().unwrap()));
        let (result, ()) = tokio::join!(
            queue.finish(route, |packet, _| prefix
                .push(packet.header.sequence_number)),
            async {
                acknowledge(rx.recv().await.unwrap());
            }
        );
        result.unwrap();
        assert_eq!(prefix, (0..TCP_QUEUE_CAP as u16).collect::<Vec<_>>());
        assert!(queue.is_empty() && queue.can_queue_media());
    }

    #[tokio::test]
    async fn retiring_udp_only_releases_unwritten_packets_on_that_socket() {
        let old = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let current = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let dst = current.local_addr().unwrap();
        let mut queue = WriteQueue::default();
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
        assert_eq!(queue.take_sent_rtp().unwrap().0.header.sequence_number, 1);
        let mut sent = Vec::new();
        while !queue.is_empty() {
            queue.flush_one().await.unwrap();
            if let Some((packet, _)) = queue.take_sent_rtp() {
                sent.push(packet.header.sequence_number);
            }
        }
        assert_eq!(sent, [3]);
        assert_eq!(queue.udp_bytes_sent(), 7);
        assert_eq!(rx.try_recv().unwrap().bytes, Bytes::from_static(b"tcp"));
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
            sender
                .try_send(TcpWrite::new(Bytes::new(), false).0)
                .unwrap();
            queue
                .send_tcp(id, sender, Bytes::from_static(b"tail"), false, None)
                .unwrap();
        }
        rx.recv().await.unwrap();
        let start = time::Instant::now();
        let route = Some((TransportId::Tcp(2), "127.0.0.1:80".parse().unwrap()));
        assert!(
            queue
                .finish(route, |_, _| unreachable!())
                .now_or_never()
                .is_none()
        );
        let tail = rx.try_recv().unwrap();
        assert_eq!(tail.bytes, Bytes::from_static(b"tail"));
        acknowledge(tail);
        queue.finish(route, |_, _| unreachable!()).await.unwrap();
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert!(queue.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn blocked_control_retains_order_and_deadline_across_select_retries() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut queue = WriteQueue::default();
        let data = |n| Bytes::from(vec![n]);
        queue.select(Some(TransportId::Tcp(1)), 0);
        assert!(matches!(
            queue.send_tcp(1, &tx, data(1), true, None),
            Ok(TcpSend::Queued)
        ));
        assert!(matches!(
            queue.send_tcp(1, &tx, data(2), false, None),
            Ok(TcpSend::Queued)
        ));
        let first = rx.recv().await.unwrap();
        assert_eq!(first.bytes, data(1));
        acknowledge(first);
        queue.record_completed_tcp(|_, _| unreachable!());
        assert!(matches!(
            queue.send_tcp(1, &tx, data(3), true, None),
            Ok(TcpSend::Dropped(None))
        ));
        assert!(matches!(
            queue.send_tcp(1, &tx, data(4), false, None),
            Ok(TcpSend::Queued)
        ));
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
        assert_eq!(rx.recv().await.unwrap().bytes, data(2));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn unselected_tcp_pressure_cannot_block_or_expire_the_selected_path() {
        let (stale, _held) = mpsc::channel(1);
        let (active, mut rx) = mpsc::channel(1);
        stale
            .try_send(TcpWrite::new(Bytes::new(), false).0)
            .unwrap();
        active
            .try_send(TcpWrite::new(Bytes::new(), false).0)
            .unwrap();
        let mut queue = WriteQueue::default();
        queue.select(Some(TransportId::UdpV4), 0);
        queue
            .send_tcp(1, &stale, Bytes::new(), false, None)
            .unwrap();
        assert!(queue.can_queue_media());
        queue.select(Some(TransportId::Tcp(2)), 0);
        queue
            .send_tcp(2, &active, Bytes::from_static(b"live"), false, None)
            .unwrap();
        assert!(!queue.can_queue_media());
        rx.recv().await.unwrap();
        queue.flush_one().await.unwrap();
        let live = rx.try_recv().unwrap();
        assert_eq!(live.bytes, Bytes::from_static(b"live"));
        acknowledge(live);
        queue.flush_one().await.unwrap();
        assert!(queue.can_queue_media());
        queue.flush_one().await.unwrap();
        assert!(queue.is_empty());
    }

    #[tokio::test]
    async fn blocked_tcp_checks_yield_to_selected_udp_without_committing_early() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dst = peer.local_addr().unwrap();
        let selected = Some(TransportId::UdpV4);
        for (initial, limit) in [(selected, SHARED_LIMIT), (None, MAX_PENDING)] {
            let mut queue = WriteQueue::default();
            queue.select(initial, 0);
            let (tx, _blocked) = mpsc::channel(1);
            tx.try_send(TcpWrite::new(Bytes::new(), false).0).unwrap();
            for i in 1..=limit {
                queue
                    .send_tcp(7, &tx, Bytes::from(vec![i as u8]), false, None)
                    .unwrap();
            }
            queue.select(selected, 0);
            assert!(queue.can_queue_media());
            assert_eq!(queue.pending.len(), limit);
            // A preceding datagram in the same burst forces the deferred
            // path deterministically, without relying on socket readiness.
            queue
                .defer(
                    Destination::Udp(socket.clone(), dst),
                    Bytes::from_static(b"control"),
                    None,
                )
                .unwrap();
            queue
                .send_udp(
                    &socket,
                    dst,
                    Bytes::from_static(b"audio"),
                    true,
                    history(11),
                )
                .unwrap();
            assert_eq!(queue.udp_bytes_sent(), 0);
            assert!(queue.take_sent_rtp().is_none());
            assert_eq!(queue.pending.len(), SHARED_LIMIT);
            assert_eq!(queue.udp_dropped.total(), 0);
            assert_eq!(
                queue.probe_dropped.total(),
                (limit + 2 - SHARED_LIMIT) as u64
            );
            queue.flush_one().await.unwrap();
            assert!(queue.take_sent_rtp().is_none());
            assert!(
                !queue.can_queue_media(),
                "the media write must still be queued"
            );
            queue.flush_one().await.unwrap();
            assert_eq!(queue.take_sent_rtp().unwrap().0.header.sequence_number, 11);
            assert!(queue.take_sent_rtp().is_none());
            assert_eq!(queue.udp_bytes_sent(), 12);
            assert!(queue.can_queue_media());
            for (i, check) in queue.pending.iter().enumerate() {
                assert_eq!(check.bytes.as_ref(), &[(i + 1) as u8]);
            }
            for expected in [b"control".as_slice(), b"audio".as_slice()] {
                let mut buf = [0; 16];
                let n = peer.recv(&mut buf).await.unwrap();
                assert_eq!(&buf[..n], expected);
            }
        }
    }

    #[tokio::test]
    async fn selected_udp_burst_preserves_control_slots_and_the_hard_bound() {
        let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let dst = socket.local_addr().unwrap();
        let mut queue = WriteQueue::default();
        queue.select(Some(TransportId::UdpV4), 0);
        queue
            .defer(Destination::Udp(socket.clone(), dst), Bytes::new(), None)
            .unwrap();
        for _ in 0..MAX_PENDING {
            queue
                .send_udp(&socket, dst, Bytes::new(), true, None)
                .unwrap();
        }
        assert_eq!(queue.pending.len(), SHARED_LIMIT);
        for _ in SHARED_LIMIT..MAX_PENDING {
            queue
                .send_udp(&socket, dst, Bytes::new(), false, None)
                .unwrap();
        }
        assert_eq!(queue.pending.len(), MAX_PENDING);
        assert!(matches!(
            queue.send_udp(&socket, dst, Bytes::new(), false, None),
            Err(WriteError::Full)
        ));
    }

    #[tokio::test]
    async fn control_queue_reports_pressure_and_disconnection() {
        let (tx, rx) = mpsc::channel(1);
        let mut queue = WriteQueue::default();
        for _ in 0..=MAX_PENDING {
            assert!(matches!(
                queue.send_tcp(1, &tx, Bytes::new(), false, None),
                Ok(TcpSend::Queued)
            ));
        }
        assert!(matches!(
            queue.send_tcp(1, &tx, Bytes::new(), false, None),
            Err(WriteError::Full)
        ));
        drop(rx);
        assert!(matches!(queue.flush_one().await, Err(WriteError::Closed)));
    }
}
