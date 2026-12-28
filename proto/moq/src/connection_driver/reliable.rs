//! A reliable reset has two commit points. Quinn must first accept the
//! identifying bytes. The connection must then outlive their retransmissions.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Weak},
    time::Instant,
};

use bytes::Bytes;
use moq_formats::{
    primitives::RequestId,
    transport::{data_streams::UniStreamHeader, error_codes::StreamResetErrorCode},
};
use moq_quinn_proto::{Connection, ResetAtError, StreamId, VarInt};
use wire_codec::WireFrame;

use super::{
    MoqProtoError, MoqProtoResult, OutboundStreamBuffer, OutboundUniContext, PendingUniOpen,
    QuicMoqConnectionDriver,
};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct ReliableResets {
    pub(super) prefixes: HashMap<StreamId, Prefix>,
    pub(super) awaiting_ack: HashSet<StreamId>,
    pub(super) fills_awaiting_header_ack: HashMap<StreamId, Weak<[u8]>>,
}

impl ReliableResets {
    /// Raw QUIC and older browser transports can lack RESET_STREAM_AT. A plain reset drops all
    /// unsent bytes, so let Quinn finish sending this tiny FETCH_HEADER first.
    /// Only a failed Fill takes this path. The normal write queue keeps its
    /// stream slot through acknowledgement, even after draining its chunks.
    pub(super) fn retain_fill_header(
        &mut self,
        id: StreamId,
        transport: Option<&[u8]>,
        header: &[u8],
    ) -> Bytes {
        let owner: Arc<[u8]> = match transport {
            Some(prefix) => [prefix, header].concat().into(),
            None => header.into(),
        };
        self.fills_awaiting_header_ack
            .insert(id, Arc::downgrade(&owner));
        Bytes::from_owner(owner)
    }

    pub(super) fn reap(&mut self, conn: &mut Connection) {
        // Quinn does not emit Finished for reset streams. At the pinned
        // revision the send half survives until both the RESET_STREAM_AT
        // frame and all bytes below Reliable Size are acknowledged. A
        // STOP_SENDING alone only changes Ok(None) to Ok(Some(code)).
        self.awaiting_ack
            .retain(|&id| conn.send_stream(id).stopped().is_ok());
    }
}

impl PendingUniOpen {
    /// MOQT §11.3.2. Use the actual wire length. A SUBGROUP_HEADER can carry
    /// optional fields, and the first object can share this buffer.
    pub(super) fn header_len(&self) -> MoqProtoResult<usize> {
        if matches!(self.context, OutboundUniContext::Control) {
            return Ok(0);
        }
        UniStreamHeader::peek_frame_len(&self.initial_bytes)?
            .ok_or(MoqProtoError::Protocol("missing MOQT data stream header"))
    }
}

pub(super) struct Prefix {
    transport: usize,
    total: usize,
    accepted: usize,
}

impl Prefix {
    pub(super) fn new(transport: usize, application: usize) -> Self {
        Self {
            transport,
            total: transport + application,
            accepted: 0,
        }
    }

    pub(super) fn advance(&mut self, n: usize) {
        self.accepted += n.min(self.remaining());
    }

    pub(super) fn remaining(&self) -> usize {
        self.total - self.accepted
    }

    /// Session termination guarantees the association header (§4.4), but
    /// must not write any additional application bytes.
    pub(super) fn transport_only(&mut self) {
        self.total = self.transport;
        self.accepted = self.accepted.min(self.transport);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DeferredReset {
    pub(super) code: VarInt,
    pub(super) end_stream: bool,
}

impl OutboundStreamBuffer {
    /// Detach a cancelled payload even when a flow-control window splits the
    /// WT prefix or MOQT header. A short slice could pin a whole GOP.
    fn defer_reset(&mut self, reset: DeferredReset, remaining: usize) -> bool {
        self.reset = Some(reset);
        self.retain_prefix(remaining)
    }

    pub(super) fn retain_prefix(&mut self, mut remaining: usize) -> bool {
        self.fin_pending = false;
        for bytes in self.partial.iter_mut().chain(self.chunks.iter_mut()) {
            if bytes.len() > remaining {
                *bytes = Bytes::copy_from_slice(&bytes[..remaining]);
            }
            remaining -= bytes.len();
        }
        self.chunks.retain(|bytes| !bytes.is_empty());
        remaining == 0
    }
}

impl QuicMoqConnectionDriver {
    pub(super) fn finish_failed_fill(&mut self, now: Instant, id: StreamId, request: RequestId) {
        let code = self
            .moqt
            .as_ref()
            .and_then(|moqt| moqt.fetch_reset_code(request))
            .unwrap_or(StreamResetErrorCode::InternalError);
        self.reset_outbound(now, id, code);
        if let Some(moqt) = &mut self.moqt {
            moqt.notify_fetch_finished(request);
        }
    }

    pub(super) fn poll_resets(&mut self, now: Instant) {
        self.reliable.reap(&mut self.conn);
        if self.close_reason.is_some() || self.reliable.fills_awaiting_header_ack.is_empty() {
            return;
        }
        // Quinn retains the owner supplied to write_chunks while any range
        // needs retransmission. STOP and cancellation retire the waiter before
        // releasing its bytes, so neither can be mistaken for a header ACK.
        let ready: Vec<_> = self
            .reliable
            .fills_awaiting_header_ack
            .iter()
            .filter(|(_, owner)| owner.strong_count() == 0)
            .map(|(&id, _)| id)
            .collect();
        for id in ready {
            if let Some(request) = self.delivery.fetch_request(id) {
                self.finish_failed_fill(now, id, request);
            }
        }
    }

    pub(super) fn reset_in_progress(&self, id: StreamId) -> bool {
        self.reliable.awaiting_ack.contains(&id)
            || self
                .send_buffers
                .get(&id)
                .is_some_and(|buf| buf.reset.is_some())
    }

    pub(super) fn reset_when_ready(&mut self, now: Instant, id: StreamId, reset: DeferredReset) {
        let remaining = self.reliable.prefixes.get(&id).map_or(0, Prefix::remaining);
        if remaining != 0 {
            if self
                .send_buffers
                .get_mut(&id)
                .is_some_and(|buf| buf.defer_reset(reset, remaining))
            {
                self.flush_stream(now, id);
            } else {
                self.fail_write(
                    now,
                    MoqProtoError::Protocol("missing reliable stream prefix"),
                );
            }
            return;
        }
        self.submit_reset(now, id, reset.code);
        if reset.end_stream
            && let Some(moqt) = &mut self.moqt
        {
            moqt.end_outbound_stream(id);
        }
    }

    pub(super) fn submit_reset(&mut self, now: Instant, id: StreamId, code: VarInt) {
        if let Some(ul) = &mut self.underlay {
            ul.release_send(id);
        }
        self.reliable.fills_awaiting_header_ack.remove(&id);
        self.send_buffers.remove(&id);
        // A late STOP_SENDING must never shorten an outstanding prefix.
        if self.reliable.awaiting_ack.contains(&id) {
            return;
        }
        let prefix = self.reliable.prefixes.remove(&id);
        if !self.conn.peer_supports_reset_stream_at() {
            // MOQT §1.4, raw QUIC and pre-reliable-reset WT. Retain the
            // stream through the reset ACK even when no prefix is required.
            if self.conn.send_stream(id).reset(code).is_ok() {
                self.reliable.awaiting_ack.insert(id);
            }
            return;
        }
        let reliable_size = match prefix {
            Some(p) if p.remaining() == 0 => p.total,
            // After STOP_SENDING Quinn no longer accepts writes. The peer
            // does not want more objects, but WT §4.4 still needs its header.
            Some(p) if p.accepted >= p.transport => p.transport,
            Some(_) => {
                self.fail_write(
                    now,
                    MoqProtoError::Protocol("stopped during WebTransport header"),
                );
                return;
            }
            // Peer-initiated bidirectional streams have no local WT prefix.
            None => 0,
        };
        match self
            .conn
            .send_stream(id)
            .reset_at(code, reliable_size as u64)
        {
            Ok(()) => {
                self.reliable.awaiting_ack.insert(id);
            }
            // An already acknowledged FIN can race with a peer cancellation.
            Err(ResetAtError::ClosedStream) => {}
            Err(_) => self.fail_write(now, MoqProtoError::Protocol("QUIC rejected reliable reset")),
        }
    }
}
