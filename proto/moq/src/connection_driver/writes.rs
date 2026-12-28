//! Stream creation and writes. QUIC can defer both allocating a stream ID
//! and accepting bytes on an existing stream. Neither is a delivery ACK.

use std::time::Instant;

use bytes::Bytes;
use moq_formats::{
    primitives::RequestId,
    transport::error_codes::{SessionErrorCode, StreamResetErrorCode},
    webtransport::{h3_stream_error_to_wt, wt_stream_error_to_h3},
};
use moq_quinn_proto::{Dir, FinishError, StreamId, VarInt, WriteError};

use super::{
    DeferredReset, DeliveryWrites, MoqProtoError, MoqProtoResult, MoqUnderlayKind,
    OutboundStreamBuffer, OutboundUniContext, QuicMoqConnectionDriver, priority::next_uni_open,
    reliable::Prefix,
};

#[derive(Debug, PartialEq, Eq)]
enum Flush {
    Blocked,
    Stopped(Option<VarInt>),
    WriteZero,
    Complete,
    Finish,
    Reset(DeferredReset),
    ResetIncompleteFill(RequestId),
}

impl OutboundStreamBuffer {
    /// Advance only the suffix accepted by QUIC. In particular, a WT prefix
    /// alone can never complete an application header or CONNECT response.
    fn flush(
        &mut self,
        id: StreamId,
        delivery: &mut DeliveryWrites,
        mut write: impl FnMut(&mut Bytes) -> Result<usize, WriteError>,
    ) -> Flush {
        while let Some(mut chunk) = self.partial.take().or_else(|| {
            let front = self.chunks.front_mut()?;
            let part = delivery.subgroups.take_chunk(id, front);
            if front.is_empty() {
                self.chunks.pop_front();
            }
            Some(part)
        }) {
            match write(&mut chunk) {
                Ok(0) => return Flush::WriteZero,
                Ok(written) => {
                    delivery.subgroups.written(id, written);
                    if !chunk.is_empty() {
                        // Probe again so Quinn records us in its blocked-stream
                        // list and emits Writable when connection credit returns.
                        self.partial = Some(chunk);
                    }
                }
                Err(WriteError::Blocked) => {
                    self.partial = Some(chunk);
                    return Flush::Blocked;
                }
                Err(WriteError::Stopped(code)) => return Flush::Stopped(Some(code)),
                Err(WriteError::ClosedStream) => return Flush::Stopped(None),
            }
        }
        if let Some(reset) = self.reset {
            Flush::Reset(reset)
        } else if self.fin_pending {
            Flush::Finish
        } else if let Some(request_id) = delivery.fetch_request(id) {
            // MOQT §3.4.1. Only a failed Fill uses a header-only FETCH
            // without FIN. Other FETCH/Fill actions carry their complete body.
            Flush::ResetIncompleteFill(request_id)
        } else {
            Flush::Complete
        }
    }
}

fn stream_error(kind: MoqUnderlayKind, code: StreamResetErrorCode) -> MoqProtoResult<VarInt> {
    let raw = match kind {
        MoqUnderlayKind::RawQuic => code.to_code(),
        MoqUnderlayKind::WebTransport => {
            let app = u32::try_from(code.to_code()).map_err(|_| {
                MoqProtoError::Protocol("WebTransport stream error exceeds 32 bits")
            })?;
            wt_stream_error_to_h3(app)
        }
    };
    VarInt::from_u64(raw).map_err(|_| MoqProtoError::Protocol("stream error exceeds QUIC varint"))
}

impl QuicMoqConnectionDriver {
    pub(super) fn fail_write(&mut self, now: Instant, error: MoqProtoError) {
        if self.close_reason.is_none() {
            self.failure = Some(error);
            self.close(
                now,
                SessionErrorCode::InternalError.to_code(),
                "could not prepare MoQ stream",
            );
        }
    }

    pub(super) fn open_h3_control(&mut self, now: Instant, id: StreamId, bytes: Bytes) {
        let _ = self.conn.send_stream(id).set_priority(i32::MAX);
        if let Some(ul) = &mut self.underlay {
            ul.register_local_h3_control(id);
        }
        self.enqueue_stream_write(now, id, bytes, false);
    }

    /// Encode the mandatory WT header before consuming stream credit. The
    /// only successful path without a prefix is an established raw connection.
    fn open_app_stream(
        &mut self,
        now: Instant,
        dir: Dir,
        header_len: usize,
    ) -> Option<(StreamId, Option<Bytes>)> {
        let prefix = self
            .underlay
            .as_ref()
            .ok_or(MoqProtoError::Protocol("stream before MoQ transport setup"))
            .and_then(|ul| {
                ul.encode_local_stream_open_prefix(dir)
                    .map_err(MoqProtoError::Format)
            });
        let prefix = match prefix {
            Ok(value) => value,
            Err(error) => {
                self.fail_write(now, error);
                return None;
            }
        };
        let id = self.conn.streams().open(dir)?;
        if let Some(ul) = &mut self.underlay {
            ul.register_local_app_stream(id);
        }
        let wt_len = prefix.as_ref().map_or(0, Bytes::len);
        if self.conn.peer_supports_reset_stream_at() && (wt_len != 0 || header_len != 0) {
            self.reliable
                .prefixes
                .insert(id, Prefix::new(wt_len, header_len));
        }
        Some((id, prefix))
    }

    fn enqueue_opening_write(
        &mut self,
        now: Instant,
        id: StreamId,
        prefix: Option<Bytes>,
        bytes: Bytes,
        fin: bool,
    ) {
        let bytes = if !fin
            && self.delivery.fetch_request(id).is_some()
            && !self.conn.peer_supports_reset_stream_at()
        {
            // Only a failed Fill has a header-only FETCH without a FIN. ACK
            // both headers as a unit, even if the first packet is lost.
            self.reliable
                .retain_fill_header(id, prefix.as_deref(), &bytes)
        } else {
            if let Some(prefix) = prefix {
                // Never copy a media payload just to prepend the WT header.
                self.send_buffers.entry(id).or_default().push(prefix, false);
            }
            bytes
        };
        self.enqueue_stream_write(now, id, bytes, fin);
    }

    pub(super) fn try_open_queued_bi_streams(&mut self, now: Instant) {
        if self.close_reason.is_some() {
            return;
        }
        if let Some(wt_req) = self.pending_client_wt_connect_bi.take() {
            if let Some(id) = self.conn.streams().open(Dir::Bi) {
                let _ = self.conn.send_stream(id).set_priority(i32::MAX);
                if let Some(ul) = &mut self.underlay {
                    ul.register_client_wt_connect_stream(id);
                }
                self.enqueue_stream_write(now, id, wt_req, false);
            } else {
                self.pending_client_wt_connect_bi = Some(wt_req);
                return;
            }
        }
        while self.close_reason.is_none() && !self.pending_bi_opens.is_empty() {
            let Some((id, prefix)) = self.open_app_stream(now, Dir::Bi, 0) else {
                break;
            };
            let item = self.pending_bi_opens.pop_front().unwrap();
            if let Some(moqt) = &mut self.moqt {
                moqt.register_opened_bi_stream(item.request_id, id);
            }
            self.enqueue_opening_write(now, id, prefix, item.initial_bytes, false);
        }
    }

    pub(super) fn try_open_queued_uni_streams(&mut self, now: Instant) {
        if self.close_reason.is_some() {
            return;
        }
        if let Some(h3_ctrl) = self.pending_h3_ctrl_uni.take() {
            if let Some(id) = self.conn.streams().open(Dir::Uni) {
                self.open_h3_control(now, id, h3_ctrl);
            } else {
                self.pending_h3_ctrl_uni = Some(h3_ctrl);
                return;
            }
        }
        while self.close_reason.is_none() && !self.pending_uni_opens.is_empty() {
            let selected = next_uni_open(&self.pending_uni_opens);
            let header_len = if self.conn.peer_supports_reset_stream_at() {
                match self.pending_uni_opens[selected].header_len() {
                    Ok(n) => n,
                    Err(error) => {
                        self.fail_write(now, error);
                        return;
                    }
                }
            } else {
                0
            };
            let Some((id, prefix)) = self.open_app_stream(now, Dir::Uni, header_len) else {
                break;
            };
            let item = self.pending_uni_opens.remove(selected).unwrap();
            let (priority, adjusted) = self.delivery.open(id, &item.context);
            for (stream, value) in adjusted.into_iter().chain([(id, priority)]) {
                let _ = self.conn.send_stream(stream).set_priority(value);
            }
            if let Some(moqt) = &mut self.moqt {
                moqt.note_outbound_stream(&item.context, id);
                moqt.register_opened_uni_stream(&item.context, id);
                if let Some(prefix) = &prefix {
                    match item.context {
                        OutboundUniContext::Fetch { request_id, .. } => {
                            moqt.set_fetch_prefix(request_id, prefix.len())
                        }
                        OutboundUniContext::Subgroup { .. } => {
                            moqt.set_subgroup_prefix(id, prefix.len())
                        }
                        OutboundUniContext::Control => {}
                    }
                }
            }
            self.enqueue_opening_write(now, id, prefix, item.initial_bytes, item.fin);
        }
    }

    pub(super) fn abandon_pending(&mut self, matches: impl Fn(&OutboundUniContext) -> bool) {
        self.pending_uni_opens.retain(|item| {
            if !matches(&item.context) {
                return true;
            }
            if let Some(moqt) = &mut self.moqt {
                moqt.abandon_pending_stream(&item.context);
            }
            false
        });
    }

    pub(super) fn cancel_fetch(&mut self, now: Instant, request_id: RequestId) {
        self.abandon_pending(|ctx| {
            matches!(ctx,
                OutboundUniContext::Fetch { request_id: pending, .. } if *pending == request_id
            )
        });
        // A completed local FIN is still cancellable until it is acknowledged.
        for id in self.delivery.fetch_streams(request_id) {
            self.reset_outbound(now, id, StreamResetErrorCode::Cancelled);
        }
    }

    /// Unlike a cancelled request, an accepted FETCH must still identify
    /// its errored stream, including a Fill counted by PUBLISH_DONE.
    pub(super) fn fail_fetch(&mut self, now: Instant, request_id: RequestId) {
        if self
            .moqt
            .as_ref()
            .and_then(|m| m.fetch_reset_code(request_id))
            .is_none()
        {
            // A cancellation in the same batch supersedes the failed reply.
            return;
        }
        if let Some(pending) = self.pending_uni_opens.iter_mut().find(|item| {
            matches!(item.context, OutboundUniContext::Fetch { request_id: id, .. } if id == request_id)
        }) {
            let len = match pending.header_len() {
                Ok(len) => len,
                Err(error) => return self.fail_write(now, error),
            };
            pending.initial_bytes = Bytes::copy_from_slice(&pending.initial_bytes[..len]);
            pending.fin = false;
            return;
        }
        for id in self.delivery.fetch_streams(request_id) {
            let remaining = self.reliable.prefixes.get(&id).map_or(0, Prefix::remaining);
            if remaining == 0 {
                self.finish_failed_fill(now, id, request_id);
            } else if self
                .send_buffers
                .get_mut(&id)
                .is_some_and(|buf| buf.retain_prefix(remaining))
            {
                // Keep the request live until Quinn accepts the last header
                // byte. Flush then follows the ordinary header-only path.
                self.flush_stream(now, id);
            } else {
                self.fail_write(
                    now,
                    MoqProtoError::Protocol("missing reliable fetch prefix"),
                );
            }
        }
    }

    pub(super) fn checked_stream_error(
        &mut self,
        now: Instant,
        code: StreamResetErrorCode,
    ) -> Option<VarInt> {
        let result = self
            .underlay_kind()
            .ok_or(MoqProtoError::Protocol("reset before MoQ transport setup"))
            .and_then(|kind| stream_error(kind, code));
        match result {
            Ok(raw) => Some(raw),
            Err(error) => {
                self.fail_write(now, error);
                None
            }
        }
    }

    pub(super) fn decode_stream_error(&self, code: VarInt) -> StreamResetErrorCode {
        let raw = code.into_inner();
        if self.underlay_kind() == Some(MoqUnderlayKind::WebTransport) {
            // A protocol-level HTTP/3 reset has no MOQT application code.
            h3_stream_error_to_wt(raw).map_or(StreamResetErrorCode::SessionClosed, |n| {
                StreamResetErrorCode::from_code(u64::from(n))
            })
        } else {
            StreamResetErrorCode::from_code(raw)
        }
    }

    pub(super) fn reset_outbound(
        &mut self,
        now: Instant,
        id: StreamId,
        code: StreamResetErrorCode,
    ) {
        if self.reset_in_progress(id) {
            return;
        }
        let Some(code) = self.checked_stream_error(now, code) else {
            return;
        };
        let retired = self.delivery.abort(id, None);
        self.reset_when_ready(
            now,
            id,
            DeferredReset {
                code,
                end_stream: retired.end_stream,
            },
        );
    }

    pub(super) fn stop_outbound(&mut self, now: Instant, id: StreamId, raw: Option<VarInt>) {
        if self.wt_stopped(now, id, raw) {
            return;
        }
        if self.release_underlay_stream(now, id) {
            self.send_buffers.remove(&id);
            return;
        }
        let code = raw.map_or(StreamResetErrorCode::SessionClosed, |n| {
            self.decode_stream_error(n)
        });
        // Detach progress counters before Quinn or the send queue release
        // unsent bytes. Such releases cannot count as peer delivery.
        let retired = self.delivery.abort(id, Some(code));
        self.reliable.fills_awaiting_header_ack.remove(&id);
        let deferred = self.send_buffers.remove(&id).and_then(|buf| buf.reset);
        if let Some(raw) = raw {
            // Echo the peer's wire code, including non-application H3 errors.
            self.submit_reset(now, id, raw);
        } else {
            self.reliable.prefixes.remove(&id);
            if let Some(ul) = &mut self.underlay {
                ul.release_send(id);
            }
        }
        if id.dir() == Dir::Bi
            && let Some(code) = raw.or_else(|| self.checked_stream_error(now, code))
        {
            let _ = self.conn.recv_stream(id).stop(code);
        }
        if let Some(moqt) = &mut self.moqt {
            if retired.end_stream || deferred.is_some_and(|r| r.end_stream) {
                moqt.end_outbound_stream(id);
            }
            if let Some(request_id) = retired.fetch {
                moqt.notify_fetch_stopped(request_id);
            }
            moqt.notify_stream_stopped(id);
        }
    }

    pub(super) fn enqueue_stream_write(
        &mut self,
        now: Instant,
        id: StreamId,
        bytes: Bytes,
        fin: bool,
    ) {
        self.send_buffers.entry(id).or_default().push(bytes, fin);
        self.flush_stream(now, id);
    }

    pub(super) fn expire_subgroup_acks(&mut self, now: Instant) {
        for id in self.delivery.subgroups.expired(now) {
            self.reset_outbound(now, id, StreamResetErrorCode::DeliveryTimeout);
        }
    }

    pub(super) fn flush_stream(&mut self, now: Instant, id: StreamId) {
        // A Writable edge can race an expired or cancelled subgroup. Defer
        // to the engine's RESET action; allow the mandatory reset prefix
        // itself through after delivery state has been retired.
        let subgroup = self.delivery.subgroups.contains(id);
        if subgroup
            && self
                .moqt
                .as_mut()
                .is_some_and(|m| !m.writable_subgroup(id, now))
        {
            return;
        }
        let Some(buf) = self.send_buffers.get_mut(&id) else {
            return;
        };
        let fetch = self.delivery.fetch_request(id);
        // A writable edge may beat the queued fail/cancel action. Only
        // a normal data send has FIN pending. A reset still needs its prefix.
        if buf.fin_pending
            && let Some(request) = fetch
            && self
                .moqt
                .as_ref()
                .is_some_and(|m| !m.writable_fetch(request, now))
        {
            return;
        }
        let mut send = self.conn.send_stream(id);
        let mut prefix = self.reliable.prefixes.get_mut(&id);
        match buf.flush(id, &mut self.delivery, |chunk| {
            send.write_chunks(std::slice::from_mut(chunk))
                .map(|written| {
                    if let Some(prefix) = prefix.as_deref_mut() {
                        prefix.advance(written.bytes);
                    }
                    if let Some(engine) = &mut self.moqt {
                        if subgroup {
                            engine.accepted_subgroup_bytes(id, written.bytes);
                        } else if let Some(request) = fetch {
                            engine.accepted_fetch_bytes(request, written.bytes);
                        }
                    }
                    written.bytes
                })
        }) {
            Flush::Blocked => {}
            Flush::Stopped(code) => self.stop_outbound(now, id, code),
            Flush::WriteZero => {
                self.fail_write(now, MoqProtoError::Protocol("QUIC write made no progress"))
            }
            Flush::Finish => match send.finish() {
                Ok(()) => {
                    self.delivery.fin_sent(id);
                    self.send_buffers.remove(&id);
                    if id.dir() == Dir::Uni
                        && let Some(moqt) = &mut self.moqt
                    {
                        if let Some(request) = fetch {
                            moqt.accepted_fetch_fin(request);
                        }
                        if let Some(end) = moqt.subgroup_fin_deadline(id) {
                            self.delivery.subgroups.commit_by(id, end);
                        }
                        moqt.notify_uni_stream_flushed(id);
                        moqt.end_outbound_stream(id);
                    }
                }
                Err(FinishError::Stopped(code)) => self.stop_outbound(now, id, Some(code)),
                Err(FinishError::ClosedStream) => self.stop_outbound(now, id, None),
            },
            Flush::Reset(reset) => self.reset_when_ready(now, id, reset),
            Flush::ResetIncompleteFill(request_id) => {
                // The failed Fill owns no live subgroup. Reset it only after
                // the complete WT prefix and FETCH_HEADER reached Quinn.
                if !self.reliable.fills_awaiting_header_ack.contains_key(&id) {
                    self.finish_failed_fill(now, id, request_id);
                }
            }
            Flush::Complete => {
                self.send_buffers.remove(&id);
                if let Some(poll) = self
                    .underlay
                    .as_mut()
                    .and_then(|ul| ul.on_stream_write_complete(id))
                {
                    self.apply_underlay_poll(now, poll);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use moq_formats::transport::data_streams::FetchHeader;
    use moq_quinn_proto::Side;
    use wire_codec::WireEncode;

    fn write_with_credit(
        credit: usize,
        accepted: &mut Vec<u8>,
    ) -> impl FnMut(&mut Bytes) -> Result<usize, WriteError> {
        let mut remaining = credit;
        move |chunk| {
            if remaining == 0 {
                return Err(WriteError::Blocked);
            }
            let count = chunk.len().min(remaining);
            accepted.extend_from_slice(&chunk.split_to(count));
            remaining -= count;
            Ok(count)
        }
    }

    #[test]
    fn incomplete_fill_resets_only_after_the_last_fetch_header_byte() {
        let id = StreamId::new(Side::Server, Dir::Uni, 2);
        let request_id = RequestId(128);
        let context = OutboundUniContext::Fetch {
            request_id,
            priority: Default::default(),
            fill: None,
        };
        let header = FetchHeader { request_id }.encode_to_bytes().unwrap();
        // Raw QUIC and WT on the first CONNECT stream.
        for prefix in [Bytes::new(), Bytes::from_static(&[0x40, 0x54, 0])] {
            let expected = [prefix.as_ref(), header.as_ref()].concat();
            for split in 0..expected.len() {
                let mut writes = DeliveryWrites::default();
                writes.open(id, &context);
                let mut buffer = OutboundStreamBuffer::default();
                buffer.push(prefix.clone(), false);
                buffer.push(header.clone(), false);
                let mut accepted = Vec::new();
                assert_eq!(
                    buffer.flush(id, &mut writes, write_with_credit(split, &mut accepted)),
                    Flush::Blocked,
                );
                assert_eq!(accepted, &expected[..split]);
                assert!(writes.pending());
                assert_eq!(writes.unacknowledged_fins(), 0);
                assert_eq!(
                    buffer.flush(
                        id,
                        &mut writes,
                        write_with_credit(expected.len() - split, &mut accepted)
                    ),
                    Flush::ResetIncompleteFill(request_id),
                );
                assert_eq!(accepted, expected);
                assert!(writes.abort(id, None).end_stream);
                assert!(!writes.pending());
            }
        }
    }

    #[test]
    fn complete_fetch_fin_and_live_streams_never_trigger_fill_reset() {
        use crate::moqt_engine::OutboundSubgroupKey;
        use moq_adapter::egress::MoqStandardTrackKind;
        use moq_formats::primitives::{GroupId, SubgroupId, TrackAlias};

        let fetch = StreamId::new(Side::Server, Dir::Uni, 2);
        let live = StreamId::new(Side::Server, Dir::Uni, 3);
        let mut writes = DeliveryWrites::default();
        writes.open(
            fetch,
            &OutboundUniContext::Fetch {
                request_id: RequestId(8),
                priority: Default::default(),
                fill: None,
            },
        );
        writes.open(
            live,
            &OutboundUniContext::Subgroup {
                key: OutboundSubgroupKey {
                    track_alias: TrackAlias(1),
                    group_id: GroupId(3),
                    subgroup_id: SubgroupId(0),
                },
                source: crate::moqt_engine::SubgroupSource::Media(MoqStandardTrackKind::Video),
                priority: Default::default(),
            },
        );
        for (id, fin, expected) in [(fetch, true, Flush::Finish), (live, false, Flush::Complete)] {
            let mut buffer = OutboundStreamBuffer::default();
            buffer.push(Bytes::from_static(b"payload"), fin);
            let mut accepted = Vec::new();
            assert_eq!(
                buffer.flush(id, &mut writes, write_with_credit(3, &mut accepted)),
                Flush::Blocked
            );
            assert_eq!(
                buffer.flush(id, &mut writes, write_with_credit(4, &mut accepted)),
                expected
            );
            assert_eq!(accepted, b"payload");
        }
        assert_eq!(writes.subgroups.progress().stream_bytes_written, 7);
        assert!(writes.subgroups.pending());
    }

    #[test]
    fn a_failed_write_cannot_commit_any_completion() {
        let id = StreamId::new(Side::Client, Dir::Bi, 0);
        let mut writes = DeliveryWrites::default();
        let code = VarInt::from_u32(8);
        for (result, expected) in [
            (Ok(0), Flush::WriteZero),
            (Err(WriteError::ClosedStream), Flush::Stopped(None)),
            (Err(WriteError::Stopped(code)), Flush::Stopped(Some(code))),
        ] {
            let mut buffer = OutboundStreamBuffer::default();
            buffer.push(Bytes::from_static(b"response"), false);
            assert_eq!(buffer.flush(id, &mut writes, |_| result.clone()), expected);
        }
    }
}
