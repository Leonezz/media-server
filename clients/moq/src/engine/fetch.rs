use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use client_utils::tap::{TapDir, TapEvent, TapSignalingEvent, TapTransportKind, WireTap};
use moq_formats::{
    loc::LocProperty,
    primitives::{
        FullTrackName, GroupId, ObjectId, PublisherPriority, RequestId, SubgroupId,
        SubscriberPriority,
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

/// FETCH_OK, data FIN and the catalog can race on different streams.
/// Only the application owns delivery. Hold early objects here, independently
/// for each request, until both authorization and decoding context are ready.
struct FetchRequest {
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

    pub(super) fn remove(&mut self, id: RequestId) {
        self.requests.remove(&id);
    }

    pub(super) fn drain_ids(&mut self) -> Vec<RequestId> {
        self.requests.drain().map(|(id, _)| id).collect()
    }

    fn buffer(&mut self, id: RequestId, object: FetchedMoqObject) -> Result<(), &'static str> {
        let mut size = object.payload.len().saturating_add(object.track_name.len());
        for property in &object.properties {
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
            objects += request.early.len();
        }
        if total > super::MAX_PENDING_ACCEPT_BYTES || objects > super::MAX_PENDING_ACCEPT_EVENTS {
            return Err("unconfirmed FETCH payload limit exceeded");
        }
        let request = self.requests.get_mut(&id).ok_or("unknown FETCH request")?;
        request.bytes += size;
        request.early.push(object);
        Ok(())
    }
}

impl<T: WireTap> MoqClientEngine<T> {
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
        let track_name = match track {
            Some(track) => {
                let Some(name) = track.name_str() else {
                    self.fail_protocol("non-text track on MSF FETCH");
                    return;
                };
                name.to_owned()
            }
            None => match &self.mode {
                MoqSessionMode::PullFetch { track_name, .. } => track_name.clone(),
                _ => FullTrackName::VIDEO_TRACK_NAME.to_owned(),
            },
        };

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

    pub(super) fn accept_fetch(&mut self, now: Instant, request_id: RequestId) {
        let timeout = self.fetches.response_timeout;
        if let Some(request) = self.fetches.requests.get_mut(&request_id) {
            request.response_by = None;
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
        request.bytes = 0;
        for object in std::mem::take(&mut request.early) {
            self.decode_fetched_object(now, id, object);
        }
        if finished {
            self.fetches.requests.remove(&id);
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
                for frame in frames {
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
