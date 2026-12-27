//! A WebTransport application stops immediately. Its CONNECT stream must
//! outlive that decision so QUIC can deliver a blocked or lost close capsule.
//! Keep the existing write queue, flow-control callbacks and endpoint owner.

use std::time::{Duration, Instant};

use bytes::Bytes;
use moq_formats::{
    transport::error_codes::SessionErrorCode,
    webtransport::{
        H3Frame, WebTransportClose,
        error_code::{H3_MESSAGE_ERROR, H3_NO_ERROR, WT_SESSION_GONE},
    },
};
use moq_quinn_proto::{StreamId, VarInt};
use wire_codec::WireEncode;

use super::{
    ConnectionClose, DeferredReset, MoqProtoError, QuicMoqConnectionDriver, UnderlayFramingEngine,
};

// A stalled peer must not hold the single-session HTTP/3 connection forever.
// This is a local best-effort drain limit, never extended by unrelated input.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Peer {
    // A WT_SESSION_GONE on a data stream can overtake the reason on CONNECT.
    AwaitReason,
    AwaitFin,
    Finished,
}

pub(super) struct Closing {
    id: StreamId,
    deadline: Instant,
    peer: Peer,
}

impl QuicMoqConnectionDriver {
    /// Continue driving only transport input, timeouts and transmits up to
    /// this absolute deadline, even after observing DriverPoll::close_reason.
    pub fn close_deadline(&self) -> Option<Instant> {
        self.closing.as_ref().map(|close| close.deadline)
    }

    pub(super) fn reported_close(&self) -> Option<ConnectionClose> {
        if self
            .closing
            .as_ref()
            .is_some_and(|c| c.peer == Peer::AwaitReason)
        {
            None
        } else {
            self.close_reason
        }
    }

    pub(super) fn active_connect(&self) -> Option<StreamId> {
        self.underlay
            .as_ref()
            .and_then(UnderlayFramingEngine::active_connect)
    }

    pub(super) fn closing_connect(&self, id: StreamId) -> bool {
        self.closing.as_ref().is_some_and(|c| c.id == id)
    }

    pub(super) fn close_wt_session(&mut self, now: Instant, id: StreamId, code: u64, reason: &str) {
        let code = u32::try_from(code).unwrap_or_else(|_| {
            self.failure.get_or_insert(MoqProtoError::Protocol(
                "WebTransport session error exceeds 32 bits",
            ));
            SessionErrorCode::InternalError.to_code() as u32
        });
        let bytes = WebTransportClose::new(code, reason)
            .encode_to_bytes()
            .and_then(|capsule| H3Frame::Data(capsule).encode_to_bytes());
        self.start_close(now, id, ConnectionClose::Local(code.into()), Peer::AwaitFin);
        match bytes {
            Ok(data) => self.enqueue_stream_write(now, id, data, true),
            Err(error) => {
                self.failure.get_or_insert(MoqProtoError::Format(error));
                self.reset_connect(id, WT_SESSION_GONE);
            }
        }
    }

    pub(super) fn peer_wt_close(&mut self, now: Instant, id: StreamId, code: u32, reason: &str) {
        let cause = ConnectionClose::peer_application(code.into(), reason.as_bytes());
        if let Some(close) = &mut self.closing {
            if close.peer != Peer::AwaitReason {
                // Simultaneous application close. Our own DATA already ends in FIN.
                return;
            }
            close.peer = Peer::AwaitFin;
            self.close_reason = Some(cause);
        } else {
            self.start_close(now, id, cause, Peer::AwaitFin);
        }
        // §6. The receiver closes the CONNECT response, without echoing the
        // peer's reason back to it.
        if !self.reset_in_progress(id) {
            self.enqueue_stream_write(now, id, Bytes::new(), true);
        }
    }

    pub(super) fn reject_connect(&mut self, now: Instant, id: StreamId, error: MoqProtoError) {
        let cause = ConnectionClose::WebTransport(H3_MESSAGE_ERROR);
        self.failure.get_or_insert(error);
        if self.closing.is_none() {
            self.start_close(now, id, cause, Peer::Finished);
        }
        self.close_reason = Some(cause);
        self.reset_connect(id, H3_MESSAGE_ERROR);
    }

    fn reset_connect(&mut self, id: StreamId, code: u64) {
        let code = VarInt::from_u64(code).unwrap_or(VarInt::MAX);
        let _ = self.conn.recv_stream(id).stop(code);
        self.send_buffers.remove(&id);
        let _ = self.conn.send_stream(id).reset(code);
        self.peer_connect_finished(id);
    }

    pub(super) fn peer_connect_finished(&mut self, id: StreamId) {
        if let Some(close) = &mut self.closing
            && close.id == id
        {
            close.peer = Peer::Finished;
        }
    }

    fn start_close(&mut self, now: Instant, id: StreamId, reason: ConnectionClose, peer: Peer) {
        self.closing = Some(Closing {
            id,
            deadline: now.checked_add(CLOSE_TIMEOUT).unwrap_or(now),
            peer,
        });
        self.close_reason = Some(reason);
        self.setup_deadline = None;
        self.pending_bi_opens.clear();
        self.pending_uni_opens.clear();
        self.reads.datagrams = false;
        let Some(ul) = &mut self.underlay else { return };
        let (receiving, sending) = ul.take_session_streams();
        let code = VarInt::from_u64(WT_SESSION_GONE).unwrap();
        for stream in receiving {
            let _ = self.conn.recv_stream(stream).stop(code);
        }
        for stream in sending {
            let _ = self.delivery.abort(stream, None);
            if let Some(prefix) = self.reliable.prefixes.get_mut(&stream) {
                prefix.transport_only();
            }
            self.reset_when_ready(
                now,
                stream,
                DeferredReset {
                    code,
                    end_stream: false,
                },
            );
        }
    }

    /// WT_SESSION_GONE is a protocol-level signal, not a MOQT control stream
    /// error. In particular, STOP_SENDING and RESET can arrive before DATA.
    pub(super) fn wt_gone(&mut self, now: Instant, id: StreamId, code: VarInt) -> bool {
        if code.into_inner() != WT_SESSION_GONE {
            return false;
        }
        let Some(connect) = self.active_connect() else {
            return false;
        };
        if id != connect && !self.underlay.as_ref().is_some_and(|ul| ul.associated(id)) {
            return false;
        }
        if self.closing.is_none() {
            self.start_close(
                now,
                connect,
                ConnectionClose::WebTransport(WT_SESSION_GONE),
                Peer::AwaitReason,
            );
        }
        true
    }

    pub(super) fn wt_stopped(&mut self, now: Instant, id: StreamId, raw: Option<VarInt>) -> bool {
        if let Some(code) = raw
            && !self.wt_gone(now, id, code)
            && self.active_connect() == Some(id)
        {
            return self.wt_reset(now, id, code);
        }
        if self.closing.is_none() {
            return false;
        }
        if self.closing_connect(id) {
            // The peer may stop reading immediately after sending a capsule.
            // Its receive half is independent. Keep reading the actual reason.
            self.send_buffers.remove(&id);
            if let Some(code) = raw {
                let _ = self.conn.send_stream(id).reset(code);
            }
        } else if self.send_buffers.contains_key(&id) {
            self.submit_reset(now, id, VarInt::from_u64(WT_SESSION_GONE).unwrap());
        }
        true
    }

    pub(super) fn wt_reset(&mut self, now: Instant, id: StreamId, code: VarInt) -> bool {
        if self.active_connect() == Some(id) || self.closing_connect(id) {
            let raw = code.into_inner();
            let cause = ConnectionClose::WebTransport(raw);
            match self.closing.as_ref().map(|close| close.peer) {
                None => self.start_close(now, id, cause, Peer::Finished),
                // RESET ends CONNECT without a capsule. Only the provisional
                // indication from another stream can still be superseded.
                Some(Peer::AwaitReason) => self.close_reason = Some(cause),
                Some(Peer::AwaitFin | Peer::Finished) => {}
            }
            self.reset_connect(id, raw);
            return true;
        }
        self.closing.is_some() || self.wt_gone(now, id, code)
    }

    pub(super) fn settle_wt_close(&mut self, now: Instant) {
        let Some(close) = &self.closing else { return };
        // Quinn retains the send half through acknowledgement of either FIN
        // or RESET. Do not let CONNECTION_CLOSE overtake the CONNECT exchange.
        if self.conn.is_closed() {
            self.closing = None;
        } else if now >= close.deadline
            || (close.peer == Peer::Finished && self.conn.send_stream(close.id).stopped().is_err())
        {
            self.conn
                .close(now, VarInt::from_u64(H3_NO_ERROR).unwrap(), Bytes::new());
            self.closing = None;
        }
    }
}
