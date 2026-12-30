//! A FETCH stream belongs either to its own request or to the SUBSCRIBE /
//! REQUEST_UPDATE that asked for a fill. Stream FIN, the reply and the catalog
//! all travel independently. No record is decoded until its owner is ready.
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use client_utils::tap::{TapMoqDelivery, TapUnitId, WireTap};
use moq_adapter::{
    egress::SubscriptionRange,
    ingest::{MoqIngestEngine, ObjectStreamOrder},
};
use moq_formats::{
    loc::LocProperty,
    primitives::{
        FullTrackName, Location, ObjectId, RequestId, SubgroupId, SubscriberPriority, TrackAlias,
    },
    transport::{
        data_streams::{FetchObjectRecord, FetchRangeKind, ObjectStatus},
        kvp::RawKeyValuePair,
        params::{GroupOrder, LocationFilter, MessageParameter},
    },
};
use moq_proto::{
    errors::{MoqProtoError, MoqProtoResult},
    moqt_engine::{FetchResponseState, fetch_record_location},
};
use tokio_util::bytes::Bytes;
use yams_diagnostics::{ResultExt, frame};

use super::{
    FetchedMoqObject, MoqClientEngine, MoqClientEngineEvent, MoqFetchBatch, MoqFetchRange,
    MoqSessionMode, ObjectFailure, ReceivedObject,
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
    History(GroupOrder),
    Fill { subscription: RequestId },
}

enum AcceptedRead {
    History(FetchResponseState),
    Fill(SubscriptionRange),
}

struct Record {
    record: FetchObjectRecord,
    unit_id: Option<TapUnitId>,
    property_bytes: usize,
    bytes: usize,
}

pub(super) struct SubscriptionObject {
    // Update Fill and live data can share a position. Keep the originating
    // request for diagnostics even when another stream releases this object.
    pub(super) fill: Option<RequestId>,
    pub(super) alias: TrackAlias,
    pub(super) location: Location,
    pub(super) subgroup: Option<SubgroupId>,
    pub(super) properties: Vec<LocProperty>,
    pub(super) payload: Bytes,
    pub(super) unit_id: Option<TapUnitId>,
    pub(super) property_bytes: usize,
}

impl SubscriptionObject {
    fn retained(&self) -> usize {
        size_of::<Self>()
            .saturating_add(self.payload.len())
            .saturating_add(self.property_bytes)
            .saturating_add(size_of_val(self.properties.as_slice()))
    }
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
    accepted: Option<AcceptedRead>,
    deadline: Instant,
    early: Vec<Record>,
    bytes: usize,
    stream: StreamEnd,
    // A REQUEST_UPDATE can request an independent historical range during
    // live delivery. Only allocate its decoder once media actually arrives.
    history_decoder: Option<Box<MoqIngestEngine>>,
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
            history_decoder: None,
        }
    }
}

#[derive(Default)]
struct LiveTail {
    objects: HashMap<Location, SubscriptionObject>,
    bytes: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LookupStage {
    Catalog,
    TrackStatus(RequestId),
}

/// One setup budget covers catalog admission, track discovery and FETCH admission.
struct GroupLookup {
    track: FullTrackName,
    group_order: GroupOrder,
    deadline: Instant,
    stage: LookupStage,
}

pub(super) struct Fetches {
    response_timeout: Duration,
    lookup: Option<GroupLookup>,
    requests: HashMap<RequestId, FetchRequest>,
    // Keep the one recovery attempt until its Fill and the already-received
    // live tail have both settled. The same gap must never retry twice.
    pub(super) catalog_recovery: Option<RequestId>,
    // Held once per subscription, even with several simultaneous fills.
    held: HashMap<RequestId, LiveTail>,
    pub(super) order: ObjectStreamOrder<SubscriptionObject>,
    pub(super) batch: Option<MoqFetchBatch>,
    batch_bytes: usize,
}

impl Fetches {
    pub(super) fn new(response_timeout: Duration) -> Self {
        Self {
            response_timeout,
            lookup: None,
            requests: HashMap::new(),
            catalog_recovery: None,
            held: HashMap::new(),
            order: ObjectStreamOrder::default(),
            batch: None,
            batch_bytes: 0,
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.lookup.is_some()
            || !self.requests.is_empty()
            || !self.held.is_empty()
            || !self.order.is_empty()
    }

    pub(super) fn awaiting_response(&self) -> bool {
        self.lookup.is_some()
            || self
                .requests
                .values()
                .any(|request| request.accepted.is_none())
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.requests
            .values()
            // A confirmed Fill that has already ended is waiting only on
            // catalog repair. It no longer has a transport progress timer.
            .filter(|request| {
                matches!(request.kind, ReadKind::History(_))
                    || request.accepted.is_none()
                    || request.stream == StreamEnd::Receiving
            })
            .map(|request| request.deadline)
            .chain(self.lookup.as_ref().map(|lookup| lookup.deadline))
            .min()
    }

    pub(super) fn required_deadline(&self) -> Option<(Instant, &'static str)> {
        self.requests
            .iter()
            .filter_map(|(&id, request)| {
                if self.catalog_recovery == Some(id) {
                    Some((request.deadline, "MSF catalog recovery timeout"))
                } else if request.accepted.is_none() || matches!(request.kind, ReadKind::History(_))
                {
                    Some((request.deadline, "FETCH response timeout"))
                } else {
                    None
                }
            })
            .chain(self.lookup.as_ref().map(|lookup| {
                let reason = match lookup.stage {
                    LookupStage::Catalog => "FETCH catalog timeout",
                    LookupStage::TrackStatus(_) => "TRACK_STATUS response timeout",
                };
                (lookup.deadline, reason)
            }))
            .min_by_key(|&(at, _)| at)
    }

    /// A catalog repair has one budget from REQUEST_UPDATE through Fill FIN.
    /// Only ordinary reads switch to an idle timer after the response.
    fn refresh_deadline(
        &mut self,
        now: Instant,
        id: RequestId,
        stage: &'static str,
    ) -> MoqProtoResult<()> {
        if self.catalog_recovery != Some(id)
            && let Some(request) = self.requests.get_mut(&id)
            && request.accepted.is_some()
        {
            request.deadline = now
                .checked_add(self.response_timeout)
                .ok_or(MoqProtoError::TimeoutOverflow(stage))?;
        }
        Ok(())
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

    pub(super) fn independent_decoder(
        &mut self,
        id: RequestId,
        live: &MoqIngestEngine,
    ) -> Option<&mut MoqIngestEngine> {
        let request = self.requests.get_mut(&id)?;
        let ReadKind::Fill { subscription } = request.kind else {
            return None;
        };
        // Initial Fill and object-stream repair hand their prefix to live
        // delivery. Other update requests have their own codec and clock.
        if id == subscription || live.uses_object_streams(&request.track) {
            return None;
        }
        Some(
            request
                .history_decoder
                .get_or_insert_with(|| Box::new(live.fork_for_fetch(&request.track)))
                .as_mut(),
        )
    }

    pub(super) fn remove(&mut self, id: RequestId) -> bool {
        self.requests.remove(&id).is_some()
    }

    pub(super) fn retire(&mut self, subscription: RequestId) {
        self.held.remove(&subscription);
        self.order.retire(subscription);
        self.requests
            .retain(|_, request| request.kind != ReadKind::Fill { subscription });
    }

    pub(super) fn begin_replay(&mut self, subscription: RequestId) {
        self.held.entry(subscription).or_default();
    }

    /// Reclaim both the payload and its exact queue charge as soon as the
    /// Fill commits this position. Keep the barrier until the last Fill ends.
    pub(super) fn discard_live_copy(&mut self, subscription: RequestId, location: Location) {
        if let Some(tail) = self.held.get_mut(&subscription)
            && let Some(copy) = tail.objects.remove(&location)
        {
            tail.bytes -= copy.retained();
        }
    }

    pub(super) fn has_held(&self, subscription: RequestId) -> bool {
        self.held.contains_key(&subscription)
    }

    pub(super) fn has_fill(&self, subscription: RequestId) -> bool {
        self.requests.values().any(|request| {
            request.kind == ReadKind::Fill { subscription }
                && (request.stream != StreamEnd::Aborted || request.accepted.is_some())
        })
    }

    pub(super) fn catalog_pending(&self, catalog: &FullTrackName) -> bool {
        self.requests.values().any(|request| {
            // A reset before REQUEST_OK still needs its advertised Largest.
            matches!(request.kind, ReadKind::Fill { .. }) && &request.track == catalog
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
            range,
            group_order,
        } = &self.mode
        else {
            return Ok(());
        };
        let track = FullTrackName::new(self.namespace.clone(), track_name);
        let (range, group_order) = (*range, *group_order);
        let deadline = now
            .checked_add(self.fetches.response_timeout)
            .ok_or(MoqProtoError::TimeoutOverflow("FETCH"))?;
        if !self.catalog.is_catalog(&track) || range == MoqFetchRange::LatestGroup {
            self.subscribe_catalog(now)?;
        }
        self.fetches.batch = Some(MoqFetchBatch {
            objects: Vec::new(),
            frame_prefix: Vec::new(),
            decode_result: Ok(()),
            bytes_received: 0,
            bytes_sent: 0,
        });
        match range {
            MoqFetchRange::Absolute(filter) => {
                self.send_history(track, filter, group_order, deadline)
            }
            MoqFetchRange::LatestGroup => {
                self.fetches.lookup = Some(GroupLookup {
                    track,
                    group_order,
                    deadline,
                    stage: LookupStage::Catalog,
                });
                Ok(())
            }
        }
    }

    fn send_history(
        &mut self,
        track: FullTrackName,
        filter: LocationFilter,
        group_order: GroupOrder,
        deadline: Instant,
    ) -> MoqProtoResult<()> {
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
            FetchRequest::new(track, ReadKind::History(group_order), filter, deadline),
        );
        Ok(())
    }

    pub(super) fn accept_fetch_status(&mut self, id: RequestId, largest: Option<Location>) {
        let Some(lookup) = self
            .fetches
            .lookup
            .take_if(|lookup| lookup.stage == LookupStage::TrackStatus(id))
        else {
            return;
        };
        let Some(end) = largest else {
            // A valid empty status has no absolute range. Never fall back to
            // an unbounded FETCH or manufacture an object at the origin.
            self.cancel_pull_requests();
            self.protocol_failure
                .get_or_insert("no largest object for FETCH");
            self.pending_events
                .push(MoqClientEngineEvent::ObjectRejected {
                    error: Arc::new(ObjectFailure::NoLargestObject),
                    needs_video_keyframe: false,
                });
            return;
        };
        let start = Location {
            group: end.group,
            object: ObjectId(0),
        };
        if let Err(error) = self.send_history(
            lookup.track,
            LocationFilter::AbsoluteRange { start, end },
            lookup.group_order,
            lookup.deadline,
        ) {
            self.fail_protocol_error(error);
        }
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
        if self.catalog.is_catalog(track) && self.fetches.catalog_recovery.is_some() {
            return None;
        }
        match self.enqueue_fill(now, track, filter, order) {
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

    /// Queue one update without entering drive again from the event loop.
    pub(super) fn enqueue_fill(
        &mut self,
        now: Instant,
        track: &FullTrackName,
        filter: LocationFilter,
        order: Option<GroupOrder>,
    ) -> MoqProtoResult<Option<RequestId>> {
        let (subscription, ..) = self.catalog.active(track).ok_or(MoqProtoError::Protocol(
            "fill requires an active subscription for the full track name",
        ))?;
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
                (request.accepted.is_some()
                    && request.stream == StreamEnd::Receiving
                    && now >= request.deadline)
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
                (request.kind == ReadKind::Fill { subscription }
                    && (request.accepted.is_none() || request.stream == StreamEnd::Receiving))
                    .then_some((id, request.accepted.is_some()))
            })
            .collect();
        for (id, accepted) in ids {
            self.abort_fill(now, id, subscription);
            // The terminal response rules out a later REQUEST_OK.
            if !accepted {
                self.fetches.remove(id);
            }
        }
    }

    pub(super) fn cancel_pull_requests(&mut self) {
        let lookup = self.fetches.lookup.take();
        self.fetches.catalog_recovery = None;
        self.fetches.held.clear();
        self.fetches.order = ObjectStreamOrder::default();
        self.fetches.batch = None;
        let requests = self.fetches.requests.drain();
        if let Some(moqt) = self.driver.moqt_mut() {
            if let Some(GroupLookup {
                stage: LookupStage::TrackStatus(id),
                ..
            }) = lookup
            {
                moqt.cancel_request(id);
            }
            for (id, request) in requests {
                if matches!(request.kind, ReadKind::History(_)) {
                    moqt.cancel_request(id);
                }
            }
            self.catalog.cancel(moqt);
        }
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
        let property_bytes = raw_properties.len();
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
            let subgroup_id = subgroup_id.map(|s| s.0);
            let delivery = match request.kind {
                ReadKind::History(_) => TapMoqDelivery::Fetch { subgroup_id },
                ReadKind::Fill { subscription } => TapMoqDelivery::Fill {
                    subscription_id: subscription.0,
                    subgroup_id,
                },
            };
            self.tap_received(
                now,
                &track,
                id,
                delivery,
                Location {
                    group: *group_id,
                    object: *object_id,
                },
                ObjectStatus::Normal,
                raw_properties,
                payload,
            )
        } else {
            None
        };
        if let Err(error) = self.fetches.refresh_deadline(now, id, "FETCH progress") {
            self.fail_protocol_error(error);
            return;
        }
        let ready = self.ready_read(id);
        let entry = Record {
            record,
            unit_id,
            property_bytes,
            bytes,
        };
        if ready {
            // The response and catalog have committed. Only data that really
            // has to wait competes with the live tail for the early-data budget.
            self.decode_record(now, id, &track, entry);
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
        let ReadKind::History(order) = request.kind else {
            self.fail_protocol("FETCH response for a fill");
            return;
        };
        let track = request.track.clone();
        let response = match FetchResponseState::try_new(request.filter, order, largest) {
            Ok(response) => response,
            Err(error) => return self.fail_history(error),
        };
        if self
            .apply_track_properties(now, &track, id, properties)
            .is_some()
        {
            self.confirm_read(now, id, AcceptedRead::History(response));
        }
    }

    fn fail_history(&mut self, error: MoqProtoError) {
        // A standalone session owns this FETCH and its catalog subscription.
        // Never release a partially retained batch after a protocol failure.
        self.cancel_pull_requests();
        self.fail_protocol_error(error);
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
        let Some((start, end)) = SubscriptionRange::fill(request.filter, largest) else {
            // No stream is opened for an empty fill. Discard any unconfirmed
            // data and let the live subscription proceed immediately.
            self.complete_read(now, id);
            return;
        };
        self.confirm_read(
            now,
            id,
            AcceptedRead::Fill(SubscriptionRange::new(
                LocationFilter::AbsoluteRange { start, end },
                None,
            )),
        );
    }

    fn confirm_read(&mut self, now: Instant, id: RequestId, accepted: AcceptedRead) {
        let Some(request) = self.fetches.requests.get_mut(&id) else {
            return;
        };
        request.accepted = Some(accepted);
        if let Err(error) = self.fetches.refresh_deadline(now, id, "FETCH completion") {
            self.fail_protocol_error(error);
            return;
        }
        self.advance_fetch(now, id);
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
        request.stream = StreamEnd::Aborted;
        if request.accepted.is_some() {
            // Confirmed media received before RESET still awaits catalog
            // recovery. Release that prefix before the held live tail.
            self.advance_fetch(now, id);
        } else {
            request.early.clear();
            request.bytes = 0;
            let track = request.track.clone();
            self.release_live(now, subscription, &track);
        }
    }

    pub(super) fn fetch_catalog_ready(&mut self, now: Instant) {
        if let Some(mut lookup) = self.fetches.lookup.take_if(|lookup| {
            lookup.stage == LookupStage::Catalog
                && (self.catalog.is_catalog(&lookup.track)
                    || self.ingest.is_declared(&lookup.track))
        }) {
            // TRACK_STATUS has independent authorization. Only FETCH's own
            // response may install the properties used to decode its objects.
            let mut params = self.auth_params_for(&lookup.track);
            params.push(MessageParameter::IncludeProperties(false));
            let result = self
                .driver
                .moqt_mut()
                .ok_or(MoqProtoError::Protocol("MOQT session unavailable"))
                .and_then(|moqt| moqt.send_track_status(lookup.track.clone(), params));
            match result {
                Ok(id) => {
                    lookup.stage = LookupStage::TrackStatus(id);
                    self.fetches.lookup = Some(lookup);
                }
                Err(error) => self.fail_protocol_error(error),
            }
            return;
        }
        // Both media FETCH and media Fills can finish while a catalog prefix
        // is missing. Drain the confirmed records before releasing live tails.
        let pending: Vec<_> = self
            .fetches
            .requests
            .iter()
            .filter(|(_, r)| {
                !self.catalog.is_catalog(&r.track)
                    && (!r.early.is_empty() || r.stream != StreamEnd::Receiving)
            })
            .map(|(&id, _)| id)
            .collect();
        for id in pending {
            if self.protocol_failure.is_some() {
                break;
            }
            self.advance_fetch(now, id);
        }
    }

    fn ready_read(&self, id: RequestId) -> bool {
        self.fetches.requests.get(&id).is_some_and(|request| {
            request.accepted.is_some()
                && (self.catalog.is_catalog(&request.track)
                    || (self.ingest.catalog().is_some() && !self.catalog_blocked()))
        })
    }

    fn advance_fetch(&mut self, now: Instant, id: RequestId) {
        if !self.ready_read(id) {
            return;
        }
        let request = self.fetches.requests.get_mut(&id).expect("known read");
        let track = request.track.clone();
        // A reset preceding the reply discarded its early records. The
        // response still determines whether the catalog tail is missing.
        let finished = request.stream != StreamEnd::Receiving;
        request.bytes = 0;
        for entry in std::mem::take(&mut request.early) {
            if self.protocol_failure.is_some() {
                return;
            }
            self.decode_record(now, id, &track, entry);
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
                let catalog = self.catalog.is_catalog(&request.track);
                if catalog
                    && let Some(AcceptedRead::Fill(range)) = request.accepted
                    && let Some(end) = range.end()
                {
                    self.ingest.note_catalog_gap(end);
                }
                let missing = self.ingest.catalog_gap();
                self.release_live(now, subscription, &request.track);
                if self.fetches.catalog_recovery == Some(id)
                    && self.ingest.last_catalog_location() >= missing
                {
                    // The held live tail may already contain an independent
                    // later gap. Only the unresolved repair itself is fatal.
                    self.fetches.catalog_recovery = None;
                }
                if catalog && self.ingest.catalog().is_some() && self.protocol_failure.is_none() {
                    self.catalog_updated(now, None);
                }
            }
            ReadKind::History(_) => {
                let Some(AcceptedRead::History(response)) = request.accepted else {
                    unreachable!("only an accepted standalone FETCH can complete");
                };
                if let Err(error) = response.finish() {
                    return self.fail_history(error);
                }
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

    fn decode_record(&mut self, now: Instant, id: RequestId, track: &FullTrackName, entry: Record) {
        // A decode error stops media conversion only. Every raw suffix
        // record still has to fit the admitted request before it is retained.
        let Some(accepted) = self
            .fetches
            .requests
            .get_mut(&id)
            .and_then(|r| r.accepted.as_mut())
        else {
            return;
        };
        let standalone = match accepted {
            AcceptedRead::History(response) => {
                if let Err(error) = response.observe(&entry.record) {
                    return self.fail_history(error);
                }
                true
            }
            AcceptedRead::Fill(range) => {
                if fetch_record_location(&entry.record).is_some_and(|at| !range.permits(at, at)) {
                    return;
                }
                false
            }
        };
        if standalone {
            if !self.fetches.charge_history(entry.bytes) {
                return self.fail_history(MoqProtoError::Protocol("FETCH history limit exceeded"));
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
                if !standalone
                    && self.ingest.uses_object_streams(track)
                    && let Some((subscription, alias, _)) = self.catalog.active(track)
                    && self
                        .catalog
                        .live_range(track, subscription, alias, location)
                        .is_some()
                {
                    self.deliver_live(
                        now,
                        subscription,
                        track,
                        SubscriptionObject {
                            fill: Some(id),
                            alias,
                            location,
                            subgroup: subgroup_id,
                            properties,
                            payload,
                            unit_id: entry.unit_id,
                            property_bytes: entry.property_bytes,
                        },
                    );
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
                if !standalone && self.catalog.is_catalog(track) {
                    // The accepted Fill end is checked after FIN. A later
                    // snapshot on this stream can supersede the absent range.
                    return;
                }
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
        object: SubscriptionObject,
    ) {
        let admitted = self.catalog.active(track).is_some();
        if admitted {
            if self
                .catalog
                .live_range(track, id, object.alias, object.location)
                .is_none()
                || self.catalog.seen(track, object.location)
            {
                return;
            }
            self.catalog.observe_location(track, object.location);
        }
        if !admitted
            || self.fetches.has_fill(id)
            || self.fetches.held.contains_key(&id)
            || (!self.catalog.is_catalog(track) && self.catalog_blocked())
        {
            if self
                .fetches
                .held
                .get(&id)
                .is_some_and(|tail| tail.objects.contains_key(&object.location))
            {
                return;
            }
            let size = object.retained();
            if !self.fetches.can_hold(size) {
                self.fail_protocol("pending FETCH and live object limit exceeded");
                return;
            }
            let tail = self.fetches.held.entry(id).or_default();
            tail.bytes += size;
            tail.objects.insert(object.location, object);
        } else {
            self.deliver_live(now, id, track, object);
        }
    }

    pub(super) fn release_live(&mut self, now: Instant, id: RequestId, track: &FullTrackName) {
        let Some((subscription, _, order)) = self.catalog.active(track) else {
            return;
        };
        if subscription != id
            || self.fetches.has_fill(id)
            || (!self.catalog.is_catalog(track) && self.catalog_blocked())
        {
            return;
        }
        for object in self.fetches.order.after_fill(id) {
            self.deliver_ordered_live(now, id, track, object);
        }
        let Some(held) = self.fetches.held.remove(&id) else {
            return;
        };
        let mut objects: Vec<_> = held.objects.into_values().collect();
        objects.sort_unstable_by(|a, b| {
            let group = a.location.group.cmp(&b.location.group);
            let group = if order == GroupOrder::Descending {
                group.reverse()
            } else {
                group
            };
            group.then_with(|| a.location.object.cmp(&b.location.object))
        });
        for object in objects {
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
        object: SubscriptionObject,
    ) {
        let Some(range) = self
            .catalog
            .live_range(track, id, object.alias, object.location)
        else {
            return;
        };
        if (object.subgroup.is_none() && object.fill.is_none())
            || !self.ingest.uses_object_streams(track)
        {
            self.deliver_ordered_live(now, id, track, object);
            return;
        }
        let retained = object.retained();
        let location = object.location;
        let order = &mut self.fetches.order;
        let result = if object.fill.is_some() {
            order.push_fill(now, id, range, location, object, retained)
        } else {
            order.push(now, id, range, location, object, retained)
        }
        .ctx(ObjectFailure::Subscription, |e| {
            frame!(
                "moq.order",
                group = location.group.0,
                object = location.object.0
            )
            .with_reason(e.reason())
        });
        match result {
            Ok(batch) => {
                if let Some(pos) = batch.skipped {
                    self.reject_gap(track, pos);
                }
                for object in batch.ready {
                    self.deliver_ordered_live(now, id, track, object);
                }
            }
            Err(error) => self.reject_object(error, track, location.group),
        }
    }

    fn deliver_ordered_live(
        &mut self,
        now: Instant,
        id: RequestId,
        track: &FullTrackName,
        object: SubscriptionObject,
    ) {
        if self
            .catalog
            .live_range(track, id, object.alias, object.location)
            .is_some()
        {
            self.deliver_object(
                now,
                track,
                ReceivedObject {
                    request_id: object.fill.unwrap_or(id),
                    alias: object.fill.is_none().then_some(object.alias),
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
