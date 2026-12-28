use std::{collections::VecDeque, time::Instant};

use bytes::{Bytes, BytesMut};
use moq_quinn_proto::StreamId;

use crate::errors::{MoqProtoError, MoqProtoResult};
use moq_adapter::egress::{MoqStandardTrackKind, PackagedMoqObject};
use moq_formats::errors::MoqFormatError;
use moq_formats::{
    primitives::{GroupId, Location, ObjectId, RequestId, SubgroupId, TrackAlias},
    transport::{
        data_streams::{
            DATAGRAM_TYPE_PADDING, FetchStreamState, ObjectDatagram, ObjectStatus,
            STREAM_TYPE_FETCH_HEADER, SubgroupHeader, SubgroupIdMode, SubgroupObjectRecord,
            UniStreamHeader,
        },
        error_codes::{SessionErrorCode, StreamResetErrorCode},
        params::GroupOrder,
    },
};
use wire_codec::{ByteReader, ByteWriter, WireEncode, WireEncodeWith};
use yams_diagnostics::{ContextFrame, Diagnostic, ResultExt, frame};

use super::{
    ActiveOutboundSubgroup, InboundTrack, InboundUniEnd, InboundUniState, MoqtSessionEngine,
    MoqtSessionEvent, MoqtTransportAction, ObjectDelivery, ObjectEvent, ObjectMode,
    OutboundSubgroupKey, OutboundUniContext, StreamPriority, SubgroupSource,
    subscriptions::LiveObject,
};

fn object_failure(
    operation: &'static str,
    alias: TrackAlias,
    obj: &PackagedMoqObject,
    error: &MoqFormatError,
) -> ContextFrame {
    let reason = error.diagnostic_or("moq.object_encoding");
    frame!(
        operation,
        alias = alias.0,
        group_id = obj.group_id.0,
        object_id = obj.object_id.0,
        payload_bytes = obj.payload.len()
    )
    .with_reason(reason)
}

pub(super) fn alias_can_wait(
    role: crate::underlay_engine::MoqEndpointRole,
    inbound_alias_to_track: &std::collections::HashMap<TrackAlias, InboundTrack>,
    local: &super::local_requests::LocalRequests,
    alias: TrackAlias,
    local_request_end: RequestId,
) -> bool {
    if let Some(binding) = inbound_alias_to_track.get(&alias) {
        !binding.active()
            && local.has_pending_subscribe_for_track_before(&binding.track, local_request_end)
    } else {
        role != crate::underlay_engine::MoqEndpointRole::Client
            || local.has_pending_subscribe_before(local_request_end)
    }
}

// The first bytes of a stream predate every local ID at or above this
// cutoff. A peer-initiated PUBLISH has its own independent ID sequence.
pub(super) fn predates_request(id: RequestId, local_request_end: RequestId) -> bool {
    id.is_client_initiated() == local_request_end.is_client_initiated() && id >= local_request_end
}

enum Delivery {
    Reading,
    WaitingForBinding,
    WaitingForGroup(TrackAlias),
    Discard,
}

// A known alias normally needs at most one pending header. An unknown alias
// can hold several complete records when SUBSCRIBE_OK loses the race. Record
// times only for deferred delivery and coalesce objects from the same read.
#[derive(Debug, Default)]
pub(super) struct SubgroupTimes {
    scanned: usize,
    announced: bool,
    headers: VecDeque<HeaderRun>,
}

#[derive(Debug)]
struct HeaderRun {
    first: Instant,
    header: Instant,
    remaining: usize,
}

impl InboundUniState {
    fn note_subgroup_times(&mut self, has_properties: bool, now: Instant) {
        let times = &mut self.subgroup_times;
        while times.scanned < self.buf.len() {
            let first = *self.record_start.get_or_insert(now);
            // The peek knows the full wire size as soon as the header is
            // complete. Leave validation and errors to the ordered decoder
            // after alias resolution, preserving any successful prefix.
            let Ok(Some(len)) = SubgroupObjectRecord::peek_frame_len_with(
                has_properties,
                &self.buf[times.scanned..],
            ) else {
                break;
            };
            self.record_start = None;
            times.scanned += len;
            if let Some(run) = times.headers.back_mut()
                && run.first == first
                && run.header == now
            {
                run.remaining += len;
            } else {
                times.headers.push_back(HeaderRun {
                    first,
                    header: now,
                    remaining: len,
                });
            }
        }
    }

    fn take_subgroup_times(&mut self, len: usize, now: Instant) -> (Instant, Instant) {
        let times = &mut self.subgroup_times;
        times.announced = false;
        let Some(run) = times.headers.front_mut() else {
            return (self.record_start.take().unwrap_or(now), now);
        };
        let result = (run.first, run.header);
        run.remaining -= len;
        times.scanned -= len;
        if run.remaining == 0 {
            times.headers.pop_front();
        }
        result
    }
}

impl MoqtSessionEngine {
    pub(crate) fn pending_subgroup_bytes(&self) -> impl Iterator<Item = usize> + '_ {
        self.outbound_subgroups
            .values()
            .filter(|sub| sub.stream_id.is_none() && !sub.pending_buf.is_empty())
            .map(|sub| sub.pending_buf.len())
    }

    /// Deliver the peer's QUIC RESET_STREAM with its decoded MOQT error code.
    pub fn handle_stream_reset(&mut self, id: StreamId, code: StreamResetErrorCode) {
        if self.closed {
            return;
        }
        self.control.discard_deferred(id);
        if self.control.is_control(id) {
            self.fail_session(
                SessionErrorCode::ClosedControlStream,
                "MOQT control stream reset",
            );
        } else if id.dir() == moq_quinn_proto::Dir::Bi {
            self.cancel_peer_stream(id);
            self.reset_local_stream(id);
        } else {
            if self.ignored_inbound_uni.remove(&id) {
                return;
            }
            // A terminal stream may still be awaiting an alias or Fill order.
            // A later RESET cannot replace its first FIN or RESET.
            if self
                .inbound_uni
                .get(&id)
                .is_some_and(|state| state.end.is_some())
            {
                return;
            }
            let removed = self.inbound_uni.remove(&id);
            let header = removed.as_ref().and_then(|state| state.header);
            if let Some(UniStreamHeader::Fetch(header)) = header {
                let request_id = header.request_id;
                if let Some(fetch) = self.inbound_fetches.get(&request_id)
                    && fetch.stream_id == Some(id)
                {
                    let mut state = removed.expect("bound FETCH header");
                    if fetch.state.is_none() && !state.buf.is_empty() {
                        // Keep complete records preceding the RESET. Only the
                        // pending response can tell us how to decode them.
                        state.end = Some(InboundUniEnd {
                            received_at: self.now,
                            reset: Some(code),
                        });
                        self.inbound_uni.insert(id, state);
                    } else if fetch.subscription.is_some() {
                        self.finish_inbound_fetch(request_id, id, Some(code));
                    } else if code == StreamResetErrorCode::MalformedTrack {
                        // §12.1 applies to every request for this name from
                        // the same publisher, even before FETCH receives OK.
                        let track = fetch.track.clone();
                        self.cancel_malformed_track(&track);
                    } else {
                        self.reject_reset_request(request_id);
                    }
                }
                return;
            }
            if header.is_none()
                && removed.as_ref().is_some_and(|state| {
                    ByteReader::from_slice(&state.buf).try_read_vi64()
                        == Some(STREAM_TYPE_FETCH_HEADER)
                })
            {
                // The RESET arrived before there was a complete Request ID.
                // It cannot identify a subscription or a particular fetch.
                return;
            }
            let report_unknown = self.role == crate::underlay_engine::MoqEndpointRole::Client;
            if let (Some(UniStreamHeader::Subgroup(header)), Some(mut state)) = (header, removed) {
                let end = InboundUniEnd {
                    received_at: self.now,
                    reset: Some(code),
                };
                if state.recipients.unresolved() {
                    if self.alias_can_wait(header.track_alias, state.local_request_end) {
                        // The prefix and its timestamps have already been charged
                        // against the unresolved-alias budget.
                        state.end = Some(end);
                        self.inbound_uni.insert(id, state);
                    }
                    return;
                }
                // Keep the first terminal signal on the same parser as the
                // prefix. A waiting RESET must not overtake an older group.
                state.end = Some(end);
                self.inbound_uni.insert(id, state);
                self.handle_object_stream(id, &[], false, self.local.next, self.now);
            } else if report_unknown {
                self.pending_events
                    .push(MoqtSessionEvent::InboundDataReset {
                        subgroup: None,
                        code,
                    });
            }
        }
    }

    pub(crate) fn notify_stream_stopped(&mut self, id: StreamId) {
        self.control.discard_deferred(id);
        if self.control.is_control(id) {
            self.fail_session(
                SessionErrorCode::ClosedControlStream,
                "MOQT control stream stopped",
            );
            return;
        }
        if id.dir() == moq_quinn_proto::Dir::Bi {
            self.cancel_peer_stream(id);
            self.reset_local_stream(id);
            return;
        }
        let Some(key) = self.uni_stream_to_subgroup.get(&id).copied() else {
            return;
        };
        // Release all payloads immediately. A peer that stopped a subgroup
        // must never see another stream for later objects in the same group.
        let unfinished = self
            .outbound_subgroups
            .get(&key)
            .is_some_and(|sub| !sub.finished);
        self.remove_outbound_subgroup(&key);
        self.pending_actions.retain(|action| {
            !matches!(action,
                MoqtTransportAction::WriteStream {stream_id, ..} if *stream_id == id
            )
        });
        if unfinished {
            self.suppress_subgroup(key);
        }
    }

    pub(super) fn suppress_subgroup(&mut self, key: OutboundSubgroupKey) {
        if self.stopped_subgroups.len() >= super::MAX_PENDING_STREAMS {
            self.fail_session(
                SessionErrorCode::InternalError,
                "too many stopped subgroups",
            );
            return;
        }
        self.stopped_subgroups.insert(key);
    }

    /// Bind a newly allocated QUIC unidirectional stream requested via `OpenUniDataStream`.
    pub fn register_opened_uni_stream(
        &mut self,
        context: &OutboundUniContext,
        stream_id: StreamId,
    ) {
        match context {
            OutboundUniContext::Control => self.register_opened_control_stream(stream_id),
            OutboundUniContext::Subgroup { key, source, .. } => {
                let Some(sub) = self.outbound_subgroups.get_mut(key).filter(|sub| {
                    sub.source == *source && sub.stream_id.is_none_or(|id| id == stream_id)
                }) else {
                    // An open handed to the driver can race cancellation.
                    self.pending_actions.push(MoqtTransportAction::ResetStream {
                        stream_id,
                        code: StreamResetErrorCode::Cancelled,
                    });
                    return;
                };
                sub.stream_id = Some(stream_id);
                self.uni_stream_to_subgroup.insert(stream_id, *key);
                if !sub.pending_buf.is_empty() || sub.pending_fin {
                    self.pending_actions.push(MoqtTransportAction::WriteStream {
                        stream_id,
                        bytes: sub.pending_buf.split().freeze(),
                        fin: std::mem::take(&mut sub.pending_fin),
                    });
                }
            }
            // The driver tracks FETCH opens and their accepted FIN separately.
            OutboundUniContext::Fetch { .. } => {}
        }
    }

    /// The first byte fixes the request cutoff, even if SETUP, the rest of
    /// the header and the alias registration all arrive in different turns.
    pub(super) fn handle_object_stream(
        &mut self,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
        first_request_end: RequestId,
        received_at: Instant,
    ) {
        let terminal = fin
            || self
                .inbound_uni
                .get(&stream_id)
                .is_some_and(|s| s.end.is_some());
        self.parse_object_stream(stream_id, data, fin, first_request_end, received_at);
        if terminal && !self.closed && !self.inbound_uni.contains_key(&stream_id) {
            self.release_groups(super::group_order::Release::Progress);
        }
    }

    pub(super) fn parse_object_stream(
        &mut self,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
        first_request_end: RequestId,
        received_at: Instant,
    ) {
        if self.ignored_inbound_uni.contains(&stream_id) {
            if fin {
                self.ignored_inbound_uni.remove(&stream_id);
            }
            return;
        }
        let mut state = match self.inbound_uni.remove(&stream_id) {
            Some(state) => state,
            None if self.inbound_uni.len() >= super::MAX_PENDING_STREAMS => {
                self.fail_session(
                    SessionErrorCode::ProtocolViolation,
                    "too many concurrent inbound unidirectional streams",
                );
                return;
            }
            None => InboundUniState {
                read_order: Default::default(),
                local_request_end: first_request_end,
                buf: BytesMut::new(),
                header: None,
                record_start: None,
                subgroup_times: Default::default(),
                previous_object: None,
                resolved_subgroup: None,
                subgroup_ended: false,
                recipients: Default::default(),
                end: None,
            },
        };
        if state.end.is_none() {
            if fin {
                state.end = Some(InboundUniEnd {
                    received_at,
                    reset: None,
                });
            }
            state.buf.extend_from_slice(data);
        }
        if state.header.is_none() {
            match UniStreamHeader::try_decode(&mut state.buf) {
                Ok(header) => state.header = header,
                Err(error) => return self.fail_decode(error, "moq.uni_stream"),
            }
        }
        let Some(header) = state.header else {
            if state.end.is_some() {
                self.fail_session(
                    SessionErrorCode::InvalidStreamHeader,
                    "truncated data stream header",
                );
            } else {
                self.inbound_uni.insert(stream_id, state);
            }
            return;
        };

        // Publish each completed object immediately. A malformed or truncated
        // tail must preserve the committed prefix and never signal completion.
        let delivery = match header {
            UniStreamHeader::Subgroup(header) => {
                self.receive_subgroup(stream_id, header, &mut state, received_at)
            }
            UniStreamHeader::Fetch(header) => {
                self.receive_fetch(stream_id, header.request_id, &mut state, received_at)
            }
        };
        match delivery {
            Err(error) if error.is_malformed_track() => {
                let track = match header {
                    UniStreamHeader::Subgroup(header) => self
                        .inbound_alias_to_track
                        .get(&header.track_alias)
                        .map(|binding| &binding.track),
                    UniStreamHeader::Fetch(header) => self
                        .inbound_fetches
                        .get(&header.request_id)
                        .map(|fetch| &fetch.track),
                };
                if let Some(track) = track.cloned() {
                    self.cancel_malformed_track(&track);
                }
                self.evict_inbound_uni_stream(stream_id, state.end.is_some());
            }
            Err(error) => self.fail_decode(error, "moq.uni_stream"),
            Ok(Delivery::Discard) => self.evict_inbound_uni_stream(stream_id, state.end.is_some()),
            Ok(Delivery::WaitingForGroup(alias)) => {
                self.inbound_uni.insert(stream_id, state);
                self.check_group_budget(alias);
            }
            Ok(Delivery::WaitingForBinding) => {
                self.inbound_uni.insert(stream_id, state);
                let (streams, bytes) = self.unresolved_inbound_uni_usage();
                if streams > super::MAX_UNRESOLVED_ALIAS_STREAMS
                    || bytes > super::MAX_UNRESOLVED_ALIAS_TOTAL_BYTES
                {
                    self.fail_decode(
                        MoqFormatError::ProtocolViolation(
                            "unresolved object stream buffer limit exceeded".into(),
                        ),
                        "moq.uni_stream",
                    );
                }
            }
            Ok(Delivery::Reading) => {
                let Some(end) = state.end else {
                    self.inbound_uni.insert(stream_id, state);
                    return;
                };
                // RESET only commits complete records. FIN also asserts that
                // the stream ended on a record boundary.
                if end.reset.is_none() && !state.buf.is_empty() {
                    return self.fail_decode(MoqFormatError::TruncatedObject, "moq.uni_stream");
                }
                match header {
                    UniStreamHeader::Subgroup(header) => {
                        self.finish_inbound_subgroup(stream_id, header, state, end);
                    }
                    UniStreamHeader::Fetch(header) => {
                        self.finish_inbound_fetch(header.request_id, stream_id, end.reset);
                    }
                }
            }
        }
    }

    fn finish_inbound_subgroup(
        &mut self,
        stream_id: StreamId,
        header: SubgroupHeader,
        state: InboundUniState,
        end: InboundUniEnd,
    ) {
        let requests = state
            .recipients
            .affected()
            .iter()
            .copied()
            .filter(|id| self.subscriptions.contains_key(id));
        match self.cfg.object_mode {
            ObjectMode::Opaque => {
                if let (Some(subgroup), Some(last)) =
                    (state.resolved_subgroup, state.previous_object)
                {
                    self.pending_events.extend(requests.map(|request_id| {
                        MoqtSessionEvent::Object {
                            request_id,
                            event: ObjectEvent::SubgroupEnded {
                                stream_id,
                                received_at: end.received_at,
                                group: header.group_id,
                                subgroup,
                                last,
                                end_of_group_on_fin: header.end_of_group_on_fin,
                                reset: end.reset,
                            },
                        }
                    }));
                }
            }
            ObjectMode::Media => {
                if let Some(code) = end.reset
                    && let Some(binding) = self.inbound_alias_to_track.get(&header.track_alias)
                {
                    self.pending_events.extend(requests.map(|request_id| {
                        MoqtSessionEvent::InboundDataReset {
                            subgroup: Some((
                                binding.track.clone(),
                                header.track_alias,
                                header.group_id,
                                request_id,
                            )),
                            code,
                        }
                    }));
                }
            }
        }
        // A header without a complete object still counts toward PUBLISH_DONE.
        self.end_inbound_subgroup(stream_id, state.recipients);
    }

    fn receive_subgroup(
        &mut self,
        stream_id: StreamId,
        header: SubgroupHeader,
        state: &mut InboundUniState,
        read_at: Instant,
    ) -> Result<Delivery, MoqFormatError> {
        if state.recipients.unresolved() {
            if !self
                .inbound_alias_to_track
                .get(&header.track_alias)
                .is_some_and(InboundTrack::active)
            {
                if !self.alias_can_wait(header.track_alias, state.local_request_end) {
                    return Ok(Delivery::Discard);
                }
                if state.buf.len() > super::MAX_UNRESOLVED_ALIAS_STREAM_BYTES {
                    return Err(MoqFormatError::ProtocolViolation(
                        "unresolved track alias buffer full".into(),
                    ));
                }
                if self.cfg.object_mode == ObjectMode::Opaque {
                    state.note_subgroup_times(header.has_properties, read_at);
                }
                return Ok(Delivery::WaitingForBinding);
            }
            state.recipients = self.begin_inbound_subgroup(
                stream_id,
                header.track_alias,
                header.group_id,
                state.local_request_end,
            );
            if state.recipients.unresolved() {
                return Ok(Delivery::Discard);
            }
        }
        if self.hold_newer_group(state) {
            return Ok(Delivery::WaitingForGroup(header.track_alias));
        }
        while !state.buf.is_empty() {
            if state.subgroup_ended {
                return Err(MoqFormatError::MalformedObject(
                    "object follows End of Group or End of Track",
                ));
            }
            let before = state.buf.len();
            let record = match self.cfg.object_mode {
                ObjectMode::Media => SubgroupObjectRecord::try_decode_with_raw_properties(
                    header.has_properties,
                    &mut state.buf,
                ),
                ObjectMode::Opaque => {
                    SubgroupObjectRecord::try_decode_opaque(header.has_properties, &mut state.buf)
                }
            }?;
            let Some((record, raw_properties)) = record else {
                if self.cfg.object_mode == ObjectMode::Opaque {
                    state.note_subgroup_times(header.has_properties, read_at);
                    if !state.subgroup_times.announced
                        && !state.subgroup_times.headers.is_empty()
                        && let Some(object) = SubgroupObjectRecord::pending_object_id(
                            header.has_properties,
                            &state.buf,
                            state.previous_object,
                        )?
                    {
                        state.subgroup_times.announced = true;
                        self.note_live_start(
                            &state.recipients,
                            Location {
                                group: header.group_id,
                                object,
                            },
                        );
                    }
                }
                break;
            };
            let first_object = state.previous_object.is_none() && header.first_object;
            let object_id = record.object_id(state.previous_object)?;
            if self.cfg.object_mode == ObjectMode::Opaque {
                moq_formats::transport::data_streams::validate_opaque_properties(
                    &raw_properties,
                    Location {
                        group: header.group_id,
                        object: object_id,
                    },
                )?;
            }
            let (received_at, header_received_at) =
                state.take_subgroup_times(before - state.buf.len(), read_at);
            state.previous_object = Some(object_id);
            state.subgroup_ended = record.status != ObjectStatus::Normal;
            let subgroup_id = *state
                .resolved_subgroup
                .get_or_insert_with(|| header.resolved_subgroup_id(Some(object_id)));
            self.deliver_live_object(
                LiveObject {
                    alias: header.track_alias,
                    location: Location {
                        group: header.group_id,
                        object: object_id,
                    },
                    delivery: ObjectDelivery::Subgroup {
                        id: subgroup_id,
                        first_object,
                        end_of_group_on_fin: header.end_of_group_on_fin,
                    },
                    priority: header.publisher_priority,
                    received_at,
                    header_received_at,
                    status: record.status,
                    properties: record.properties,
                    raw_properties,
                    payload: record.payload,
                },
                Some((stream_id, &mut state.recipients)),
            );
        }
        Ok(Delivery::Reading)
    }

    pub(super) fn resolve_inbound_fill_order(&mut self, id: RequestId, order: GroupOrder) {
        if let Some(fetch) = self.inbound_fetches.get_mut(&id)
            && fetch.state.is_none()
        {
            fetch.state = Some(FetchStreamState::new(order));
            if let Some(stream_id) = fetch.stream_id {
                self.handle_uni_stream_data(stream_id, &[], false);
            }
        }
    }

    fn finish_inbound_fetch(
        &mut self,
        request_id: RequestId,
        stream_id: StreamId,
        reset: Option<StreamResetErrorCode>,
    ) {
        let Some(fetch) = self.inbound_fetches.remove(&request_id) else {
            return;
        };
        let event = match (fetch.subscription, reset) {
            (Some(subscription), Some(_)) => MoqtSessionEvent::FillAborted {
                request_id,
                subscription,
            },
            _ => MoqtSessionEvent::FetchStreamFinished { request_id },
        };
        self.pending_events.push(event);
        if let Some(subscription) = fetch.subscription {
            self.end_inbound_stream(subscription, stream_id);
        }
    }

    fn receive_fetch(
        &mut self,
        stream_id: StreamId,
        request_id: RequestId,
        state: &mut InboundUniState,
        read_at: Instant,
    ) -> Result<Delivery, MoqFormatError> {
        let Some(mut fetch) = self.inbound_fetches.get_mut(&request_id) else {
            // This includes cancelled requests whose last fragments were in flight.
            return Ok(Delivery::Discard);
        };
        if predates_request(request_id, state.local_request_end) {
            return Ok(Delivery::Discard);
        }
        // A FETCH has exactly one stream (§3.2.1). Never mix the delta
        // history of an active stream with a second FETCH_HEADER.
        match fetch.stream_id {
            Some(id) if id != stream_id => {
                return Err(MoqFormatError::InvalidStreamHeader(
                    STREAM_TYPE_FETCH_HEADER,
                ));
            }
            Some(_) => {}
            None => {
                fetch.stream_id = Some(stream_id);
                if let Some(subscription) = fetch.subscription {
                    self.note_inbound_stream(subscription, stream_id);
                    let Some(registered) = self.inbound_fetches.get_mut(&request_id) else {
                        return Ok(Delivery::Discard);
                    };
                    fetch = registered;
                }
            }
        }
        let Some(decoder) = &mut fetch.state else {
            // A complete FETCH_HEADER with no records has no group deltas.
            // Its FIN, like a failed Fill's RESET, can precede SUBSCRIBE_OK.
            if state.end.is_some() && state.buf.is_empty() {
                return Ok(Delivery::Reading);
            }
            if state.buf.len() > super::MAX_UNRESOLVED_ALIAS_STREAM_BYTES {
                return Err(MoqFormatError::ProtocolViolation(
                    "unresolved Fill buffer full".into(),
                ));
            }
            if self.cfg.object_mode == ObjectMode::Opaque && !state.buf.is_empty() {
                let end = state.buf.len();
                match fetch.deferred_reads.last_mut() {
                    Some((previous, _)) if *previous == end => {}
                    Some((previous, at)) if *at == read_at => *previous = end,
                    _ => fetch.deferred_reads.push((end, read_at)),
                }
            }
            return Ok(Delivery::WaitingForBinding);
        };
        // Delta records cannot even be skipped safely in the wrong order.
        // Use their actual offsets once decoded, keeping the first-byte time
        // of a partial final record across subsequent reads.
        let mut reads = std::mem::take(&mut fetch.deferred_reads)
            .into_iter()
            .peekable();
        let initial = state.buf.len();
        while !state.buf.is_empty() {
            let consumed = initial - state.buf.len();
            while reads.peek().is_some_and(|&(end, _)| end <= consumed) {
                reads.next();
            }
            let first = reads.peek().map_or(read_at, |&(_, at)| at);
            let received_at = *state.record_start.get_or_insert(first);
            let record = match self.cfg.object_mode {
                ObjectMode::Media => decoder.try_decode_with_raw_properties(&mut state.buf),
                ObjectMode::Opaque => decoder.try_decode_opaque(&mut state.buf),
            }?;
            let Some((record, raw_properties)) = record else {
                break;
            };
            state.record_start = None;
            let event = match self.cfg.object_mode {
                ObjectMode::Opaque => MoqtSessionEvent::Object {
                    request_id,
                    event: ObjectEvent::Fetched {
                        record,
                        raw_properties,
                        received_at,
                    },
                },
                ObjectMode::Media => MoqtSessionEvent::InboundFetchObject {
                    request_id,
                    track: fetch.track.clone(),
                    record,
                    raw_properties,
                },
            };
            self.pending_events.push(event);
        }
        Ok(Delivery::Reading)
    }

    pub fn handle_datagram(&mut self, data: Bytes) {
        if self.closed || !self.is_setup_completed() {
            return;
        }
        match ByteReader::from_slice(&data).try_read_vi64() {
            Some(DATAGRAM_TYPE_PADDING) => return,
            None => {
                return self.fail_session(
                    SessionErrorCode::InvalidStreamHeader,
                    "truncated datagram type",
                );
            }
            Some(_) => {}
        }
        let decoded = match self.cfg.object_mode {
            ObjectMode::Media => ObjectDatagram::decode_with_raw_properties(data),
            ObjectMode::Opaque => ObjectDatagram::decode_opaque(data),
        };
        match decoded {
            Err(MoqFormatError::MalformedObjectProperty {
                track_alias: Some(alias),
                ..
            }) => {
                if let Some(binding) = self.inbound_alias_to_track.get(&alias) {
                    let track = binding.track.clone();
                    self.cancel_malformed_track(&track);
                }
            }
            Ok((dgram, raw_properties)) => {
                self.deliver_live_object(
                    LiveObject {
                        alias: dgram.track_alias,
                        location: Location {
                            group: dgram.group_id,
                            object: dgram.object_id.unwrap_or(ObjectId(0)),
                        },
                        delivery: ObjectDelivery::Datagram {
                            end_of_group: dgram.end_of_group,
                        },
                        priority: dgram.publisher_priority,
                        received_at: self.now,
                        header_received_at: self.now,
                        status: dgram.status,
                        properties: dgram.properties,
                        raw_properties,
                        payload: dgram.payload,
                    },
                    None,
                );
            }
            Err(
                MoqFormatError::UnexpectedEof { .. }
                | MoqFormatError::Wire(wire_codec::WireCodecError::UnexpectedEof { .. }),
            ) => {
                self.fail_decode(
                    MoqFormatError::MalformedObject("truncated object datagram"),
                    "moq.datagram",
                );
            }
            Err(e) => self.fail_decode(e, "moq.datagram"),
        }
    }

    /// Transmit a single object as an unreliable MOQT `OBJECT_DATAGRAM`.
    pub fn send_datagram_object(
        &mut self,
        track_alias: TrackAlias,
        obj: &PackagedMoqObject,
    ) -> MoqProtoResult<bool> {
        if self.closed || self.active_egress_priorities(track_alias).is_none() {
            return Ok(false);
        }
        let dgram = ObjectDatagram {
            track_alias,
            group_id: obj.group_id,
            object_id: Some(obj.object_id),
            publisher_priority: Some(obj.publisher_priority),
            end_of_group: false,
            properties: obj.properties.clone(),
            status: ObjectStatus::Normal,
            payload: obj.payload.clone(),
        };
        let bytes = dgram
            .encode_to_bytes()
            .ctx(MoqProtoError::EncodeDatagram, |err| {
                object_failure("moq.encode_datagram", track_alias, obj, err)
            })?;
        self.pending_actions
            .push(MoqtTransportAction::SendDatagram {
                source: super::DatagramSource::Media,
                track_alias,
                location: Location {
                    group: obj.group_id,
                    object: obj.object_id,
                },
                bytes,
            });
        Ok(true)
    }

    /// Enqueue a media or catalog object on its `(TrackAlias, GroupId, SubgroupId(0))` subgroup stream,
    /// automatically resetting stale unfinished video GOPs when `max_pending_video_groups` is exceeded.
    /// `Ok(false)` signals that the session or group no longer accepts data.
    /// Encoding errors leave queues, existing groups and object cursors intact.
    pub fn send_subgroup_object(
        &mut self,
        track_alias: TrackAlias,
        obj: &PackagedMoqObject,
        group_order: GroupOrder,
    ) -> MoqProtoResult<bool> {
        if self.closed {
            return Ok(false);
        }
        let key = OutboundSubgroupKey {
            track_alias,
            group_id: obj.group_id,
            subgroup_id: SubgroupId(0),
        };
        if self.stopped_subgroups.contains(&key) {
            return Ok(false);
        }

        if !self.outbound_subgroups.contains_key(&key) {
            // A finishing alias still accounts for existing streams, but is
            // no longer eligible to open a new one.
            let Some((subscriber, _)) = self.active_egress_priorities(track_alias) else {
                return Ok(false);
            };
            let prio = StreamPriority {
                subscriber,
                publisher: obj.publisher_priority,
                order: group_order,
            };
            let hdr = SubgroupHeader {
                track_alias,
                group_id: obj.group_id,
                subgroup_id_mode: SubgroupIdMode::Zero,
                publisher_priority: Some(obj.publisher_priority),
                has_properties: true,
                end_of_group_on_fin: true,
                first_object: obj.object_id.0 == 0,
            };

            let mut init_buf = BytesMut::new();
            {
                let mut writer = ByteWriter::new(&mut init_buf);
                hdr.encode(&mut writer)
                    .ctx(MoqProtoError::EncodeSubgroupHeader, |err| {
                        object_failure("moq.encode_subgroup_header", track_alias, obj, err)
                    })?;
                let rec = SubgroupObjectRecord {
                    object_id_delta: obj.object_id.0,
                    properties: obj.properties.clone(),
                    status: ObjectStatus::Normal,
                    payload: obj.payload.clone(),
                };
                rec.encode_with(&mut writer, true)
                    .ctx(MoqProtoError::EncodeObject, |err| {
                        object_failure("moq.encode_first_object", track_alias, obj, err)
                    })?;
            }

            // Each reader owns a different replay cursor. Eviction on one
            // alias must never truncate a group on another subscription.
            if obj.track == MoqStandardTrackKind::Video && self.evict_stale_video_groups {
                while let Some(&oldest) = self
                    .active_video_groups
                    .get(&track_alias)
                    .filter(|groups| groups.len() >= self.cfg.max_pending_video_groups.get())
                    .and_then(|groups| groups.front())
                {
                    if !self.abort_outbound_subgroup(oldest) {
                        return Err(MoqProtoError::Protocol("missing outbound video subgroup"));
                    }
                    self.groups_reset_dropped += 1;
                }
            }
            return self.open_subgroup(
                key,
                SubgroupSource::Media(obj.track),
                prio,
                obj.object_id,
                init_buf.freeze(),
                obj.track == MoqStandardTrackKind::Catalog,
            );
        }

        let Some(sub) = self
            .outbound_subgroups
            .get_mut(&key)
            .filter(|s| !s.finished && s.source == SubgroupSource::Media(obj.track))
        else {
            return Ok(false);
        };
        let delta = obj
            .object_id
            .0
            .checked_sub(sub.previous_object.0)
            .and_then(|distance| distance.checked_sub(1))
            .ok_or_else(|| {
                MoqFormatError::ProtocolViolation("non-increasing subgroup Object ID".to_owned())
            })
            .ctx(MoqProtoError::EncodeObject, |err| {
                object_failure("moq.encode_object", track_alias, obj, err)
            })?;

        let rec = SubgroupObjectRecord {
            object_id_delta: delta,
            properties: obj.properties.clone(),
            status: ObjectStatus::Normal,
            payload: obj.payload.clone(),
        };
        let mut obj_buf = BytesMut::new();
        rec.encode_with(&mut ByteWriter::new(&mut obj_buf), true)
            .ctx(MoqProtoError::EncodeObject, |err| {
                object_failure("moq.encode_object", track_alias, obj, err)
            })?;

        self.append_subgroup(key, obj.object_id, obj_buf.freeze())
    }

    /// Called after successful serialization. A queued open (even with FIN)
    /// remains cancellable until the transport accepts its last byte.
    pub(super) fn open_subgroup(
        &mut self,
        key: OutboundSubgroupKey,
        source: SubgroupSource,
        priority: StreamPriority,
        object_id: ObjectId,
        initial_bytes: Bytes,
        fin: bool,
    ) -> MoqProtoResult<bool> {
        if self.outbound_subgroups.len() >= super::MAX_PENDING_STREAMS {
            return Err(MoqProtoError::RequestUnavailable);
        }
        if source == SubgroupSource::Media(MoqStandardTrackKind::Video) {
            self.active_video_groups
                .entry(key.track_alias)
                .or_default()
                .push_back(key);
        }
        self.outbound_subgroups.insert(
            key,
            ActiveOutboundSubgroup {
                deadlines: Default::default(),
                source,
                stream_id: None,
                pending_buf: BytesMut::new(),
                pending_fin: false,
                finished: fin,
                previous_object: object_id,
            },
        );
        self.pending_actions
            .push(MoqtTransportAction::OpenUniDataStream {
                context: OutboundUniContext::Subgroup {
                    key,
                    source,
                    priority,
                },
                initial_bytes,
                fin,
            });
        Ok(true)
    }

    pub(super) fn append_subgroup(
        &mut self,
        key: OutboundSubgroupKey,
        object_id: ObjectId,
        bytes: Bytes,
    ) -> MoqProtoResult<bool> {
        let Some(sub) = self
            .outbound_subgroups
            .get_mut(&key)
            .filter(|s| !s.finished)
        else {
            return Ok(false);
        };
        if let Some(sid) = sub.stream_id {
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id: sid,
                bytes,
                fin: false,
            });
        } else if sub.pending_buf.len().saturating_add(bytes.len()) > super::MAX_QUEUED_STREAM_BYTES
        {
            return Err(MoqProtoError::RequestUnavailable);
        } else {
            sub.pending_buf.extend_from_slice(&bytes);
        }
        sub.previous_object = object_id;
        Ok(true)
    }

    /// Gracefully finish an open subgroup stream (`FIN` with `END_OF_GROUP` flag set).
    pub fn finish_subgroup(&mut self, track_alias: TrackAlias, group_id: GroupId) {
        self.finish_subgroup_stream(
            OutboundSubgroupKey {
                track_alias,
                group_id,
                subgroup_id: SubgroupId(0),
            },
            None,
        );
    }

    /// The absolute deadline, when set, includes time awaiting QUIC FIN ACK.
    pub fn finish_subgroup_stream(&mut self, key: OutboundSubgroupKey, deadline: Option<Instant>) {
        if self.stopped_subgroups.remove(&key) {
            return;
        }
        let Some(sub) = self.outbound_subgroups.get_mut(&key) else {
            return;
        };
        if sub.finished {
            return;
        }
        sub.finished = true;
        sub.deadlines.fin = deadline;

        if let Some(sid) = sub.stream_id {
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id: sid,
                bytes: Bytes::new(),
                fin: true,
            });
        } else {
            sub.pending_fin = true;
        }
    }

    /// Gracefully finish all open subgroup streams (`FIN` with `END_OF_GROUP` flag set).
    pub fn finish_all_subgroups(&mut self) {
        self.stopped_subgroups.clear();
        for key in self.outbound_subgroups.keys().copied().collect::<Vec<_>>() {
            self.finish_subgroup_stream(key, None);
        }
    }

    /// Called by the QUIC transport driver once all queued bytes + `FIN` for `stream_id` have been
    /// flushed into `moq_quinn_proto::SendStream`.
    pub fn notify_uni_stream_flushed(&mut self, stream_id: StreamId) {
        if let Some(&key) = self.uni_stream_to_subgroup.get(&stream_id)
            && self
                .outbound_subgroups
                .get(&key)
                .is_some_and(|sub| sub.finished || sub.pending_fin)
        {
            self.remove_outbound_subgroup(&key);
        }
    }

    pub(super) fn replay_pending_uni_streams_for_alias(&mut self, alias: TrackAlias) {
        let mut waiting: Vec<_> = self
            .inbound_uni
            .iter()
            .filter_map(|(&sid, st)| match st.header {
                Some(UniStreamHeader::Subgroup(sh))
                    if sh.track_alias == alias && st.recipients.unresolved() =>
                {
                    Some((sh.group_id, sid))
                }
                _ => None,
            })
            .collect();
        // Use the request's resolved GROUP_ORDER for early media. The alias
        // may be shared, so never use an unrelated request's order.
        let order = self
            .inbound_alias_to_track
            .get(&alias)
            .and_then(|b| match b.requests.as_slice() {
                [id] if self.cfg.object_mode == ObjectMode::Media => self.subscriptions.get(id),
                _ => None,
            })
            .map(super::Subscription::group_order);
        waiting.sort_unstable_by(|(a, sa), (b, sb)| {
            match order {
                Some(GroupOrder::Ascending) => a.cmp(b),
                Some(GroupOrder::Descending) => b.cmp(a),
                None => std::cmp::Ordering::Equal,
            }
            .then_with(|| sa.index().cmp(&sb.index()))
        });
        for (_, sid) in waiting {
            if self.closed {
                break;
            }
            // Feed no new bytes or terminal signal. Both are stored in the stream.
            self.handle_uni_stream_data(sid, &[], false);
            if let Some(state) = self.inbound_uni.get_mut(&sid) {
                // A long-lived stream may retain a single partial payload,
                // but must not pin the previous alias backlog's allocation.
                state.subgroup_times.headers.shrink_to_fit();
            }
        }
    }

    pub(super) fn evict_subgroups(&mut self, revoked: Option<TrackAlias>) {
        let streams: Vec<(StreamId, bool)> = self
            .inbound_uni
            .iter()
            .filter_map(|(&sid, st)| {
                let Some(UniStreamHeader::Subgroup(sh)) = st.header else {
                    return None;
                };
                let orphaned = if st.recipients.unresolved() {
                    !self
                        .inbound_alias_to_track
                        .get(&sh.track_alias)
                        .is_some_and(InboundTrack::active)
                        && !self.alias_can_wait(sh.track_alias, st.local_request_end)
                } else {
                    !st.recipients
                        .affected()
                        .iter()
                        .any(|id| self.subscriptions.contains_key(id))
                };
                (revoked == Some(sh.track_alias) || orphaned).then_some((sid, st.end.is_some()))
            })
            .collect();
        for (sid, ended) in streams {
            self.evict_inbound_uni_stream(sid, ended);
            if self.closed {
                break;
            }
        }
    }

    pub(super) fn evict_inbound_fetch_streams(&mut self, request_id: RequestId) {
        let matching: Vec<(StreamId, bool)> = self
            .inbound_uni
            .iter()
            .filter_map(|(&sid, st)| match st.header {
                Some(UniStreamHeader::Fetch(fh)) if fh.request_id == request_id => {
                    Some((sid, st.end.is_some()))
                }
                _ => None,
            })
            .collect();
        for (sid, ended) in matching {
            self.evict_inbound_uni_stream(sid, ended);
            if self.closed {
                break;
            }
        }
    }

    pub(super) fn evict_inbound_uni_stream(&mut self, stream_id: StreamId, ended: bool) {
        self.inbound_uni.remove(&stream_id);
        if !ended {
            if self.ignored_inbound_uni.len() >= super::MAX_PENDING_STREAMS {
                self.fail_session(
                    SessionErrorCode::ProtocolViolation,
                    "too many ignored inbound unidirectional streams",
                );
                return;
            }
            self.ignored_inbound_uni.insert(stream_id);
            self.pending_actions.push(MoqtTransportAction::StopSending {
                stream_id,
                code: StreamResetErrorCode::Cancelled,
            });
        }
    }

    /// The transport has discarded unread bytes and will no longer deliver FIN or RESET.
    pub fn notify_inbound_stopped(&mut self, stream_id: StreamId) {
        self.ignored_inbound_uni.remove(&stream_id);
    }

    fn unresolved_inbound_uni_usage(&self) -> (usize, usize) {
        let mut streams = 0usize;
        let mut bytes = 0usize;
        for st in self.inbound_uni.values() {
            let metadata = match st.header {
                Some(UniStreamHeader::Subgroup(sh))
                    if !self
                        .inbound_alias_to_track
                        .get(&sh.track_alias)
                        .is_some_and(InboundTrack::active) =>
                {
                    st.subgroup_times.headers.capacity() * std::mem::size_of::<HeaderRun>()
                }
                Some(UniStreamHeader::Fetch(header))
                    if let Some(fetch) = self.inbound_fetches.get(&header.request_id)
                        && fetch.state.is_none() =>
                {
                    fetch.deferred_reads.capacity() * std::mem::size_of::<(usize, Instant)>()
                }
                _ => continue,
            };
            streams += 1;
            bytes = bytes.saturating_add(st.buf.len()).saturating_add(metadata);
        }
        (streams, bytes)
    }

    /// Suppress a stopped subgroup until group end or terminal retirement
    /// of its unique alias, whichever happens first.
    pub(super) fn cancel_outbound_subgroups(&mut self, alias: TrackAlias) {
        self.stopped_subgroups.retain(|k| k.track_alias != alias);
        let keys: Vec<_> = self
            .outbound_subgroups
            .keys()
            .filter(|key| key.track_alias == alias)
            .copied()
            .collect();
        for key in keys {
            self.abort_outbound_subgroup(key);
        }
        self.pending_actions.retain(|action| {
            !matches!(action, MoqtTransportAction::SendDatagram { track_alias, .. } if *track_alias == alias)
        });
    }

    fn abort_outbound_subgroup(&mut self, key: OutboundSubgroupKey) -> bool {
        self.reset_subgroup_stream(key, StreamResetErrorCode::Cancelled)
    }

    /// Abort just this forwarding stream. Sibling subgroups on the same alias
    /// have independent lifetimes, including while waiting for stream credit.
    pub fn reset_subgroup_stream(
        &mut self,
        key: OutboundSubgroupKey,
        code: StreamResetErrorCode,
    ) -> bool {
        // A relay can reset one segment and immediately try to open its
        // replacement. Only the real subgroup end (or alias retirement)
        // releases the peer's STOP_SENDING, never an upstream handoff.
        let Some(stream_id) = self.outbound_subgroups.get(&key).map(|sub| sub.stream_id) else {
            return false;
        };
        self.remove_outbound_subgroup(&key);
        if let Some(stream_id) = stream_id {
            self.pending_actions.retain(|action| {
                !matches!(action, MoqtTransportAction::WriteStream { stream_id: id, .. } if *id == stream_id)
            });
            self.pending_actions
                .push(MoqtTransportAction::ResetStream { stream_id, code });
        } else {
            let before = self.pending_actions.len();
            self.pending_actions.retain(|action| {
                !matches!(action, MoqtTransportAction::OpenUniDataStream {
                    context: OutboundUniContext::Subgroup { key: pending, .. }, ..
                } if *pending == key)
            });
            // The driver owns opens drained in a previous turn.
            if before == self.pending_actions.len() {
                self.pending_actions
                    .push(MoqtTransportAction::CancelPendingSubgroup { key });
            } else if let Some(id) = self.egress_owner(key.track_alias) {
                // We withdrew this open before the driver saw it, so no
                // subsequent stream callback can release a waiting PUBLISH_DONE.
                self.send_done_if_drained(id);
            }
        }
        true
    }

    fn remove_outbound_subgroup(&mut self, key: &OutboundSubgroupKey) {
        if let Some(sub) = self.outbound_subgroups.remove(key)
            && let Some(sid) = sub.stream_id
        {
            self.uni_stream_to_subgroup.remove(&sid);
        }
        if let Some(groups) = self.active_video_groups.get_mut(&key.track_alias) {
            groups.retain(|k| k != key);
            if groups.is_empty() {
                self.active_video_groups.remove(&key.track_alias);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moqt_engine::tests::{pair, subscribed_publisher, track};
    use moq_formats::transport::{
        data_streams::FetchObjectRecord,
        messages::{RequestStreamMessage, SubscribeOkMessage},
        params::{LocationFilter, MessageParameter},
    };
    use moq_quinn_proto::{Dir, Side};

    fn data(index: u64) -> StreamId {
        StreamId::new(Side::Server, Dir::Uni, index + 1)
    }

    fn bind(client: &mut MoqtSessionEngine, id: RequestId) -> StreamId {
        let actions = client.drain_actions();
        assert!(matches!(actions.as_slice(),
            [MoqtTransportAction::OpenBiRequestStream { request_id, .. }] if *request_id == id));
        let stream_id = StreamId::new(Side::Client, Dir::Bi, id.0 / 2);
        client.register_opened_bi_stream(id, stream_id);
        stream_id
    }

    fn fetch(client: &mut MoqtSessionEngine) -> RequestId {
        let id = client
            .send_fetch(
                track(),
                LocationFilter::None,
                Default::default(),
                GroupOrder::Ascending,
                vec![],
            )
            .unwrap();
        bind(client, id);
        id
    }

    fn subscribe_with_fill(client: &mut MoqtSessionEngine) -> RequestId {
        let id = client
            .send_subscribe(
                track(),
                Default::default(),
                None,
                LocationFilter::NextObject,
                vec![MessageParameter::FillParameters(vec![
                    MessageParameter::LocationFilter(LocationFilter::RelativeStart { groups: 1 }),
                ])],
            )
            .unwrap();
        let stream = bind(client, id);
        let ok = RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
            track_alias: TrackAlias(7),
            parameters: vec![MessageParameter::LargestObject(Location::ZERO)],
            track_properties: vec![],
        })
        .encode_to_bytes()
        .unwrap();
        client.handle_bi_stream_data(stream, &ok, false);
        assert!(
            matches!(client.drain_events().as_slice(), [MoqtSessionEvent::ServerSubscribeAccepted { request_id, .. }] if *request_id == id)
        );
        id
    }

    #[test]
    fn a_split_fetch_header_cannot_attach_to_a_newer_request() {
        // A split type uses the control stream dispatcher; a split Request
        // ID has already been classified as an object stream.
        for (head, tail) in [(&[0x80][..], &[5, 0][..]), (&[5][..], &[0][..])] {
            let (mut client, _) = pair();
            client.handle_uni_stream_data(data(0), head, false);
            let id = fetch(&mut client);
            assert_eq!(id, RequestId(0));
            client.handle_uni_stream_data(data(0), tail, false);
            assert!(matches!(client.drain_actions().as_slice(), [
                MoqtTransportAction::StopSending { stream_id, code: StreamResetErrorCode::Cancelled }
            ] if *stream_id == data(0)));
            assert_eq!(client.inbound_fetches[&id].stream_id, None);
            client.handle_stream_reset(data(0), StreamResetErrorCode::Cancelled);
            // An unknown ID with a malformed body is ignored. The valid
            // request can still receive an empty response on its own stream.
            client.handle_uni_stream_data(data(1), &[5, 6, 0], true);
            client.handle_uni_stream_data(data(2), &[5, 0], true);
            assert!(matches!(client.drain_events().as_slice(), [
                MoqtSessionEvent::FetchStreamFinished { request_id }
            ] if *request_id == id));
            assert!(client.inbound_fetches.is_empty());
            assert!(client.inbound_uni.is_empty());
            assert!(!client.is_closed());
        }
    }

    #[test]
    fn concurrent_fetch_headers_cannot_share_a_delta_history() {
        let (mut client, _) = pair();
        let id = fetch(&mut client);
        client.handle_uni_stream_data(data(0), &[5, id.0 as u8, 0x1c, 4, 0, 3, 1, b'x'], false);
        client.handle_uni_stream_data(data(1), &[5, id.0 as u8, 0, 0], true);
        let poll = client.poll();
        assert!(
            matches!(poll.events.as_slice(), [MoqtSessionEvent::InboundFetchObject {
            request_id, raw_properties, record: FetchObjectRecord::Object { group_id: GroupId(4), object_id: ObjectId(0), .. }, ..
        }] if *request_id == id && raw_properties.is_empty())
        );
        assert!(matches!(
            poll.actions.as_slice(),
            [MoqtTransportAction::CloseSession {
                code: SessionErrorCode::InvalidStreamHeader,
                ..
            }]
        ));
    }

    #[test]
    fn reset_rejects_only_its_fetch_and_late_cancelled_bytes_are_discarded() {
        let (mut client, _) = pair();
        let first = fetch(&mut client);
        let second = fetch(&mut client);
        client.handle_uni_stream_data(data(0), &[5, first.0 as u8], false);
        client.handle_uni_stream_data(data(1), &[5, second.0 as u8, 0x1c], false);
        client.handle_stream_reset(data(0), StreamResetErrorCode::DeliveryTimeout);
        assert!(
            matches!(client.drain_events().as_slice(), [MoqtSessionEvent::RequestRejected {request_id, ..}] if *request_id == first)
        );
        assert!(!client.inbound_fetches.contains_key(&first));
        assert_eq!(client.inbound_fetches[&second].stream_id, Some(data(1)));
        client.cancel_request(second);
        client.handle_uni_stream_data(data(1), &[1, 2, 3, 0], true);
        client.handle_uni_stream_data(data(2), &[5, second.0 as u8, 0], true);
        assert!(client.drain_events().is_empty());
        assert!(client.inbound_fetches.is_empty());
        assert!(client.inbound_uni.is_empty());
        assert!(client.ignored_inbound_uni.is_empty());
        assert!(!client.is_closed());
    }

    #[test]
    fn malformed_fetch_reset_cancels_only_the_same_publishers_full_track_name() {
        use moq_formats::{
            primitives::{FullTrackName, TrackNamespace},
            transport::error_codes::RequestErrorCode,
        };

        let (mut client, _) = pair();
        client.cfg.object_mode = ObjectMode::Opaque;
        let subscription = subscribe_with_fill(&mut client);
        let first = fetch(&mut client);
        let second = fetch(&mut client);
        let unrelated = client
            .send_fetch(
                FullTrackName::new(TrackNamespace::from_yams_stream("other", "camera"), "video"),
                LocationFilter::None,
                Default::default(),
                GroupOrder::Ascending,
                vec![],
            )
            .unwrap();
        bind(&mut client, unrelated);
        // FETCH_HEADER can arrive before the corresponding REQUEST_OK.
        client.handle_uni_stream_data(data(0), &[5, first.0 as u8], false);
        client.handle_stream_reset(data(0), StreamResetErrorCode::MalformedTrack);
        let poll = client.poll();
        assert_eq!(poll.events.len(), 3, "{poll:?}");
        assert!(poll.events.contains(&MoqtSessionEvent::Object {
            request_id: subscription,
            event: ObjectEvent::MalformedTrack,
        }));
        for id in [first, second] {
            assert!(poll.events.iter().any(|event| matches!(event,
                MoqtSessionEvent::RequestRejected {
                    request_id, error_code: RequestErrorCode::MalformedTrack, ..
                } if *request_id == id
            )));
            assert!(poll.actions.contains(&MoqtTransportAction::StopSending {
                stream_id: StreamId::new(Side::Client, Dir::Bi, id.0 / 2),
                code: StreamResetErrorCode::MalformedTrack,
            }));
        }
        assert_eq!(client.inbound_fetches.len(), 1);
        assert!(client.inbound_fetches.contains_key(&unrelated));
        assert!(!client.is_closed());
    }

    #[test]
    fn fill_reset_keeps_live_delivery_and_all_three_raw_property_bodies() {
        let (mut client, _) = pair();
        let id = subscribe_with_fill(&mut client);
        // Deliberately non-minimal timestamp encoding. WireTap must get
        // these octets, excluding the two-octet outer length.
        let body = &[0x80, 16, 0x80, 6][..];
        let fill = [
            5, id.0 as u8, 0x3c, 0, 0, 3, 0x80, 4, 0x80, 16, 0x80, 6, 1, b'f',
        ];
        for byte in fill {
            client.handle_uni_stream_data(data(0), &[byte], false);
        }
        client.handle_stream_reset(data(0), StreamResetErrorCode::Cancelled);
        assert!(!client.inbound_fetches.contains_key(&id));
        client.handle_uni_stream_data(data(1), &[0x31, 7, 1], false);
        client.handle_uni_stream_data(data(1), &[0, 0x80, 4, 0x80, 16, 0x80, 6, 1, b's'], true);
        client.handle_datagram(Bytes::from_static(&[
            0x0d, 7, 2, 0x80, 4, 0x80, 16, 0x80, 6, b'd',
        ]));
        let events = client.drain_events();
        assert!(
            matches!(events.as_slice(), [
            MoqtSessionEvent::InboundFetchObject { raw_properties: f, .. },
            MoqtSessionEvent::FillAborted { request_id, subscription },
            MoqtSessionEvent::InboundObject { raw_properties: s, from_datagram: false, request_id: sub, .. },
            MoqtSessionEvent::InboundObject { raw_properties: d, from_datagram: true, request_id: dg, .. },
        ] if *request_id == id && *subscription == id && *sub == id && *dg == id &&
            f.as_ref() == body && s.as_ref() == body && d.as_ref() == body),
            "{events:?}"
        );
        assert!(!client.is_closed());
    }

    #[test]
    fn publish_done_waits_for_the_last_subgroup_or_fill_and_follows_its_events() {
        for fill_last in [false, true] {
            for reset in [false, true] {
                let (mut client, _) = pair();
                let id = subscribe_with_fill(&mut client);
                let request = StreamId::new(Side::Client, Dir::Bi, id.0 / 2);
                let subgroup = &[0x30, 7, 1][..];
                let fill = &[5, id.0 as u8][..];
                let (first, last) = if fill_last {
                    (subgroup, fill)
                } else {
                    (fill, subgroup)
                };
                client.handle_uni_stream_data(data(0), first, false);
                // PUBLISH_DONE(Track Ended, stream count 2, empty reason).
                client.handle_bi_stream_data(request, &[0x0b, 3, 2, 2, 0], true);
                assert!(client.drain_events().is_empty());
                client.handle_uni_stream_data(data(0), &[], true);
                let events = client.drain_events();
                if fill_last {
                    assert!(events.is_empty());
                } else {
                    assert!(
                        matches!(events.as_slice(), [MoqtSessionEvent::FetchStreamFinished { request_id }] if *request_id == id)
                    );
                }
                client.handle_uni_stream_data(data(1), last, false);
                let tail = if fill_last {
                    &[0x1c, 0, 0, 3, 1, b'f'][..]
                } else {
                    &[0, 1, b's'][..]
                };
                client.handle_uni_stream_data(data(1), &tail[..1], false);
                assert!(client.drain_events().is_empty());
                if reset {
                    client.handle_stream_reset(data(1), StreamResetErrorCode::Cancelled);
                } else {
                    client.handle_uni_stream_data(data(1), &tail[1..], true);
                }
                let mut events = client.drain_events();
                assert!(
                    matches!(events.pop(), Some(MoqtSessionEvent::PublishDone { request_id, stream_count: 2, .. }) if request_id == id)
                );
                assert!(
                    matches!(
                        (fill_last, reset, events.as_slice()),
                        (true, true, [MoqtSessionEvent::FillAborted { .. }])
                            | (
                                true,
                                false,
                                [
                                    MoqtSessionEvent::InboundFetchObject { .. },
                                    MoqtSessionEvent::FetchStreamFinished { .. }
                                ]
                            )
                            | (
                                false,
                                true,
                                [MoqtSessionEvent::InboundDataReset {
                                    subgroup: Some(_),
                                    ..
                                }]
                            )
                            | (false, false, [MoqtSessionEvent::InboundObject { .. }])
                    ),
                    "{events:?}"
                );
                assert!(!client.is_closed());
                assert!(client.inbound_uni.is_empty() && client.inbound_fetches.is_empty());
            }
        }
    }

    #[test]
    fn padding_is_discarded_and_datagram_failures_use_object_error_codes() {
        let (mut client, _) = pair();
        client.handle_datagram(Bytes::from_static(&[0xf0, 0x13, 0x2b, 0x3e, 0x29, 0, 0]));
        client.handle_uni_stream_data(data(0), &[0xf0, 0x13], false);
        client.handle_uni_stream_data(data(0), &[0x2b, 0x3e, 0x28, 0], true);
        client.handle_uni_stream_data(data(1), &[0xf0, 0x13, 0x2b, 0x3e, 0x28], false);
        client.handle_stream_reset(data(1), StreamResetErrorCode::Cancelled);
        let poll = client.poll();
        assert!(poll.events.is_empty());
        assert!(matches!(poll.actions.as_slice(), [
            MoqtTransportAction::StopSending { stream_id, .. }
        ] if *stream_id == data(1)));
        assert!(!client.is_closed());
        assert!(client.inbound_uni.is_empty() && client.ignored_inbound_uni.is_empty());

        for (wire, expected) in [
            (&[0x80][..], SessionErrorCode::InvalidStreamHeader),
            (&[0x22][..], SessionErrorCode::InvalidStreamHeader),
            (&[0x0c, 1][..], SessionErrorCode::MalformedObject),
            (&[0x0d, 1, 2, 0, 1][..], SessionErrorCode::MalformedObject),
            (&[0x2c, 1, 2, 1][..], SessionErrorCode::InvalidObjectStatus),
        ] {
            let (mut client, _) = pair();
            client.handle_datagram(Bytes::copy_from_slice(wire));
            let poll = client.poll();
            assert!(
                matches!(poll.actions.as_slice(), [
                MoqtTransportAction::CloseSession { code, .. }
            ] if *code == expected),
                "{wire:x?} => {poll:?}"
            );
            assert!(poll.events.is_empty());
        }
    }

    #[test]
    fn split_subgroup_keeps_the_first_id_and_a_complete_prefix_before_overflow() {
        let (mut client, _) = pair();
        let id = subscribe_with_fill(&mut client);
        let mut first = vec![0x32, 7, 1];
        first.extend_from_slice(&[0xff; 9]);
        first.extend_from_slice(&[1, b'x', 0, 1, b'y']);
        for byte in first {
            client.handle_uni_stream_data(data(0), &[byte], false);
        }
        let poll = client.poll();
        assert!(matches!(poll.events.as_slice(), [
            MoqtSessionEvent::InboundObject { request_id, subgroup_id: SubgroupId(u64::MAX),
                object_id: ObjectId(u64::MAX), raw_properties, .. }
        ] if *request_id == id && raw_properties.is_empty()));
        assert!(matches!(
            poll.actions.as_slice(),
            [MoqtTransportAction::CloseSession {
                code: SessionErrorCode::DeltaEncodingOverflow,
                ..
            }]
        ));
    }

    #[test]
    fn subgroup_end_status_rejects_later_objects_across_reads() {
        for status in [3, 4] {
            let (mut client, _) = pair();
            subscribe_with_fill(&mut client);
            client.handle_uni_stream_data(data(0), &[0x30, 7, 1, 0, 0, status], false);
            client.handle_uni_stream_data(data(0), &[0, 1, b'x'], true);
            let poll = client.poll();
            assert!(matches!(
                poll.events.as_slice(),
                [MoqtSessionEvent::InboundObject {
                    status: ObjectStatus::EndOfGroup | ObjectStatus::EndOfTrack,
                    ..
                }]
            ));
            assert!(matches!(
                poll.actions.as_slice(),
                [MoqtTransportAction::CloseSession {
                    code: SessionErrorCode::MalformedObject,
                    ..
                }]
            ));
        }
    }

    fn packaged(track: MoqStandardTrackKind) -> PackagedMoqObject {
        PackagedMoqObject {
            track,
            group_id: GroupId(4),
            object_id: ObjectId(0),
            publisher_priority: Default::default(),
            properties: vec![],
            payload: Bytes::from_static(b"x"),
            is_keyframe: true,
        }
    }

    #[test]
    fn reset_during_relay_handoff_preserves_peer_stop_until_subgroup_end() {
        let (mut server, [alias]) = subscribed_publisher();
        let obj = packaged(MoqStandardTrackKind::Audio);
        assert!(
            server
                .send_subgroup_object(alias, &obj, GroupOrder::Ascending)
                .unwrap()
        );
        let actions = server.drain_actions();
        let [
            MoqtTransportAction::OpenUniDataStream {
                context: context @ OutboundUniContext::Subgroup { key, .. },
                ..
            },
        ] = actions.as_slice()
        else {
            panic!()
        };
        server.register_opened_uni_stream(context, data(0));
        server.notify_stream_stopped(data(0));
        assert!(!server.reset_subgroup_stream(*key, StreamResetErrorCode::Cancelled));
        assert!(
            !server
                .send_subgroup_object(alias, &obj, GroupOrder::Ascending)
                .unwrap()
        );
        assert!(server.drain_actions().is_empty());
        assert!(server.stopped_subgroups.contains(key));
        server.finish_subgroup_stream(*key, None);
        assert!(server.stopped_subgroups.is_empty());
    }

    #[test]
    fn only_a_fin_accepted_by_the_transport_retires_an_outbound_subgroup() {
        for kind in [
            MoqStandardTrackKind::Audio,
            MoqStandardTrackKind::Video,
            MoqStandardTrackKind::Catalog,
        ] {
            for flushed in [false, true] {
                let (mut server, [alias]) = subscribed_publisher();
                let obj = packaged(kind);
                assert!(
                    server
                        .send_subgroup_object(alias, &obj, GroupOrder::Ascending)
                        .unwrap()
                );
                server.finish_subgroup(alias, obj.group_id);
                let actions = server.drain_actions();
                let [MoqtTransportAction::OpenUniDataStream { context, fin, .. }] =
                    actions.as_slice()
                else {
                    panic!()
                };
                assert_eq!(*fin, kind == MoqStandardTrackKind::Catalog);
                server.register_opened_uni_stream(context, data(0));
                assert!(server.uni_stream_to_subgroup.contains_key(&data(0)));
                if flushed {
                    let writes = server.drain_actions();
                    if *fin {
                        assert!(writes.is_empty());
                    } else {
                        assert!(matches!(
                            writes.as_slice(),
                            [MoqtTransportAction::WriteStream { fin: true, .. }]
                        ));
                    }
                    server.notify_uni_stream_flushed(data(0));
                }
                server.cancel_outbound_subgroups(alias);
                server.cancel_outbound_subgroups(alias);
                assert!(server.uni_stream_to_subgroup.is_empty());
                assert!(server.outbound_subgroups.is_empty());
                assert!(server.active_video_groups.is_empty());
                let actions = server.drain_actions();
                if flushed {
                    assert!(actions.is_empty());
                } else {
                    assert!(
                        matches!(actions.as_slice(), [MoqtTransportAction::ResetStream {
                        stream_id, code: StreamResetErrorCode::Cancelled
                    }] if *stream_id == data(0))
                    );
                }
            }
        }
    }

    #[test]
    fn cancellation_removes_only_the_matching_open_and_pending_datagrams() {
        let (mut server, [alias, sibling]) = subscribed_publisher();
        let obj = packaged(MoqStandardTrackKind::Audio);
        for id in [alias, sibling] {
            assert!(
                server
                    .send_subgroup_object(id, &obj, GroupOrder::Ascending)
                    .unwrap()
            );
            assert!(server.send_datagram_object(id, &obj).unwrap());
        }
        server.cancel_outbound_subgroups(alias);
        assert!(matches!(server.drain_actions().as_slice(), [
            MoqtTransportAction::OpenUniDataStream { context: OutboundUniContext::Subgroup { key, .. }, .. },
            MoqtTransportAction::SendDatagram { track_alias, .. },
        ] if key.track_alias == sibling && *track_alias == sibling));
        server.cancel_outbound_subgroups(sibling);
        assert!(matches!(server.drain_actions().as_slice(), [
            MoqtTransportAction::CancelPendingSubgroup { key }
        ] if key.track_alias == sibling));
        assert!(server.outbound_subgroups.is_empty());
    }
}
