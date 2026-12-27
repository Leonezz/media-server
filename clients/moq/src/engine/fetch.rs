use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use client_utils::tap::{TapDir, TapEvent, TapSignalingEvent, TapTransportKind, WireTap};
use moq_formats::{
    loc::LocProperty,
    primitives::{
        FullTrackName, GroupId, Location, ObjectId, PublisherPriority, RequestId, SubgroupId,
        SubscriberPriority, TrackAlias,
    },
    transport::{
        data_streams::ObjectStatus, kvp::RawParamValue, messages::FetchMode, params::GroupOrder,
    },
};
use moq_proto::errors::{MoqProtoError, MoqProtoResult};
use tokio_util::bytes::Bytes;
use yams_diagnostics::{ResultExt, frame};

use super::{
    FetchedMoqObject, MoqClientEngine, MoqClientEngineEvent, MoqFetchBatch, MoqSessionMode,
    ObjectFailure, encode_loc_header_bytes,
};

pub(super) struct LiveObject {
    pub(super) subgroup_id: SubgroupId,
    pub(super) status: ObjectStatus,
    pub(super) properties: Vec<LocProperty>,
    pub(super) payload: Bytes,
    pub(super) from_datagram: bool,
}

struct Joining {
    subscription: RequestId,
    alias: TrackAlias,
    order: GroupOrder,
    live: HashMap<Location, (LiveObject, usize)>,
}

/// FETCH_OK, data FIN and the catalog can race on different streams.
/// Only the application owns delivery. Hold early objects here, independently
/// for each request, until both authorization and decoding context are ready.
struct FetchRequest {
    track_name: String,
    joining: Option<Joining>,
    response_by: Option<Instant>,
    complete_by: Option<Instant>,
    needs_catalog: bool,
    early: Vec<FetchedMoqObject>,
    bytes: usize,
    finished: bool,
}

pub(super) struct Fetches {
    response_timeout: Duration,
    requests: HashMap<RequestId, FetchRequest>,
    pub(super) batch: Option<MoqFetchBatch>,
}

impl Fetches {
    pub(super) fn new(response_timeout: Duration) -> Self {
        Self {
            response_timeout,
            requests: HashMap::new(),
            batch: None,
        }
    }

    pub(super) fn pending(&self) -> bool {
        !self.requests.is_empty()
    }

    pub(super) fn awaiting_response(&self) -> bool {
        self.requests
            .values()
            .any(|fetch| fetch.response_by.is_some())
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.requests
            .values()
            .filter_map(|fetch| fetch.response_by.or(fetch.complete_by))
            .min()
    }

    pub(super) fn remove(&mut self, id: RequestId) -> bool {
        self.requests.remove(&id).is_some()
    }

    pub(super) fn drain_ids(&mut self) -> Vec<RequestId> {
        self.requests.drain().map(|(id, _)| id).collect()
    }

    pub(super) fn joining_for(&self, subscription: RequestId) -> Option<RequestId> {
        self.requests.iter().find_map(|(&id, req)| {
            req.joining
                .as_ref()
                .filter(|j| j.subscription == subscription)
                .map(|_| id)
        })
    }

    pub(super) fn hold_live(
        &mut self,
        id: RequestId,
        location: Location,
        object: LiveObject,
    ) -> Result<(), &'static str> {
        // An object can arrive on multiple live transports before FETCH
        // catches up. A location identifies one immutable object.
        if self
            .requests
            .get(&id)
            .and_then(|request| request.joining.as_ref())
            .is_some_and(|join| join.live.contains_key(&location))
        {
            return Ok(());
        }
        let (request, bytes) = self.reserve(
            id,
            object
                .payload
                .len()
                .saturating_add(size_of::<(Location, LiveObject, usize)>()),
            &object.properties,
        )?;
        let join = request.joining.as_mut().ok_or("missing joining FETCH")?;
        join.live.insert(location, (object, bytes));
        Ok(())
    }

    fn buffer(&mut self, id: RequestId, object: FetchedMoqObject) -> Result<(), &'static str> {
        let size = object
            .payload
            .len()
            .saturating_add(object.track_name.len())
            .saturating_add(size_of::<FetchedMoqObject>());
        self.reserve(id, size, &object.properties)?
            .0
            .early
            .push(object);
        Ok(())
    }

    // One budget for both sides of every splice, including objects that
    // arrived before FETCH_OK or before the historical stream's FIN.
    fn reserve(
        &mut self,
        id: RequestId,
        mut size: usize,
        properties: &[LocProperty],
    ) -> Result<(&mut FetchRequest, usize), &'static str> {
        for property in properties {
            size = size.saturating_add(size_of::<LocProperty>());
            if let RawParamValue::Bytes(bytes) = property
                .to_raw()
                .map_err(|_| "invalid FETCH property")?
                .value
            {
                size = size.saturating_add(bytes.len());
            }
        }
        let mut total = size;
        let mut objects = 1;
        for request in self.requests.values() {
            total = total.saturating_add(request.bytes);
            objects += request.early.len() + request.joining.as_ref().map_or(0, |j| j.live.len());
        }
        if total > super::MAX_PENDING_ACCEPT_BYTES || objects > super::MAX_PENDING_ACCEPT_EVENTS {
            return Err("unconfirmed FETCH payload limit exceeded");
        }
        let request = self.requests.get_mut(&id).ok_or("unknown FETCH request")?;
        request.bytes += size;
        Ok((request, size))
    }
}

impl<T: WireTap> MoqClientEngine<T> {
    pub(crate) fn arm_joining_fetch(&mut self, start: super::JoiningFetch) {
        if matches!(self.mode, MoqSessionMode::PullSubscribe { .. }) {
            self.joining_fetch = Some(start);
        }
    }

    pub(super) fn start_joining_fetch(&mut self, now: Instant) {
        if let MoqSessionMode::PullSubscribe { group_order, .. } = self.mode
            && let Some(start) = self.joining_fetch
            && let Some(mode) = self.joining_fetch_mode(start)
        {
            self.joining_fetch = None;
            if let Err(error) = self.queue_fetch(now, mode, group_order, false) {
                self.fail_protocol_error(error);
            }
        }
    }

    pub(super) fn cancel_retired_joins(&mut self) {
        self.fetches.requests.retain(|&id, request| {
            if let Some(join) = &request.joining
                && !self
                    .catalog
                    .accepts_object(&request.track_name, join.subscription, join.alias)
            {
                if let Some(moqt) = self.driver.moqt_mut() {
                    moqt.cancel_request(id);
                }
                return false;
            }
            true
        });
    }

    pub(super) fn start_fetch(&mut self, now: Instant) -> MoqProtoResult<()> {
        let MoqSessionMode::PullFetch {
            track_name,
            start,
            end,
            group_order,
        } = self.mode.clone()
        else {
            return Ok(());
        };
        let needs_catalog = track_name != FullTrackName::CATALOG_TRACK_NAME;
        if needs_catalog {
            self.subscribe_catalog(now)?;
        }
        let mode = FetchMode::Standalone {
            track: FullTrackName::new(self.namespace.clone(), track_name),
            start,
            end,
        };
        self.queue_fetch(now, mode, group_order, needs_catalog)?;
        self.fetches.batch = Some(MoqFetchBatch {
            objects: Vec::new(),
            frame_prefix: Vec::new(),
            decode_result: Ok(()),
            bytes_received: 0,
            bytes_sent: 0,
        });
        Ok(())
    }

    fn queue_fetch(
        &mut self,
        now: Instant,
        mode: FetchMode,
        order: GroupOrder,
        needs_catalog: bool,
    ) -> MoqProtoResult<RequestId> {
        if self.fetches.requests.len() >= super::MAX_PENDING_FETCHES {
            return Err(MoqProtoError::Protocol(
                "too many outstanding FETCH requests",
            ));
        }
        let (track_name, joining) =
            match &mode {
                FetchMode::Standalone { track, .. } => (
                    track
                        .name_str()
                        .ok_or(MoqProtoError::Protocol("non-text track on MSF FETCH"))?
                        .to_owned(),
                    None,
                ),
                FetchMode::RelativeJoining {
                    joining_request_id, ..
                }
                | FetchMode::AbsoluteJoining {
                    joining_request_id, ..
                } => {
                    let subscription = *joining_request_id;
                    let (name, alias) = self.catalog.accepted_parent(subscription).ok_or(
                        MoqProtoError::Protocol("joining FETCH requires an accepted subscription"),
                    )?;
                    if self.fetches.joining_for(subscription).is_some() {
                        return Err(MoqProtoError::Protocol(
                            "joining FETCH already pending on this subscription",
                        ));
                    }
                    (
                        name,
                        Some(Joining {
                            subscription,
                            alias,
                            order,
                            live: HashMap::new(),
                        }),
                    )
                }
            };
        let response_by = now
            .checked_add(self.fetches.response_timeout)
            .ok_or(MoqProtoError::Protocol("FETCH response timeout overflow"))?;
        let params = self.auth_params();
        let id = self
            .driver
            .moqt_mut()
            .ok_or(MoqProtoError::Protocol("MOQT session unavailable"))?
            .send_fetch(mode, SubscriberPriority(128), order, params)?;
        self.fetches.requests.insert(
            id,
            FetchRequest {
                track_name,
                joining,
                response_by: Some(response_by),
                complete_by: None,
                needs_catalog,
                early: Vec::new(),
                bytes: 0,
                finished: false,
            },
        );
        Ok(id)
    }

    /// Issue an in-session `FETCH` (`Standalone`, `RelativeJoining`, or `AbsoluteJoining`) during an active pull session.
    pub fn send_fetch(
        &mut self,
        now: Instant,
        mode: FetchMode,
        group_order: GroupOrder,
    ) -> Option<RequestId> {
        if !self.check_pull_deadlines(now) {
            return None;
        }
        if let FetchMode::Standalone { track, .. } = &mode
            && track.namespace != self.namespace
        {
            self.fail_protocol("FETCH target outside the active namespace");
            return None;
        }
        if !self.is_subscribe_setup_completed() {
            self.fail_protocol("FETCH requires an active subscription");
            return None;
        }
        match self.queue_fetch(now, mode, group_order, false) {
            Ok(id) => {
                self.drive(now);
                Some(id)
            }
            Err(error) => {
                self.fail_protocol_error(error);
                None
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_inbound_fetch_object(
        &mut self,
        now: Instant,
        request_id: RequestId,
        track: Option<FullTrackName>,
        group_id: GroupId,
        subgroup_id: SubgroupId,
        object_id: ObjectId,
        publisher_priority: PublisherPriority,
        status: ObjectStatus,
        properties: Vec<LocProperty>,
        payload: Bytes,
    ) {
        let Some(request) = self.fetches.requests.get(&request_id) else {
            return;
        };
        if let Some(track) = track
            && (track.namespace != self.namespace || track.name_str() != Some(&request.track_name))
        {
            self.cancel_all_fetches();
            self.fail_protocol("FETCH data disagrees with the requested track");
            return;
        }
        let track_name = request.track_name.clone();

        let fetched = FetchedMoqObject {
            track_name,
            group_id,
            subgroup_id,
            object_id,
            publisher_priority,
            status,
            properties,
            payload,
        };

        let timeout = self.fetches.response_timeout;
        let Some(request) = self.fetches.requests.get_mut(&request_id) else {
            return;
        };
        if request.response_by.is_none() && !request.finished {
            let Some(complete_by) = now.checked_add(timeout) else {
                self.cancel_all_fetches();
                self.fail_protocol("FETCH stream timeout overflow");
                return;
            };
            request.complete_by = Some(complete_by);
        }
        if request.response_by.is_some()
            || (request.needs_catalog && self.ingest.catalog().is_none())
        {
            if let Err(reason) = self.fetches.buffer(request_id, fetched) {
                self.cancel_all_fetches();
                self.fail_protocol(reason);
            }
        } else {
            self.decode_fetched_object(now, request_id, fetched);
        }
    }

    pub(super) fn accept_fetch(&mut self, now: Instant, request_id: RequestId, order: GroupOrder) {
        let timeout = self.fetches.response_timeout;
        if let Some(request) = self.fetches.requests.get_mut(&request_id) {
            request.response_by = None;
            if let Some(join) = &mut request.joining {
                join.order = order;
            }
            let Some(complete_by) = now.checked_add(timeout) else {
                self.cancel_all_fetches();
                self.fail_protocol("FETCH stream timeout overflow");
                return;
            };
            request.complete_by = Some(complete_by);
            self.advance_fetch(now, request_id);
        }
    }

    pub(super) fn cancel_all_fetches(&mut self) {
        let ids = self.fetches.drain_ids();
        if let Some(moqt) = self.driver.moqt_mut() {
            for id in ids {
                moqt.cancel_request(id);
            }
        }
    }

    pub(super) fn finish_fetch(&mut self, now: Instant, request_id: RequestId) {
        if let Some(request) = self.fetches.requests.get_mut(&request_id) {
            request.finished = true;
            self.advance_fetch(now, request_id);
        }
    }

    pub(super) fn fetch_catalog_ready(&mut self, now: Instant) {
        // Only standalone FETCH subscribes to its own catalog.
        if self.fetches.batch.is_some()
            && let Some(&id) = self.fetches.requests.keys().next()
        {
            self.advance_fetch(now, id);
        }
    }

    fn advance_fetch(&mut self, now: Instant, id: RequestId) {
        let Some(request) = self.fetches.requests.get_mut(&id) else {
            return;
        };
        if self.protocol_failure.is_some()
            || request.response_by.is_some()
            || (request.needs_catalog && self.ingest.catalog().is_none())
        {
            return;
        }
        let finished = request.finished;
        request.bytes = request
            .joining
            .as_ref()
            .map_or(0, |join| join.live.values().map(|(_, bytes)| *bytes).sum());
        // The historical stream is already ordered. Release its accepted
        // prefix immediately, leaving only live objects waiting for FIN.
        for object in std::mem::take(&mut request.early) {
            self.decode_fetched_object(now, id, object);
            if self.protocol_failure.is_some() {
                return;
            }
        }
        if finished {
            let Some(request) = self.fetches.requests.remove(&id) else {
                return;
            };
            if let Some(join) = request.joining {
                let name = &request.track_name;
                if !self
                    .catalog
                    .accepts_object(name, join.subscription, join.alias)
                {
                    return;
                }
                // Subgroup streams can overtake each other. Group order never
                // reverses the object order within a single group.
                let mut pending: Vec<_> = join.live.into_iter().collect();
                pending.sort_unstable_by_key(|(location, _)| {
                    let group = location.group.0;
                    (
                        if join.order == GroupOrder::Descending {
                            !group
                        } else {
                            group
                        },
                        location.object,
                    )
                });
                for (location, (live, _)) in pending {
                    if self.on_inbound_object(
                        now,
                        name,
                        join.alias,
                        location.group,
                        live.subgroup_id,
                        location.object,
                        live.status,
                        live.properties,
                        live.payload,
                        live.from_datagram,
                    ) && let Err(reason) = self.catalog.mark_fetched(name, location)
                    {
                        self.cancel_all_fetches();
                        self.fail_protocol(reason);
                        return;
                    }
                }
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

    fn decode_fetched_object(
        &mut self,
        now: Instant,
        request_id: RequestId,
        fetched: FetchedMoqObject,
    ) {
        let standalone = self.fetches.batch.is_some();
        let parent = self
            .fetches
            .requests
            .get(&request_id)
            .and_then(|r| r.joining.as_ref())
            .map(|join| join.alias);
        let location = Location {
            group: fetched.group_id,
            object: fetched.object_id,
        };
        if parent.is_some() && self.catalog.covered_by_fetch(&fetched.track_name, location) {
            return;
        }
        let unit_id = if T::ENABLED {
            if standalone
                && fetched.track_name == FullTrackName::CATALOG_TRACK_NAME
                && !fetched.payload.is_empty()
            {
                self.tap.on_event(
                    now,
                    TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                        namespace: self.namespace.to_string(),
                        raw_json: fetched.payload.clone(),
                    }),
                );
            }
            let id = self.tap_seq.next_unit_id();
            self.tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Rx,
                    kind: TapTransportKind::MoqObject {
                        track_alias: if standalone { 0 } else { request_id.0 },
                        group_id: fetched.group_id.0,
                        subgroup_id: Some(fetched.subgroup_id.0),
                        object_id: fetched.object_id.0,
                        status: fetched.status.to_wire() as u8,
                        loc_header: encode_loc_header_bytes(&fetched.properties),
                    },
                    payload: fetched.payload.clone(),
                },
            );
            Some(id)
        } else {
            None
        };
        if fetched.status != ObjectStatus::Normal {
            if let Some(batch) = &mut self.fetches.batch {
                batch.objects.push(fetched);
            }
            return;
        }
        if let Some(batch) = &mut self.fetches.batch
            && batch.decode_result.is_err()
        {
            batch.objects.push(fetched);
            return;
        }
        let result = self
            .ingest
            .on_media_object_at(
                now,
                &fetched.track_name,
                fetched.group_id,
                fetched.object_id,
                &fetched.properties,
                fetched.payload.clone(),
            )
            .ctx(ObjectFailure::Fetch, |e| {
                frame!(
                    "moq.fetch_object",
                    request = request_id.0,
                    group = fetched.group_id.0,
                    subgroup = fetched.subgroup_id.0,
                    object = fetched.object_id.0,
                    bytes = fetched.payload.len(),
                    standalone
                )
                .with_reason(e.reason())
            });
        yams_diagnostics::log_samples!(self.ingest.take_diagnostics());
        match result {
            Ok(frames) => {
                if parent.is_some() && !frames.is_empty() {
                    if let Err(reason) = self.catalog.mark_fetched(&fetched.track_name, location) {
                        self.cancel_all_fetches();
                        self.fail_protocol(reason);
                        return;
                    }
                    // Release the matching live payload and its exact charge as
                    // soon as history succeeds. Waiting for FIN can fill the
                    // queue with already delivered frames on a long FETCH.
                    if let Some(request) = self.fetches.requests.get_mut(&request_id)
                        && let Some(join) = &mut request.joining
                        && let Some((_, bytes)) = join.live.remove(&location)
                    {
                        request.bytes -= bytes;
                    }
                }
                for frame in frames {
                    if let Some(alias) = parent {
                        self.catalog.observe_media(
                            &fetched.track_name,
                            alias,
                            fetched.group_id,
                            &frame.frame,
                        );
                    }
                    self.emit_pull_frame(now, frame.frame, unit_id);
                }
            }
            Err(error) => {
                if let Some(batch) = &mut self.fetches.batch {
                    batch.decode_result = Err(error.into());
                } else {
                    self.reject_object(error, &fetched.track_name, fetched.group_id);
                }
            }
        }
        if let Some(batch) = &mut self.fetches.batch {
            batch.objects.push(fetched);
        }
    }
}
