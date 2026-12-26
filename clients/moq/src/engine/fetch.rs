//! A FETCH stream belongs either to its own request or to the SUBSCRIBE /
//! REQUEST_UPDATE that asked for a fill. Stream FIN, the reply and the catalog
//! all travel independently. No record is decoded until its owner is ready.
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use client_utils::tap::{TapUnitId, WireTap};
use moq_adapter::egress::SubscriptionRange;
use moq_formats::{
    loc::LocProperty,
    primitives::{FullTrackName, Location, RequestId, SubgroupId, SubscriberPriority, TrackAlias},
    transport::{
        data_streams::{FetchObjectRecord, FetchRangeKind, ObjectStatus},
        kvp::RawKeyValuePair,
        params::{GroupOrder, LocationFilter, MessageParameter},
    },
};
use moq_proto::errors::{MoqProtoError, MoqProtoResult};
use tokio_util::bytes::Bytes;

use super::{
    FetchedMoqObject, MoqClientEngine, MoqClientEngineEvent, MoqFetchBatch, MoqSessionMode,
    ObjectFailure, ReceivedObject,
};

const MAX_HISTORY_RECORDS: usize = 4096;
const MAX_HISTORY_BYTES: usize = 64 * 1024 * 1024;

pub(super) fn fill_parameter(
    filter: LocationFilter,
    order: Option<GroupOrder>,
) -> MessageParameter {
    let mut nested = vec![MessageParameter::LocationFilter(filter)];
    if let Some(order) = order {
        nested.push(MessageParameter::GroupOrder(order));
    }
    MessageParameter::FillParameters(nested)
}

#[derive(Clone, Copy, PartialEq)]
enum ReadKind {
    History { needs_catalog: bool },
    Fill { subscription: RequestId },
}

struct Record {
    record: FetchObjectRecord,
    unit_id: Option<TapUnitId>,
    bytes: usize,
}

pub(super) struct LiveObject {
    pub(super) alias: TrackAlias,
    pub(super) location: Location,
    pub(super) subgroup: Option<SubgroupId>,
    pub(super) properties: Vec<LocProperty>,
    pub(super) payload: Bytes,
    pub(super) unit_id: Option<TapUnitId>,
    pub(super) property_bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamEnd {
    Receiving,
    Finished,
    // A reset can precede REQUEST_OK. Do not release update credit or
    // forget the response deadline along with the discarded stream.
    Aborted,
}

struct FetchRequest {
    track: FullTrackName,
    kind: ReadKind,
    filter: LocationFilter,
    // An accepted fill has a closed range ending no later than the snapshot.
    accepted: Option<SubscriptionRange>,
    deadline: Instant,
    early: Vec<Record>,
    bytes: usize,
    stream: StreamEnd,
}

impl FetchRequest {
    fn new(
        track: FullTrackName,
        kind: ReadKind,
        filter: LocationFilter,
        deadline: Instant,
    ) -> Self {
        Self {
            track,
            kind,
            filter,
            accepted: None,
            deadline,
            early: Vec::new(),
            bytes: 0,
            stream: StreamEnd::Receiving,
        }
    }
}

#[derive(Default)]
struct LiveTail {
    objects: Vec<LiveObject>,
    bytes: usize,
}

pub(super) struct Fetches {
    response_timeout: Duration,
    requests: HashMap<RequestId, FetchRequest>,
    // Held once per subscription, even with several simultaneous fills.
    held: HashMap<RequestId, LiveTail>,
    pub(super) batch: Option<MoqFetchBatch>,
    batch_bytes: usize,
}

impl Fetches {
    pub(super) fn new(response_timeout: Duration) -> Self {
        Self {
            response_timeout,
            requests: HashMap::new(),
            held: HashMap::new(),
            batch: None,
            batch_bytes: 0,
        }
    }

    pub(super) fn pending(&self) -> bool {
        !self.requests.is_empty() || !self.held.is_empty()
    }

    pub(super) fn awaiting_response(&self) -> bool {
        self.requests
            .values()
            .any(|request| request.accepted.is_none())
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.requests.values().map(|request| request.deadline).min()
    }

    pub(super) fn required_deadline(&self) -> Option<Instant> {
        self.requests
            .values()
            .filter(|request| {
                request.accepted.is_none() || matches!(request.kind, ReadKind::History { .. })
            })
            .map(|request| request.deadline)
            .min()
    }

    pub(super) fn check_capacity(&self) -> MoqProtoResult<()> {
        if self.requests.len() >= super::MAX_PENDING_FILLS {
            return Err(MoqProtoError::Protocol("too many outstanding fills"));
        }
        Ok(())
    }

    pub(super) fn open_fill(
        &mut self,
        id: RequestId,
        subscription: RequestId,
        track: FullTrackName,
        filter: LocationFilter,
        deadline: Instant,
    ) {
        self.requests.insert(
            id,
            FetchRequest::new(track, ReadKind::Fill { subscription }, filter, deadline),
        );
    }

    pub(super) fn remove(&mut self, id: RequestId) -> bool {
        self.requests.remove(&id).is_some()
    }

    pub(super) fn retire(&mut self, subscription: RequestId) {
        self.held.remove(&subscription);
        self.requests
            .retain(|_, request| request.kind != ReadKind::Fill { subscription });
    }

    pub(super) fn begin_replay(&mut self, subscription: RequestId) {
        self.held.entry(subscription).or_default();
    }

    fn has_fill(&self, subscription: RequestId) -> bool {
        self.requests.values().any(|request| {
            request.kind == ReadKind::Fill { subscription } && request.stream != StreamEnd::Aborted
        })
    }

    pub(super) fn catalog_pending(&self, catalog: &FullTrackName) -> bool {
        self.requests.values().any(|request| {
            matches!(request.kind, ReadKind::Fill { .. })
                && request.stream != StreamEnd::Aborted
                && &request.track == catalog
        })
    }

    fn can_hold(&self, size: usize) -> bool {
        let mut bytes = size;
        let mut objects = 1;
        for request in self.requests.values() {
            bytes = bytes.saturating_add(request.bytes);
            objects += request.early.len();
        }
        for tail in self.held.values() {
            bytes = bytes.saturating_add(tail.bytes);
            objects += tail.objects.len();
        }
        bytes <= super::MAX_PENDING_ACCEPT_BYTES && objects <= super::MAX_PENDING_ACCEPT_EVENTS
    }

    pub(super) fn charge_history(&mut self, bytes: usize) -> bool {
        if let Some(batch) = &self.batch {
            if batch.objects.len() + batch.frame_prefix.len() >= MAX_HISTORY_RECORDS
                || self.batch_bytes.saturating_add(bytes) > MAX_HISTORY_BYTES
            {
                return false;
            }
            self.batch_bytes += bytes;
        }
        true
    }
}

impl<T: WireTap> MoqClientEngine<T> {
    pub(super) fn start_fetch(&mut self, now: Instant) -> MoqProtoResult<()> {
        let MoqSessionMode::PullFetch {
            track_name,
            filter,
            group_order,
        } = self.mode.clone()
        else {
            return Ok(());
        };
        let track = FullTrackName::new(self.namespace.clone(), track_name);
        let needs_catalog = !self.catalog.is_catalog(&track);
        if needs_catalog {
            self.subscribe_catalog(now)?;
        }
        let deadline = now
            .checked_add(self.fetches.response_timeout)
            .ok_or(MoqProtoError::TimeoutOverflow("FETCH"))?;
        let params = self.auth_params_for(&track);
        let id = self
            .driver
            .moqt_mut()
            .ok_or(MoqProtoError::Protocol("MOQT session unavailable"))?
            .send_fetch(
                track.clone(),
                filter,
                SubscriberPriority(128),
                group_order,
                params,
            )?;
        self.fetches.requests.insert(
            id,
            FetchRequest::new(track, ReadKind::History { needs_catalog }, filter, deadline),
        );
        self.fetches.batch = Some(MoqFetchBatch {
            objects: Vec::new(),
            frame_prefix: Vec::new(),
            decode_result: Ok(()),
            bytes_received: 0,
            bytes_sent: 0,
        });
        Ok(())
    }

    /// Request an independent fill on the selected subscription's stream.
    pub fn request_fill(
        &mut self,
        now: Instant,
        track: &FullTrackName,
        filter: LocationFilter,
        order: Option<GroupOrder>,
    ) -> Option<RequestId> {
        if !self.check_pull_deadlines(now) {
            return None;
        }
        let Some((subscription, ..)) = self.catalog.active(track) else {
            self.fail_protocol("fill requires an active subscription for the full track name");
            return None;
        };
        let result = (|| {
            self.fetches.check_capacity()?;
            let deadline = now
                .checked_add(self.fetches.response_timeout)
                .ok_or(MoqProtoError::TimeoutOverflow("fill"))?;
            let mut params = self.auth_params_for(track);
            params.push(fill_parameter(filter, order));
            let Some(id) = self
                .driver
                .moqt_mut()
                .ok_or(MoqProtoError::Protocol("MOQT session unavailable"))?
                .send_request_update(subscription, params)?
            else {
                return Ok(None);
            };
            self.fetches
                .open_fill(id, subscription, track.clone(), filter, deadline);
            Ok(Some(id))
        })();
        match result {
            Ok(None) => None,
            Ok(Some(id)) => {
                self.drive(now);
                Some(id)
            }
            Err(error) => {
                self.fail_protocol_error(error);
                None
            }
        }
    }

    /// A missing REQUEST_OK is an admission failure. After the reply,
    /// STOP_SENDING belongs only to the independently identifiable fill.
    pub(super) fn expire_accepted_fills(&mut self, now: Instant) {
        let expired: Vec<_> = self
            .fetches
            .requests
            .iter()
            .filter_map(|(&id, request)| {
                let ReadKind::Fill { subscription } = request.kind else {
                    return None;
                };
                (request.accepted.is_some() && now >= request.deadline)
                    .then_some((id, subscription))
            })
            .collect();
        for (id, subscription) in expired {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.cancel_fill(id);
            }
            self.abort_fill(now, id, subscription);
        }
    }

    pub(super) fn end_fills(&mut self, now: Instant, subscription: RequestId) {
        let ids: Vec<_> = self
            .fetches
            .requests
            .iter()
            .filter_map(|(&id, request)| {
                (request.kind == ReadKind::Fill { subscription }).then_some(id)
            })
            .collect();
        for id in ids {
            self.abort_fill(now, id, subscription);
        }
    }

    pub(super) fn cancel_all_fetches(&mut self) {
        self.fetches.held.clear();
        for (id, request) in self.fetches.requests.drain() {
            if matches!(request.kind, ReadKind::History { .. })
                && let Some(moqt) = self.driver.moqt_mut()
            {
                moqt.cancel_request(id);
            }
        }
        self.fetches.batch = None;
    }

    pub(super) fn on_inbound_fetch_object(
        &mut self,
        now: Instant,
        id: RequestId,
        track: FullTrackName,
        record: FetchObjectRecord,
        raw_properties: Bytes,
    ) {
        let Some(request) = self.fetches.requests.get(&id) else {
            return;
        };
        if request.track != track || request.stream != StreamEnd::Receiving {
            self.fail_protocol("unexpected FETCH object");
            return;
        }
        let mut bytes = size_of::<Record>().saturating_add(track.encoded_len());
        let unit_id = if let FetchObjectRecord::Object {
            group_id,
            subgroup_id,
            object_id,
            properties,
            payload,
            ..
        } = &record
        {
            bytes = bytes
                .saturating_add(payload.len())
                .saturating_add(raw_properties.len())
                .saturating_add(size_of_val(properties.as_slice()));
            self.tap_received(
                now,
                &track,
                id,
                None,
                Location {
                    group: *group_id,
                    object: *object_id,
                },
                *subgroup_id,
                ObjectStatus::Normal,
                raw_properties,
                payload,
            )
        } else {
            None
        };
        let ready = self.ready_read(id);
        let Some(request) = self.fetches.requests.get_mut(&id) else {
            return;
        };
        if request.accepted.is_some() {
            let Some(deadline) = now.checked_add(self.fetches.response_timeout) else {
                self.fail_protocol_error(MoqProtoError::TimeoutOverflow("FETCH progress"));
                return;
            };
            request.deadline = deadline;
        }
        let entry = Record {
            record,
            unit_id,
            bytes,
        };
        if let Some((range, standalone)) = ready {
            // The response and catalog have committed. Only data that really
            // has to wait competes with the live tail for the early-data budget.
            self.decode_record(now, id, &track, range, standalone, entry);
        } else if self.fetches.can_hold(bytes) {
            let request = self.fetches.requests.get_mut(&id).expect("known read");
            request.bytes += bytes;
            request.early.push(entry);
        } else {
            self.fail_protocol("pending FETCH and live object limit exceeded");
        }
    }

    pub(super) fn accept_fetch(
        &mut self,
        now: Instant,
        id: RequestId,
        largest: Option<Location>,
        properties: &[RawKeyValuePair],
    ) {
        let Some(request) = self.fetches.requests.get(&id) else {
            return;
        };
        if !matches!(request.kind, ReadKind::History { .. }) {
            self.fail_protocol("FETCH response for a fill");
            return;
        }
        let track = request.track.clone();
        let range = match largest {
            Some(_) => {
                let Some((start, end)) = SubscriptionRange::fetch(request.filter, largest) else {
                    self.fail_protocol("invalid FETCH response range");
                    return;
                };
                SubscriptionRange::new(LocationFilter::AbsoluteRange { start, end }, None)
            }
            // §3.2 permits omission only when the request itself bounds the end.
            None if matches!(
                request.filter,
                LocationFilter::AbsoluteRange { .. } | LocationFilter::AbsoluteGroupRange { .. }
            ) =>
            {
                SubscriptionRange::new(request.filter, None)
            }
            None => {
                self.fail_protocol("unbounded FETCH response omitted LARGEST_OBJECT");
                return;
            }
        };
        if self
            .apply_track_properties(now, &track, id, properties)
            .is_some()
        {
            self.confirm_read(now, id, range);
        }
    }

    pub(super) fn accept_fill(
        &mut self,
        now: Instant,
        subscription: RequestId,
        id: RequestId,
        largest: Option<Location>,
    ) {
        let Some(request) = self.fetches.requests.get(&id) else {
            return;
        };
        if request.kind != (ReadKind::Fill { subscription }) {
            self.fail_protocol("misassociated fill response");
            return;
        }
        if request.stream == StreamEnd::Aborted {
            self.complete_read(now, id);
            return;
        }
        let Some((start, end)) = SubscriptionRange::fill(request.filter, largest) else {
            // No stream is opened for an empty fill. Discard any unconfirmed
            // data and let the live subscription proceed immediately.
            self.complete_read(now, id);
            return;
        };
        self.confirm_read(
            now,
            id,
            SubscriptionRange::new(LocationFilter::AbsoluteRange { start, end }, None),
        );
    }

    fn confirm_read(&mut self, now: Instant, id: RequestId, range: SubscriptionRange) {
        let Some(deadline) = now.checked_add(self.fetches.response_timeout) else {
            self.fail_protocol_error(MoqProtoError::TimeoutOverflow("FETCH completion"));
            return;
        };
        if let Some(request) = self.fetches.requests.get_mut(&id) {
            request.accepted = Some(range);
            request.deadline = deadline;
            self.advance_fetch(now, id);
        }
    }

    pub(super) fn finish_fetch(&mut self, now: Instant, id: RequestId) {
        if let Some(request) = self.fetches.requests.get_mut(&id) {
            request.stream = StreamEnd::Finished;
            self.advance_fetch(now, id);
        }
    }

    pub(super) fn abort_fill(&mut self, now: Instant, id: RequestId, subscription: RequestId) {
        let Some(request) = self.fetches.requests.get_mut(&id) else {
            return;
        };
        if request.kind != (ReadKind::Fill { subscription }) || request.stream == StreamEnd::Aborted
        {
            return;
        }
        self.pending_events.push(MoqClientEngineEvent::FillAborted {
            request_id: id,
            subscription,
        });
        if request.accepted.is_some() {
            self.complete_read(now, id);
        } else {
            request.early.clear();
            request.bytes = 0;
            request.stream = StreamEnd::Aborted;
            let track = request.track.clone();
            self.release_live(now, subscription, &track);
        }
    }

    pub(super) fn fetch_catalog_ready(&mut self, now: Instant) {
        if let Some((&id, _)) = self
            .fetches
            .requests
            .iter()
            .find(|(_, r)| matches!(r.kind, ReadKind::History { .. }))
        {
            self.advance_fetch(now, id);
        }
    }

    fn ready_read(&self, id: RequestId) -> Option<(SubscriptionRange, bool)> {
        let request = self.fetches.requests.get(&id)?;
        let range = request.accepted?;
        if matches!(
            request.kind,
            ReadKind::History {
                needs_catalog: true
            }
        ) && (self.ingest.catalog().is_none() || self.catalog_fill_pending())
        {
            return None;
        }
        Some((range, matches!(request.kind, ReadKind::History { .. })))
    }

    fn advance_fetch(&mut self, now: Instant, id: RequestId) {
        let Some((range, standalone)) = self.ready_read(id) else {
            return;
        };
        let request = self.fetches.requests.get_mut(&id).expect("known read");
        let track = request.track.clone();
        let finished = request.stream == StreamEnd::Finished;
        request.bytes = 0;
        for entry in std::mem::take(&mut request.early) {
            if self.protocol_failure.is_some() {
                return;
            }
            self.decode_record(now, id, &track, range, standalone, entry);
        }
        if finished && self.protocol_failure.is_none() {
            self.complete_read(now, id);
        }
    }

    fn complete_read(&mut self, now: Instant, id: RequestId) {
        let Some(request) = self.fetches.requests.remove(&id) else {
            return;
        };
        match request.kind {
            ReadKind::Fill { subscription } => {
                if self.catalog.is_catalog(&request.track) && self.ingest.catalog().is_some() {
                    self.catalog_updated(now, None);
                }
                self.release_live(now, subscription, &request.track);
            }
            ReadKind::History { .. } => {
                if let Some(batch) = self.fetches.batch.take() {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        self.catalog.cancel(moqt);
                    }
                    self.pending_events
                        .push(MoqClientEngineEvent::FetchCompleted(batch));
                }
            }
        }
    }

    fn decode_record(
        &mut self,
        now: Instant,
        id: RequestId,
        track: &FullTrackName,
        range: SubscriptionRange,
        standalone: bool,
        entry: Record,
    ) {
        if standalone {
            if !self.fetches.charge_history(entry.bytes) {
                self.fail_protocol("FETCH history limit exceeded");
                return;
            }
            let Some(batch) = self.fetches.batch.as_mut() else {
                return;
            };
            batch.objects.push(FetchedMoqObject {
                track_name: track.clone(),
                record: entry.record.clone(),
            });
            if batch.decode_result.is_err() {
                return;
            }
        }
        match entry.record {
            FetchObjectRecord::Object {
                group_id,
                subgroup_id,
                object_id,
                properties,
                payload,
                ..
            } => {
                let location = Location {
                    group: group_id,
                    object: object_id,
                };
                if !range.permits(location, location) {
                    if standalone {
                        self.fail_protocol("FETCH object outside requested range");
                    }
                    return;
                }
                self.deliver_object(
                    now,
                    track,
                    ReceivedObject {
                        request_id: id,
                        alias: None,
                        location,
                        subgroup: subgroup_id,
                        properties: &properties,
                        payload,
                        unit_id: entry.unit_id,
                    },
                    standalone,
                );
            }
            FetchObjectRecord::EndOfRange { kind, end } if kind != FetchRangeKind::NonExistent => {
                let error = ObjectFailure::IncompleteRange {
                    kind,
                    group: end.group.0,
                    object: end.object.0,
                };
                if standalone && let Some(batch) = &mut self.fetches.batch {
                    batch.decode_result = Err(Arc::new(error));
                } else {
                    self.reject_object(error, track, end.group);
                }
            }
            FetchObjectRecord::EndOfRange { .. }
            | FetchObjectRecord::EndOfGroup
            | FetchObjectRecord::EndOfTrack => {}
        }
    }

    pub(super) fn on_live_object(
        &mut self,
        now: Instant,
        id: RequestId,
        track: &FullTrackName,
        object: LiveObject,
    ) {
        let admitted = self.catalog.active(track).is_some();
        if admitted {
            if !self
                .catalog
                .accepts_object(track, id, object.alias, object.location)
                || self.catalog.seen(track, object.location)
            {
                return;
            }
            self.catalog.observe_location(track, object.location);
        }
        if !admitted || self.fetches.has_fill(id) || self.fetches.held.contains_key(&id) {
            let size = size_of::<LiveObject>()
                .saturating_add(object.payload.len())
                .saturating_add(object.property_bytes)
                .saturating_add(size_of_val(object.properties.as_slice()));
            if !self.fetches.can_hold(size) {
                self.fail_protocol("pending FETCH and live object limit exceeded");
                return;
            }
            let tail = self.fetches.held.entry(id).or_default();
            tail.bytes += size;
            tail.objects.push(object);
        } else {
            self.deliver_live(now, id, track, object);
        }
    }

    pub(super) fn release_live(&mut self, now: Instant, id: RequestId, track: &FullTrackName) {
        let Some((subscription, _, order)) = self.catalog.active(track) else {
            return;
        };
        if subscription != id || self.fetches.has_fill(id) {
            return;
        }
        let Some(mut held) = self.fetches.held.remove(&id) else {
            return;
        };
        held.objects.sort_by(|a, b| {
            let group = a.location.group.cmp(&b.location.group);
            let group = if order == GroupOrder::Descending {
                group.reverse()
            } else {
                group
            };
            group.then_with(|| a.location.object.cmp(&b.location.object))
        });
        for object in held.objects {
            if !self.catalog.contains(track, id) || self.protocol_failure.is_some() {
                break;
            }
            self.deliver_live(now, id, track, object);
        }
    }

    fn deliver_live(
        &mut self,
        now: Instant,
        id: RequestId,
        track: &FullTrackName,
        object: LiveObject,
    ) {
        if self
            .catalog
            .accepts_object(track, id, object.alias, object.location)
        {
            self.deliver_object(
                now,
                track,
                ReceivedObject {
                    request_id: id,
                    alias: Some(object.alias),
                    location: object.location,
                    subgroup: object.subgroup,
                    properties: &object.properties,
                    payload: object.payload,
                    unit_id: object.unit_id,
                },
                false,
            );
        }
    }
}
