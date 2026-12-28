//! A standalone FETCH has its own bidi response. A fill belongs to an
//! existing subscription or update and can only fail on its data stream.
use std::time::Instant;

use bytes::{Bytes, BytesMut};
use moq_adapter::egress::{FetchWindow, SubscriptionRange};
use moq_formats::{
    primitives::{
        FullTrackName, GroupId, Location, ObjectId, PublisherPriority, RequestId,
        SubscriberPriority,
    },
    transport::{
        data_streams::{FetchHeader, FetchObjectRecord, FetchRangeKind, FetchStreamState},
        error_codes::{RequestErrorCode, SessionErrorCode, StreamResetErrorCode},
        kvp::{RawKeyValuePair, RawParamValue},
        messages::{
            DEFAULT_MAX_CONTROL_MESSAGE_SIZE, MSG_FETCH, RequestOkMessage, RequestStreamMessage,
        },
        params::{GroupOrder, LocationFilter, MessageParameter, TrackPropertySummary},
    },
};
use wire_codec::{ByteWriter, WireEncode};

use super::{
    FillPosition, InboundFetch, MAX_PENDING_STREAMS, MAX_QUEUED_STREAM_BYTES, MoqtSessionEngine,
    MoqtTransportAction, OutboundUniContext, StreamPriority, deadlines::StreamDeadlines,
};
use crate::errors::{MoqProtoError, MoqProtoResult};

/// The position explicitly encoded by a FETCH record. EOG and EOT refer to
/// the preceding Object and carry no independent location (§11.4.2.2).
pub fn fetch_record_location(record: &FetchObjectRecord) -> Option<Location> {
    match record {
        FetchObjectRecord::Object {
            group_id,
            object_id,
            ..
        } => Some(Location {
            group: *group_id,
            object: *object_id,
        }),
        FetchObjectRecord::EndOfRange { end, .. } => Some(*end),
        FetchObjectRecord::EndOfGroup | FetchObjectRecord::EndOfTrack => None,
    }
}

/// Cross-check a standalone FETCH without Range Filters against its reply
/// (§§3.2, 3.2.2, 9.19.17). The caller feeds wire-validated records in stream
/// order after REQUEST_OK, including any records that arrived before it.
/// Fill has a different owner and does not use this response contract.
pub struct FetchResponseState {
    start: Location,
    end: Location,
    order: GroupOrder,
    largest: Option<Location>,
    largest_pending: bool,
    previous_object: Option<Location>,
}

impl FetchResponseState {
    pub fn try_new(
        filter: LocationFilter,
        order: GroupOrder,
        largest: Option<Location>,
    ) -> MoqProtoResult<Self> {
        // A finite historical request may omit Largest or advertise a
        // newer one. Neither case extends the requested end.
        let bound = largest
            .or(SubscriptionRange::new(filter, None).end())
            .ok_or(MoqProtoError::Protocol(
                "unbounded FETCH response omitted LARGEST_OBJECT",
            ))?;
        let (start, end) = SubscriptionRange::fetch(filter, Some(bound))
            .ok_or(MoqProtoError::Protocol("invalid FETCH response range"))?;
        Ok(Self {
            start,
            end,
            order,
            largest,
            largest_pending: largest == Some(end),
            previous_object: None,
        })
    }

    pub fn bounds(&self) -> (Location, Location) {
        (self.start, self.end)
    }

    pub fn largest_in_range(&self) -> Option<Location> {
        self.largest.filter(|last| *last == self.end)
    }

    pub fn observe(&mut self, record: &FetchObjectRecord) -> MoqProtoResult<()> {
        if let Some(at) = fetch_record_location(record) {
            if !(self.start..=self.end).contains(&at) {
                return Err(MoqProtoError::Protocol(
                    "FETCH record outside requested range",
                ));
            }
            // Crossing into a lower group implicitly closes the first one.
            // An unmarked gap cannot include a known published position.
            if self.largest_pending
                && (at == self.end
                    || (self.order == GroupOrder::Descending && at.group < self.end.group))
            {
                match record {
                    FetchObjectRecord::Object { .. } if at == self.end => {}
                    FetchObjectRecord::EndOfRange { kind, .. }
                        if *kind != FetchRangeKind::NonExistent => {}
                    _ => {
                        return Err(MoqProtoError::Protocol(
                            "FETCH gap contradicts LARGEST_OBJECT",
                        ));
                    }
                }
                self.largest_pending = false;
            }
            self.previous_object = matches!(record, FetchObjectRecord::Object { .. }).then_some(at);
        } else {
            let at = self.previous_object.ok_or(MoqProtoError::Protocol(
                "FETCH end marker must follow an object",
            ))?;
            if (matches!(record, FetchObjectRecord::EndOfTrack) && self.largest != Some(at))
                || self
                    .largest
                    .is_some_and(|last| last.group == at.group && last > at)
            {
                return Err(MoqProtoError::Protocol(
                    "FETCH end marker contradicts LARGEST_OBJECT",
                ));
            }
            self.previous_object = None;
        }
        Ok(())
    }

    /// Only a clean FIN proves a trailing gap. A relay interrupted before
    /// FIN can still mark its unresolved suffix as Unknown or TimedOut.
    pub fn finish(self) -> MoqProtoResult<()> {
        if self.largest_pending {
            return Err(MoqProtoError::Protocol(
                "FETCH stream omitted the advertised largest object",
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct OutboundFetch {
    pub(super) subscription: Option<RequestId>,
    // A later REQUEST_UPDATE cannot change an already accepted Fill (§9.19.15).
    subscriber: SubscriberPriority,
    stage: Stage,
    pub(super) deadlines: StreamDeadlines,
}

struct EncodedFetch {
    bytes: Bytes,
    deadlines: StreamDeadlines,
    first: Option<FirstObject>,
}

struct FirstObject {
    group: GroupId,
    publisher: PublisherPriority,
    order: GroupOrder,
}

/// Absolute latest start times for a relay's already ordered FETCH records
/// (§10.3). An empty vector means no per-record limit. A cached absence at
/// the end of a range can be represented solely by FIN.
#[derive(Debug, Default)]
pub struct FetchDeadlines {
    pub start_by: Vec<Option<Instant>>,
    pub fin_by: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    AwaitingFill,
    Sending,
    ResetAfterHeader(StreamResetErrorCode),
}

enum FetchSource<'a> {
    Media(&'a FetchWindow),
    /// Already in the requested order. A range marker describes a gap
    /// relative to its predecessor, so even a stable sort could change it.
    Relay(&'a [(FetchObjectRecord, Bytes)], FetchDeadlines),
}

fn encode_fetch_ok(
    largest: Option<Location>,
    track_properties: Vec<RawKeyValuePair>,
) -> Result<(&'static str, Bytes), RequestErrorCode> {
    // Each key takes at least one octet. Bound the count and byte strings
    // before the control codec copies them and checks the exact framed size.
    let mut remaining = (DEFAULT_MAX_CONTROL_MESSAGE_SIZE as usize)
        .checked_sub(track_properties.len())
        .ok_or(RequestErrorCode::ExcessiveLoad)?;
    for pair in &track_properties {
        if let RawParamValue::Bytes(value) = &pair.value {
            remaining = remaining
                .checked_sub(value.len())
                .ok_or(RequestErrorCode::ExcessiveLoad)?;
        }
    }
    let summary = TrackPropertySummary::parse(&track_properties)
        .map_err(|_| RequestErrorCode::MalformedTrack)?;
    if summary.malformed {
        return Err(RequestErrorCode::MalformedTrack);
    }
    if !summary.mandatory_types.is_empty() {
        return Err(RequestErrorCode::UnsupportedExtension);
    }
    let ok = RequestStreamMessage::RequestOk(RequestOkMessage {
        parameters: largest
            .map(MessageParameter::LargestObject)
            .into_iter()
            .collect(),
        track_properties,
    });
    let bytes = ok
        .encode_to_bytes()
        .map_err(|_| RequestErrorCode::ExcessiveLoad)?;
    Ok((ok.message_name(), bytes))
}

/// Prepare bytes before committing the response. A valid empty range still
/// sends its header and FIN.
fn encode_fetch(
    request_id: RequestId,
    order: GroupOrder,
    source: FetchSource<'_>,
    budget: usize,
) -> MoqProtoResult<EncodedFetch> {
    let mut first = None;
    let mut deadlines = StreamDeadlines::default();
    let mut data = BytesMut::new();
    let mut writer = ByteWriter::new(&mut data);
    FetchHeader { request_id }.encode(&mut writer)?;
    if writer.len() > budget {
        return Err(MoqProtoError::RequestUnavailable);
    }
    let mut state = FetchStreamState::new(order);
    let mut append = |record: &FetchObjectRecord,
                      raw: Option<&Bytes>,
                      start_by: Option<Instant>|
     -> MoqProtoResult<()> {
        if !deadlines.start_record(writer.len(), start_by) {
            return Err(MoqProtoError::RequestUnavailable);
        }
        let payload_len = match record {
            FetchObjectRecord::Object {
                payload,
                group_id,
                publisher_priority,
                ..
            } => {
                // A FETCH can start with a range marker. Use the first
                // schedulable object in actual wire order, including DESC.
                first.get_or_insert(FirstObject {
                    group: *group_id,
                    publisher: *publisher_priority,
                    order,
                });
                payload.len()
            }
            _ => 0,
        };
        // Charge the large slices before copying them, then check the
        // actual delta-coded header and property lengths as well.
        if payload_len.saturating_add(raw.map_or(0, Bytes::len)) > budget - writer.len() {
            return Err(MoqProtoError::RequestUnavailable);
        }
        match raw {
            Some(properties) => state.encode_opaque(record, &mut writer, properties)?,
            None => state.encode(record, &mut writer)?,
        }
        if writer.len() > budget {
            return Err(MoqProtoError::RequestUnavailable);
        }
        Ok(())
    };
    match source {
        FetchSource::Media(window) => {
            append_window(order, window, |record| append(&record, None, None))?
        }
        FetchSource::Relay(records, limits) => {
            if !limits.start_by.is_empty() && limits.start_by.len() != records.len() {
                return Err(MoqProtoError::RequestUnavailable);
            }
            for (i, (record, raw)) in records.iter().enumerate() {
                append(record, Some(raw), limits.start_by.get(i).copied().flatten())?;
            }
            deadlines.fin = limits.fin_by;
        }
    }
    Ok(EncodedFetch {
        bytes: data.freeze(),
        deadlines,
        first,
    })
}

/// Media windows are stored in ascending order. Descending order reverses
/// groups, never objects within a group.
fn append_window(
    order: GroupOrder,
    window: &FetchWindow,
    mut append: impl FnMut(FetchObjectRecord) -> MoqProtoResult<()>,
) -> MoqProtoResult<()> {
    let gone = |end| FetchObjectRecord::EndOfRange {
        kind: FetchRangeKind::Gone,
        end,
    };
    if order == GroupOrder::Ascending
        && let Some((_, end)) = window.gone()
    {
        append(gone(end))?;
    }
    let mut groups = window.objects().chunk_by(|a, b| a.group_id == b.group_id);
    let ordered = std::iter::from_fn(|| match order {
        GroupOrder::Ascending => groups.next(),
        GroupOrder::Descending => groups.next_back(),
    });
    for group in ordered {
        let last = group.last().expect("chunk_by yields nonempty groups");
        // Even when groups descend, the evicted prefix of a partially
        // retained group precedes its first available object (§3.2.2).
        if order == GroupOrder::Descending
            && let Some((_, end)) = window.gone()
            && end.group == last.group_id
        {
            append(gone(end))?;
        }
        for object in group {
            append(FetchObjectRecord::Object {
                group_id: object.group_id,
                subgroup_id: Some(moq_adapter::egress::PackagedMoqObject::SUBGROUP_ID),
                object_id: object.object_id,
                publisher_priority: object.publisher_priority,
                properties: object.properties.clone(),
                payload: object.payload.clone(),
            })?;
        }
        if Some(last.location()) == window.track_end() {
            append(FetchObjectRecord::EndOfTrack)?;
        } else if window.ends_group(last.group_id) {
            append(FetchObjectRecord::EndOfGroup)?;
        }
    }
    if order == GroupOrder::Descending
        && let Some((start, end)) = window.gone()
    {
        let retained_tail = window
            .objects()
            .first()
            .is_some_and(|o| o.group_id == end.group);
        if !retained_tail {
            append(gone(end))?;
        }
        if start.group < end.group {
            // Split the known non-existent suffix from earlier evictions.
            if let Some(limit) = window.absent_tail() {
                append(FetchObjectRecord::EndOfRange {
                    kind: FetchRangeKind::NonExistent,
                    end: limit,
                })?;
            }
            append(gone(Location {
                group: start.group,
                object: ObjectId(u64::MAX),
            }))?;
        }
    }
    Ok(())
}

impl MoqtSessionEngine {
    pub(super) fn register_fetch(
        &mut self,
        id: RequestId,
        track: FullTrackName,
        subscription: Option<RequestId>,
        order: Option<GroupOrder>,
    ) -> MoqProtoResult<()> {
        if self.inbound_fetches.len() >= MAX_PENDING_STREAMS
            || self.inbound_fetches.contains_key(&id)
        {
            return Err(MoqProtoError::RequestUnavailable);
        }
        self.inbound_fetches.insert(
            id,
            InboundFetch {
                track,
                subscription,
                state: order.map(FetchStreamState::new),
                deferred_reads: Vec::new(),
                stream_id: None,
            },
        );
        Ok(())
    }

    pub(super) fn expect_outbound_fill(
        &mut self,
        subscription: RequestId,
        id: RequestId,
        subscriber: SubscriberPriority,
    ) {
        if self.outbound_fetches.len() >= MAX_PENDING_STREAMS {
            return self.fail_session(
                SessionErrorCode::InternalError,
                "pending fill capacity exhausted",
            );
        }
        self.outbound_fetches.insert(
            id,
            OutboundFetch {
                subscription: Some(subscription),
                subscriber,
                stage: Stage::AwaitingFill,
                deadlines: StreamDeadlines::default(),
            },
        );
    }

    pub fn fulfill_fetch(
        &mut self,
        id: RequestId,
        order: GroupOrder,
        largest: Option<Location>,
        track_properties: Vec<RawKeyValuePair>,
        window: &FetchWindow,
    ) -> bool {
        self.respond_fetch(
            id,
            order,
            largest,
            track_properties,
            FetchSource::Media(window),
        )
    }

    /// Send a complete, authorized FETCH selection in wire order (§§3.2, 7.9).
    /// Each record carries its original property body without the length prefix.
    /// Indicators have an empty body. The caller resolves the requested range
    /// and whether it includes the largest object before offering the batch.
    pub fn accept_object_fetch(
        &mut self,
        id: RequestId,
        order: GroupOrder,
        largest: Option<Location>,
        track_properties: Vec<RawKeyValuePair>,
        records: &[(FetchObjectRecord, Bytes)],
        deadlines: FetchDeadlines,
    ) -> bool {
        self.respond_fetch(
            id,
            order,
            largest,
            track_properties,
            FetchSource::Relay(records, deadlines),
        )
    }

    fn respond_fetch(
        &mut self,
        id: RequestId,
        order: GroupOrder,
        largest: Option<Location>,
        track_properties: Vec<RawKeyValuePair>,
        source: FetchSource<'_>,
    ) -> bool {
        let Some(sid) = self.pending_peer_stream(id, MSG_FETCH) else {
            return false;
        };
        if self.outbound_fetches.len() >= MAX_PENDING_STREAMS {
            self.reject_request(
                id,
                RequestErrorCode::ExcessiveLoad,
                "too many pending fetches",
            );
            return false;
        }
        let (name, ok) = match encode_fetch_ok(largest, track_properties) {
            Ok(response) => response,
            Err(code) => {
                self.reject_request(id, code, "cannot encode FETCH response");
                return false;
            }
        };
        let budget = self.fetch_byte_budget().saturating_sub(ok.len());
        let EncodedFetch {
            bytes,
            deadlines,
            first,
        } = match encode_fetch(id, order, source, budget) {
            Ok(bytes) => bytes,
            Err(error) => {
                let code = match error {
                    MoqProtoError::RequestUnavailable => RequestErrorCode::ExcessiveLoad,
                    _ => RequestErrorCode::InternalError,
                };
                self.reject_request(id, code, "cannot encode requested objects");
                return false;
            }
        };
        // §3.2.4 keeps the request stream cancellable while the data
        // stream is queued or in flight, including after an initiator FIN.
        if !self.write_encoded_response(sid, name, ok, false) {
            return false;
        }
        self.establish_peer_stream(sid);
        self.outbound_fetches.insert(
            id,
            OutboundFetch {
                subscription: None,
                subscriber: self.peer_req_streams[&sid].fetch_priority,
                stage: Stage::Sending,
                deadlines,
            },
        );
        self.queue_fetch_stream(id, bytes, true, first);
        true
    }

    pub fn fulfill_fill(&mut self, id: RequestId, order: GroupOrder, window: &FetchWindow) -> bool {
        self.respond_fill(id, order, FetchSource::Media(window))
    }

    /// Deliver a previously accepted subscription or update's fill. A failed
    /// batch resets only the fill after its FETCH_HEADER (§3.4.1).
    pub fn fulfill_object_fill(
        &mut self,
        id: RequestId,
        order: GroupOrder,
        records: &[(FetchObjectRecord, Bytes)],
        deadlines: FetchDeadlines,
    ) -> bool {
        self.respond_fill(id, order, FetchSource::Relay(records, deadlines))
    }

    fn respond_fill(&mut self, id: RequestId, order: GroupOrder, source: FetchSource<'_>) -> bool {
        if !self
            .outbound_fetches
            .get(&id)
            .is_some_and(|f| f.stage == Stage::AwaitingFill)
        {
            return false;
        }
        match encode_fetch(id, order, source, self.fetch_byte_budget()) {
            Ok(EncodedFetch {
                bytes,
                deadlines,
                first,
            }) => {
                let fetch = self.outbound_fetches.get_mut(&id).expect("registered fill");
                fetch.stage = Stage::Sending;
                fetch.deadlines = deadlines;
                self.queue_fetch_stream(id, bytes, true, first);
                true
            }
            Err(_) => {
                self.abort_fill(id);
                false
            }
        }
    }

    /// Several requests may finish before the next driver poll. Reserve only
    /// the remaining stream bytes so their batches cannot each claim the limit.
    fn fetch_byte_budget(&self) -> usize {
        self.pending_actions
            .iter()
            .filter_map(|action| match action {
                MoqtTransportAction::OpenBiRequestStream { initial_bytes, .. }
                | MoqtTransportAction::OpenUniDataStream { initial_bytes, .. } => {
                    Some(initial_bytes.len())
                }
                MoqtTransportAction::WriteStream { bytes, .. } => Some(bytes.len()),
                _ => None,
            })
            .chain(self.pending_subgroup_bytes())
            .fold(MAX_QUEUED_STREAM_BYTES, usize::saturating_sub)
    }

    /// A subscription can end while a relay is still waiting for upstream
    /// history. Account for those promised fills before fixing the stream
    /// count in PUBLISH_DONE. Already queued or opened streams drain normally.
    pub(super) fn abort_pending_fills(&mut self, subscription: RequestId) {
        let pending: Vec<_> = self
            .outbound_fetches
            .iter()
            .filter_map(|(&id, fetch)| {
                (fetch.subscription == Some(subscription) && fetch.stage == Stage::AwaitingFill)
                    .then_some(id)
            })
            .collect();
        for id in pending {
            self.abort_fill(id);
        }
    }

    /// §3.4.1. When no media can be supplied, the subscriber still needs
    /// the FETCH_HEADER to attribute the reset to this particular fill.
    pub fn abort_fill(&mut self, id: RequestId) {
        if self
            .outbound_fetches
            .get(&id)
            .is_some_and(|f| f.stage == Stage::AwaitingFill)
        {
            self.fail_fetch(id, StreamResetErrorCode::InternalError);
        }
    }

    /// Includes data handed to QUIC until FIN acknowledgement, STOP or reset.
    pub fn has_outbound_fetch(&self, id: RequestId) -> bool {
        self.outbound_fetches.contains_key(&id)
    }

    /// §12.1 requires a reset even after a downstream FETCH or Fill was
    /// accepted. The relay identifies the exact affected request.
    pub fn fail_malformed_fetch(&mut self, id: RequestId) {
        self.fail_fetch(id, StreamResetErrorCode::MalformedTrack);
    }

    pub(crate) fn fetch_reset_code(&self, id: RequestId) -> Option<StreamResetErrorCode> {
        match self.outbound_fetches.get(&id)?.stage {
            Stage::ResetAfterHeader(code) => Some(code),
            _ => None,
        }
    }

    pub(super) fn expire_fetches(&mut self) {
        let expired: Vec<_> = self
            .outbound_fetches
            .iter()
            .filter_map(|(&id, f)| {
                f.deadlines
                    .next()
                    .is_some_and(|at| at <= self.now)
                    .then_some(id)
            })
            .collect();
        for id in expired {
            // Neither a stale object nor a clean FIN can replace the promised
            // response. Preserve the FETCH_HEADER so the peer can identify it.
            self.fail_fetch(id, StreamResetErrorCode::InternalError);
        }
    }

    pub(crate) fn writable_fetch(&self, id: RequestId, now: Instant) -> bool {
        self.outbound_fetches.get(&id).is_some_and(|f| {
            f.stage == Stage::Sending && f.deadlines.next().is_none_or(|at| at > now)
        })
    }

    pub(crate) fn set_fetch_prefix(&mut self, id: RequestId, len: usize) {
        if let Some(f) = self.outbound_fetches.get_mut(&id) {
            f.deadlines.set_prefix(len);
        }
    }

    pub(crate) fn accepted_fetch_bytes(&mut self, id: RequestId, len: usize) {
        if let Some(f) = self.outbound_fetches.get_mut(&id) {
            f.deadlines.written(len);
        }
    }

    pub(crate) fn accepted_fetch_fin(&mut self, id: RequestId) {
        if let Some(f) = self.outbound_fetches.get_mut(&id) {
            f.deadlines.fin = None;
        }
    }

    fn fail_fetch(&mut self, id: RequestId, code: StreamResetErrorCode) {
        let Some(fetch) = self.outbound_fetches.get_mut(&id) else {
            return;
        };
        let previous = fetch.stage;
        if matches!(previous, Stage::ResetAfterHeader(_)) {
            return;
        }
        fetch.stage = Stage::ResetAfterHeader(code);
        fetch.deadlines = StreamDeadlines::default();
        let pending = self.pending_actions.iter_mut().find(|action| {
            matches!(action,
            MoqtTransportAction::OpenUniDataStream {
                context: OutboundUniContext::Fetch { request_id, .. }, ..
            } if *request_id == id)
        });
        if previous == Stage::Sending && pending.is_none() {
            self.pending_actions
                .push(MoqtTransportAction::FailFetch { request_id: id });
            return;
        }
        let Ok(header) = (FetchHeader { request_id: id }).encode_to_bytes() else {
            return self.fail_session(
                SessionErrorCode::InternalError,
                "cannot encode fetch header",
            );
        };
        if let Some(MoqtTransportAction::OpenUniDataStream {
            initial_bytes, fin, ..
        }) = pending
        {
            *initial_bytes = header;
            *fin = false;
        } else {
            self.queue_fetch_stream(id, header, false, None);
        }
    }

    fn queue_fetch_stream(
        &mut self,
        request_id: RequestId,
        initial_bytes: Bytes,
        fin: bool,
        first: Option<FirstObject>,
    ) {
        let fetch = &self.outbound_fetches[&request_id];
        let priority = StreamPriority {
            subscriber: fetch.subscriber,
            publisher: first
                .as_ref()
                .map(|object| object.publisher)
                .unwrap_or_default(),
            order: first
                .as_ref()
                .map(|object| object.order)
                .unwrap_or_default(),
        };
        let fill = fetch
            .subscription
            .and_then(|id| self.subscriptions.get(&id)?.alias())
            .zip(first)
            .map(|(track_alias, object)| FillPosition {
                track_alias,
                group_id: object.group,
            });
        self.pending_actions
            .push(MoqtTransportAction::OpenUniDataStream {
                context: OutboundUniContext::Fetch {
                    request_id,
                    priority,
                    fill,
                },
                initial_bytes,
                fin,
            });
    }

    pub(super) fn cancel_outbound_fetch(&mut self, request_id: RequestId) {
        let Some(fetch) = self.outbound_fetches.remove(&request_id) else {
            return;
        };
        let before = self.pending_actions.len();
        self.pending_actions.retain(|action| {
            !matches!(action,
                MoqtTransportAction::OpenUniDataStream {
                    context: OutboundUniContext::Fetch { request_id: id, .. }, ..
                } if *id == request_id
            )
        });
        if fetch.stage != Stage::AwaitingFill && self.pending_actions.len() == before {
            self.pending_actions
                .push(MoqtTransportAction::CancelFetch { request_id });
        }
    }

    /// A peer STOP on a standalone data stream cancels the request too.
    /// A Fill has an independent lifetime and leaves the parent open.
    pub(crate) fn notify_fetch_stopped(&mut self, id: RequestId) {
        if let Some(fetch) = self.outbound_fetches.remove(&id)
            && fetch.subscription.is_none()
            && let Some(&sid) = self.peer_req_id_to_stream.get(&id)
        {
            self.cancel_peer_stream(sid);
        }
    }

    pub(crate) fn notify_fetch_finished(&mut self, id: RequestId) {
        if let Some(fetch) = self.outbound_fetches.remove(&id)
            && fetch.subscription.is_none()
            && let Some(&sid) = self.peer_req_id_to_stream.get(&id)
        {
            self.send_fin(sid);
            self.finish_peer_request(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use moq_adapter::egress::{MoqEgressEngine, MoqStandardTrackKind};
    use moq_formats::{primitives::GroupId, transport::data_streams::UniStreamHeader};
    use wire_codec::{ByteReader, WireDecode};

    use super::*;

    #[test]
    fn relay_budget_charges_header_properties_payload_and_range_indicators() {
        let records = [
            (
                FetchObjectRecord::Object {
                    group_id: GroupId(0),
                    object_id: ObjectId(0),
                    subgroup_id: None,
                    publisher_priority: Default::default(),
                    properties: vec![],
                    payload: Bytes::from_static(b"payload"),
                },
                Bytes::from_static(&[0x80, 0x60, 0x80, 6]),
            ),
            (FetchObjectRecord::EndOfGroup, Bytes::new()),
        ];
        let encode = |budget| {
            encode_fetch(
                RequestId(u64::MAX),
                GroupOrder::Ascending,
                FetchSource::Relay(&records, FetchDeadlines::default()),
                budget,
            )
            .map(|encoded| encoded.bytes)
        };
        let wire = encode(MAX_QUEUED_STREAM_BYTES).unwrap();
        for budget in 0..wire.len() {
            assert!(matches!(
                encode(budget),
                Err(MoqProtoError::RequestUnavailable)
            ));
        }
        assert_eq!(encode(wire.len()).unwrap(), wire);
    }

    #[test]
    fn descending_gone_never_expands_a_finite_last_group() {
        let publisher = MoqEgressEngine::with_initial_group(2, GroupId(9));
        let last = Location {
            group: GroupId(5),
            object: ObjectId(3),
        };
        let window = publisher.fetch_window(MoqStandardTrackKind::Video, Location::ZERO, last);
        let EncodedFetch { bytes: wire, .. } = encode_fetch(
            RequestId(2),
            GroupOrder::Descending,
            FetchSource::Media(&window),
            MAX_QUEUED_STREAM_BYTES,
        )
        .unwrap();
        let mut reader = ByteReader::new(wire);
        assert_eq!(
            UniStreamHeader::decode(&mut reader).unwrap(),
            UniStreamHeader::Fetch(FetchHeader {
                request_id: RequestId(2)
            })
        );
        let mut body = BytesMut::from(reader.read_remaining_bytes().as_ref());
        let mut state = FetchStreamState::new(GroupOrder::Descending);
        for end in [
            last,
            Location {
                group: GroupId(0),
                object: ObjectId(u64::MAX),
            },
        ] {
            assert_eq!(
                state.try_decode(&mut body).unwrap(),
                Some(FetchObjectRecord::EndOfRange {
                    kind: FetchRangeKind::Gone,
                    end
                })
            );
        }
        assert!(body.is_empty());
    }
}
