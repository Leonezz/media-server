use quinn_proto::StreamId;
use tokio_util::bytes::{Bytes, BytesMut};

use crate::errors::{MoqProtoError, MoqProtoResult};
use moq_adapter::egress::{MoqStandardTrackKind, PackagedMoqObject};
use moq_formats::errors::MoqFormatError;
use moq_formats::{
    primitives::{FullTrackName, GroupId, Location, ObjectId, SubgroupId, TrackAlias},
    transport::{
        data_streams::{
            FetchObjectRecord, ObjectDatagram, ObjectStatus, SubgroupHeader, SubgroupIdMode,
            SubgroupObjectRecord, UniStreamHeader,
        },
        error_codes::{SessionErrorCode, StreamResetErrorCode},
        params::GroupOrder,
    },
};
use wire_codec::{ByteWriter, WireDecode, WireEncode, WireEncodeWith};
use yams_diagnostics::{ContextFrame, Diagnostic, ResultExt, frame};

use super::{
    ActiveOutboundSubgroup, InboundTrack, InboundUniState, MoqtSessionEngine, MoqtSessionEvent,
    MoqtTransportAction, OutboundSubgroupKey, OutboundUniContext,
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
    local_request_end: moq_formats::primitives::RequestId,
) -> bool {
    if let Some(binding) = inbound_alias_to_track.get(&alias) {
        binding.active().is_none()
            && local.has_pending_subscribe_for_track_before(&binding.track, local_request_end)
    } else {
        role != crate::underlay_engine::MoqEndpointRole::Client
            || local.has_pending_subscribe_before(local_request_end)
    }
}

impl MoqtSessionEngine {
    pub(crate) fn pending_subgroup_bytes(&self) -> impl Iterator<Item = usize> + '_ {
        self.outbound_subgroups
            .values()
            .filter(|sub| sub.stream_id.is_none())
            .map(|sub| sub.pending_buf.len())
    }

    pub(crate) fn handle_stream_reset(&mut self, id: StreamId, code: StreamResetErrorCode) {
        if self.control_stream == Some(id) {
            self.fail_session(
                SessionErrorCode::ProtocolViolation,
                "MOQT control stream reset",
            );
        } else if id.dir() == quinn_proto::Dir::Bi {
            self.cancel_peer_stream(id);
            self.reset_local_stream(id);
        } else {
            if self.ignored_inbound_uni.remove(&id) {
                return;
            }
            let removed = self.inbound_uni.remove(&id);
            let header = removed.as_ref().and_then(|state| state.header);
            if let Some(UniStreamHeader::Fetch(header)) = header {
                if self.inbound_fetches.contains_key(&header.request_id) {
                    self.reject_reset_request(header.request_id);
                }
                return;
            }
            let local_request_end = removed.map(|st| st.local_request_end);
            let (emit, subgroup) = match header {
                Some(UniStreamHeader::Subgroup(header)) => {
                    let end = local_request_end.unwrap_or(self.local.next);
                    match self.inbound_alias_to_track.get(&header.track_alias) {
                        Some(binding) => match binding.active() {
                            Some((req_id, track)) => {
                                if req_id.is_client_initiated() == end.is_client_initiated()
                                    && req_id >= end
                                {
                                    (false, None)
                                } else {
                                    (
                                        true,
                                        Some((
                                            track.clone(),
                                            header.track_alias,
                                            header.group_id,
                                            req_id,
                                        )),
                                    )
                                }
                            }
                            None => {
                                let waiting = self.role
                                    == crate::underlay_engine::MoqEndpointRole::Client
                                    && self.alias_can_wait(header.track_alias, end);
                                (waiting, None)
                            }
                        },
                        None => {
                            let waiting = self.role
                                == crate::underlay_engine::MoqEndpointRole::Client
                                && self.has_pending_subscribe_before(end);
                            (waiting, None)
                        }
                    }
                }
                _ => (
                    self.role == crate::underlay_engine::MoqEndpointRole::Client,
                    None,
                ),
            };
            if emit {
                self.pending_events
                    .push(MoqtSessionEvent::InboundDataReset { subgroup, code });
            }
        }
    }

    pub(crate) fn notify_stream_stopped(&mut self, id: StreamId) {
        if self.control_stream == Some(id) {
            self.fail_session(
                SessionErrorCode::ProtocolViolation,
                "MOQT control stream stopped",
            );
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
            if self.stopped_subgroups.len() >= super::MAX_PENDING_STREAMS {
                self.fail_session(
                    SessionErrorCode::InternalError,
                    "too many stopped subgroups",
                );
                return;
            }
            self.stopped_subgroups.insert(key);
        }
    }

    /// Bind a newly allocated QUIC unidirectional stream requested via `OpenUniDataStream`.
    pub fn register_opened_uni_stream(
        &mut self,
        context: &OutboundUniContext,
        stream_id: StreamId,
    ) {
        match context {
            OutboundUniContext::Subgroup { key, .. } => {
                if let Some(sub) = self.outbound_subgroups.get_mut(key) {
                    sub.stream_id = Some(stream_id);
                    self.uni_stream_to_subgroup.insert(stream_id, *key);
                    let track_kind = sub.track_kind;
                    if !sub.pending_buf.is_empty() || sub.pending_fin {
                        let bytes = sub.pending_buf.split().freeze();
                        let fin = sub.pending_fin;
                        self.pending_actions.push(MoqtTransportAction::WriteStream {
                            stream_id,
                            bytes,
                            fin,
                        });
                        if fin && track_kind != MoqStandardTrackKind::Video {
                            self.remove_outbound_subgroup(key);
                        }
                    }
                }
            }
            // FETCH sends its complete payload and FIN in OpenUniDataStream.
            OutboundUniContext::Fetch { .. } => {}
        }
    }

    /// Feed incoming application unidirectional stream bytes (`SUBGROUP_HEADER` or `FETCH_HEADER`).
    pub fn handle_uni_stream_data(&mut self, stream_id: StreamId, data: &[u8], fin: bool) {
        if self.closed {
            return;
        }
        if !self.setup_completed {
            self.fail_session(
                SessionErrorCode::ProtocolViolation,
                "received unidirectional data stream before SETUP completed",
            );
            return;
        }
        if self.ignored_inbound_uni.contains(&stream_id) {
            if fin {
                self.ignored_inbound_uni.remove(&stream_id);
            }
            return;
        }
        if !self.inbound_uni.contains_key(&stream_id)
            && self.inbound_uni.len() >= super::MAX_PENDING_STREAMS
        {
            self.fail_session(
                SessionErrorCode::ProtocolViolation,
                "too many concurrent inbound unidirectional streams",
            );
            return;
        }

        let local_request_end = self
            .inbound_uni
            .get(&stream_id)
            .map_or(self.local.next, |stream| stream.local_request_end);
        let mut protocol_err = None;
        let mut emitted = Vec::new();
        let mut waiting_for_alias = false;
        let mut discard_stream = false;
        let (effective_fin, decoded_header, state_buf_empty) = {
            let state = self
                .inbound_uni
                .entry(stream_id)
                .or_insert_with(|| InboundUniState {
                    local_request_end,
                    buf: BytesMut::new(),
                    header: None,
                    previous_object: None,
                    resolved_subgroup: None,
                    fin_seen: false,
                });
            state.buf.extend_from_slice(data);
            state.fin_seen |= fin;
            let effective_fin = state.fin_seen;

            if state.header.is_none() {
                match UniStreamHeader::try_decode(&mut state.buf) {
                    Ok(Some(hdr)) => state.header = Some(hdr),
                    Ok(None) => {}
                    Err(e) => protocol_err = Some(e),
                }
            }

            let decoded_header = state.header;
            if protocol_err.is_none()
                && let Some(hdr) = decoded_header
            {
                match hdr {
                    UniStreamHeader::Subgroup(sub_hdr) => {
                        match self
                            .inbound_alias_to_track
                            .get(&sub_hdr.track_alias)
                            .and_then(InboundTrack::active)
                        {
                            // Only local requests share the monotonically allocated
                            // request range captured when this stream was opened.
                            Some((id, _))
                                if id.is_client_initiated()
                                    == local_request_end.is_client_initiated()
                                    && id >= local_request_end =>
                            {
                                discard_stream = true
                            }
                            Some((request_id, track)) => loop {
                                match SubgroupObjectRecord::try_decode(
                                    sub_hdr.has_properties,
                                    &mut state.buf,
                                ) {
                                    Ok(Some(rec)) => {
                                        let obj_id = match rec.object_id(state.previous_object) {
                                            Ok(id) => id,
                                            Err(err) => {
                                                protocol_err = Some(err);
                                                break;
                                            }
                                        };
                                        state.previous_object = Some(obj_id);
                                        let subgroup_id =
                                            *state.resolved_subgroup.get_or_insert_with(|| {
                                                sub_hdr.resolved_subgroup_id(Some(obj_id))
                                            });
                                        emitted.push(MoqtSessionEvent::InboundObject {
                                            request_id,
                                            track: track.clone(),
                                            track_alias: sub_hdr.track_alias,
                                            group_id: sub_hdr.group_id,
                                            subgroup_id,
                                            object_id: obj_id,
                                            status: rec.status,
                                            properties: rec.properties,
                                            payload: rec.payload,
                                            from_datagram: false,
                                        });
                                    }
                                    Ok(None) => break,
                                    Err(e) => {
                                        protocol_err = Some(e);
                                        break;
                                    }
                                }
                            },
                            None if !alias_can_wait(
                                self.role,
                                &self.inbound_alias_to_track,
                                &self.local,
                                sub_hdr.track_alias,
                                local_request_end,
                            ) =>
                            {
                                discard_stream = true
                            }
                            None if state.buf.len() <= super::MAX_UNRESOLVED_ALIAS_STREAM_BYTES => {
                                // Hold out-of-order subgroup data until SUBSCRIBE_OK / PUBLISH registers `track_alias`.
                                waiting_for_alias = true;
                            }
                            None => {
                                protocol_err = Some(MoqFormatError::ProtocolViolation(
                                    "unresolved track alias buffer full".into(),
                                ));
                            }
                        }
                    }
                    UniStreamHeader::Fetch(fetch_hdr)
                        if !self.inbound_fetches.contains_key(&fetch_hdr.request_id) =>
                    {
                        // Late fragments of a cancelled FETCH must not reach the application.
                        discard_stream = true;
                    }
                    UniStreamHeader::Fetch(fetch_hdr) => loop {
                        match FetchObjectRecord::try_decode(&mut state.buf) {
                            Ok(Some(rec)) => {
                                let track = self
                                    .inbound_fetches
                                    .get(&fetch_hdr.request_id)
                                    .cloned()
                                    .flatten();
                                emitted.push(MoqtSessionEvent::InboundFetchObject {
                                    request_id: fetch_hdr.request_id,
                                    track,
                                    group_id: rec.group_id,
                                    subgroup_id: rec.subgroup_id,
                                    object_id: rec.object_id,
                                    publisher_priority: rec.publisher_priority,
                                    status: rec.status,
                                    properties: rec.properties,
                                    payload: rec.payload,
                                });
                            }
                            Ok(None) => break,
                            Err(e) => {
                                protocol_err = Some(e);
                                break;
                            }
                        }
                    },
                }
            }
            (effective_fin, decoded_header, state.buf.is_empty())
        };

        if discard_stream {
            self.evict_inbound_uni_stream(stream_id, effective_fin);
            return;
        }
        if waiting_for_alias {
            let (unresolved_streams, unresolved_bytes) = self.unresolved_inbound_uni_usage();
            if unresolved_streams > super::MAX_UNRESOLVED_ALIAS_STREAMS
                || unresolved_bytes > super::MAX_UNRESOLVED_ALIAS_TOTAL_BYTES
            {
                waiting_for_alias = false;
                protocol_err = Some(MoqFormatError::ProtocolViolation(
                    "unresolved track alias buffer limit exceeded".into(),
                ));
            }
        }

        let truncated_at_fin =
            effective_fin && !waiting_for_alias && (decoded_header.is_none() || !state_buf_empty);
        if effective_fin && !waiting_for_alias {
            self.inbound_uni.remove(&stream_id);
            if protocol_err.is_none() && truncated_at_fin {
                protocol_err = Some(MoqFormatError::ProtocolViolation(
                    "truncated unidirectional data stream".into(),
                ));
            }
            if protocol_err.is_none()
                && let Some(UniStreamHeader::Fetch(fetch_hdr)) = decoded_header
                && self.inbound_fetches.remove(&fetch_hdr.request_id).is_some()
            {
                emitted.push(MoqtSessionEvent::FetchStreamFinished {
                    request_id: fetch_hdr.request_id,
                });
            }
        }

        // Even if the final record was truncated, preceding complete records
        // remain part of an ordered consumer's committed prefix.
        self.pending_events.extend(emitted);
        if let Some(error) = protocol_err {
            self.fail_decode(error, "moq.uni_stream");
        }
    }

    pub fn handle_datagram(&mut self, data: Bytes) {
        if self.closed || !self.setup_completed {
            return;
        }
        match ObjectDatagram::decode_exact(data) {
            Ok(dgram) => {
                if let Some((request_id, track)) = self
                    .inbound_alias_to_track
                    .get(&dgram.track_alias)
                    .and_then(InboundTrack::active)
                {
                    self.pending_events.push(MoqtSessionEvent::InboundObject {
                        request_id,
                        track: track.clone(),
                        track_alias: dgram.track_alias,
                        group_id: dgram.group_id,
                        subgroup_id: SubgroupId(0),
                        object_id: dgram.object_id.unwrap_or(ObjectId(0)),
                        status: dgram.status,
                        properties: dgram.properties,
                        payload: dgram.payload,
                        from_datagram: true,
                    });
                }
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
        if self.closed {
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
            let prio = compute_quic_stream_priority(obj.track, obj.group_id, group_order);
            let hdr = SubgroupHeader {
                track_alias,
                group_id: obj.group_id,
                subgroup_id_mode: SubgroupIdMode::Zero,
                publisher_priority: Some(obj.publisher_priority),
                has_properties: true,
                end_of_group_on_fin: true,
                first_object: obj.object_id.0 == 0,
            };

            let mut init_buf = BytesMut::with_capacity(32 + obj.payload.len());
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

            // Congestion protection: drop oldest unfinished video group before opening a new one
            if obj.track == MoqStandardTrackKind::Video {
                if self.evict_stale_video_groups {
                    while self.active_video_group_order.len()
                        >= self.cfg.max_pending_video_groups.get()
                    {
                        if let Some(oldest_key) = self.active_video_group_order.pop_front()
                            && let Some(stale) = self.outbound_subgroups.remove(&oldest_key)
                        {
                            self.groups_reset_dropped += 1;
                            if let Some(sid) = stale.stream_id {
                                self.uni_stream_to_subgroup.remove(&sid);
                                self.pending_actions.push(MoqtTransportAction::ResetStream {
                                    stream_id: sid,
                                    code: StreamResetErrorCode::DeliveryTimeout,
                                });
                            } else {
                                self.pending_actions.push(
                                    MoqtTransportAction::CancelPendingSubgroup { key: oldest_key },
                                );
                            }
                        }
                    }
                }
                self.active_video_group_order.push_back(key);
            }

            // Catalog groups contain a single independent snapshot -> close stream immediately with FIN
            let fin_immediately = obj.track == MoqStandardTrackKind::Catalog;
            if !fin_immediately {
                self.outbound_subgroups.insert(
                    key,
                    ActiveOutboundSubgroup {
                        track_kind: obj.track,
                        stream_id: None,
                        pending_buf: BytesMut::new(),
                        pending_fin: false,
                        finished: false,
                        previous_object: obj.object_id,
                    },
                );
            }

            self.pending_actions
                .push(MoqtTransportAction::OpenUniDataStream {
                    context: OutboundUniContext::Subgroup {
                        key,
                        track_kind: obj.track,
                        priority: prio,
                    },
                    initial_bytes: init_buf.freeze(),
                    fin: fin_immediately,
                });
            return Ok(true);
        }

        let Some(sub) = self
            .outbound_subgroups
            .get_mut(&key)
            .filter(|s| !s.finished)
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
        let mut obj_buf = BytesMut::with_capacity(24 + obj.payload.len());
        rec.encode_with(&mut ByteWriter::new(&mut obj_buf), true)
            .ctx(MoqProtoError::EncodeObject, |err| {
                object_failure("moq.encode_object", track_alias, obj, err)
            })?;

        if let Some(sid) = sub.stream_id {
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id: sid,
                bytes: obj_buf.freeze(),
                fin: false,
            });
        } else if sub.pending_buf.len().saturating_add(obj_buf.len())
            > super::MAX_QUEUED_STREAM_BYTES
        {
            self.fail_session(SessionErrorCode::InternalError, "subgroup queue full");
            return Ok(false);
        } else {
            sub.pending_buf.extend_from_slice(&obj_buf);
        }
        sub.previous_object = obj.object_id;
        Ok(true)
    }

    /// A SUBSCRIBE alias outlives individual requests. Finish its group even
    /// when the last subscriber cancelled after STOP_SENDING.
    pub fn finish_track_group(&mut self, track: &FullTrackName, group_id: GroupId) {
        if let Some(aliases) = self.egress_track_aliases.get(track).cloned() {
            for (_, alias) in aliases {
                self.finish_subgroup(alias, group_id);
            }
        }
    }

    /// Gracefully finish an open subgroup stream (`FIN` with `END_OF_GROUP` flag set).
    pub fn finish_subgroup(&mut self, track_alias: TrackAlias, group_id: GroupId) {
        let key = OutboundSubgroupKey {
            track_alias,
            group_id,
            subgroup_id: SubgroupId(0),
        };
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

        if sub.track_kind == MoqStandardTrackKind::Video {
            if let Some(sid) = sub.stream_id {
                self.pending_actions.push(MoqtTransportAction::WriteStream {
                    stream_id: sid,
                    bytes: Bytes::new(),
                    fin: true,
                });
            } else {
                sub.pending_fin = true;
            }
        } else if let Some(sid) = sub.stream_id {
            self.uni_stream_to_subgroup.remove(&sid);
            self.outbound_subgroups.remove(&key);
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
        let keys: Vec<(TrackAlias, GroupId)> = self
            .outbound_subgroups
            .keys()
            .map(|k| (k.track_alias, k.group_id))
            .collect();
        for (alias, group_id) in keys {
            self.finish_subgroup(alias, group_id);
        }
    }

    /// Called by the QUIC transport driver once all queued bytes + `FIN` for `stream_id` have been
    /// flushed into `quinn_proto::SendStream`.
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
        let waiting: Vec<(StreamId, bool)> = self
            .inbound_uni
            .iter()
            .filter_map(|(&sid, st)| match st.header {
                Some(UniStreamHeader::Subgroup(sh)) if sh.track_alias == alias => {
                    Some((sid, st.fin_seen))
                }
                _ => None,
            })
            .collect();
        for (sid, fin_seen) in waiting {
            self.handle_uni_stream_data(sid, &[], fin_seen);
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
                let orphaned = self
                    .inbound_alias_to_track
                    .get(&sh.track_alias)
                    .and_then(InboundTrack::active)
                    .is_none()
                    && !self.alias_can_wait(sh.track_alias, st.local_request_end);
                (revoked == Some(sh.track_alias) || orphaned).then_some((sid, st.fin_seen))
            })
            .collect();
        for (sid, fin_seen) in streams {
            self.evict_inbound_uni_stream(sid, fin_seen);
            if self.closed {
                break;
            }
        }
    }

    pub(super) fn evict_inbound_fetch_streams(
        &mut self,
        request_id: moq_formats::primitives::RequestId,
    ) {
        let matching: Vec<(StreamId, bool)> = self
            .inbound_uni
            .iter()
            .filter_map(|(&sid, st)| match st.header {
                Some(UniStreamHeader::Fetch(fh)) if fh.request_id == request_id => {
                    Some((sid, st.fin_seen))
                }
                _ => None,
            })
            .collect();
        for (sid, fin_seen) in matching {
            self.evict_inbound_uni_stream(sid, fin_seen);
            if self.closed {
                break;
            }
        }
    }

    fn evict_inbound_uni_stream(&mut self, stream_id: StreamId, fin_seen: bool) {
        self.inbound_uni.remove(&stream_id);
        if !fin_seen {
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
            if matches!(
                st.header,
                Some(UniStreamHeader::Subgroup(sh))
                    if self.inbound_alias_to_track.get(&sh.track_alias).and_then(InboundTrack::active).is_none()
            ) {
                streams += 1;
                bytes = bytes.saturating_add(st.buf.len());
            }
        }
        (streams, bytes)
    }

    fn remove_outbound_subgroup(&mut self, key: &OutboundSubgroupKey) {
        if let Some(sub) = self.outbound_subgroups.remove(key)
            && let Some(sid) = sub.stream_id
        {
            self.uni_stream_to_subgroup.remove(&sid);
        }
        self.active_video_group_order.retain(|k| k != key);
    }
}

fn compute_quic_stream_priority(
    track: MoqStandardTrackKind,
    group_id: GroupId,
    group_order: GroupOrder,
) -> i32 {
    match track {
        MoqStandardTrackKind::Catalog => super::SUBSCRIBE_REPLY_PRIORITY - 1,
        MoqStandardTrackKind::Audio => 1_000_000,
        MoqStandardTrackKind::Video => {
            let capped = group_id.0.min(500_000) as i32;
            match group_order {
                GroupOrder::Ascending => 500_000 - capped,
                GroupOrder::Default | GroupOrder::Descending => capped,
            }
        }
    }
}
