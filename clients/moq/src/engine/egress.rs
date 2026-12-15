use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

use client_utils::tap::{
    TapDir, TapEvent, TapQosEvent, TapSignalingEvent, TapTransportKind, WireTap,
};
use media_core::MediaFrame;
use moq_adapter::egress::{
    MoqEgressEngine, MoqEgressEvent, MoqStandardTrackKind, PackagedMoqObject, SubscriptionRange,
};
use moq_formats::{
    primitives::{FullTrackName, Location, RequestId, TrackAlias},
    transport::{
        data_streams::ObjectStatus,
        error_codes::RequestErrorCode,
        messages::{FetchMode, FetchRequest, SubscribeRequest},
        params::{GroupOrder, SubscriptionFilter},
    },
};
use moq_proto::connection_driver::StreamProgress;
use smallvec::smallvec;

use super::{
    MoqClientEngine, MoqClientEngineEvent, MoqPublishMode, MoqSessionMode, encode_loc_header_bytes,
};
use crate::errors::MoqClientResult;

#[derive(Debug)]
enum PublishTrackState {
    PendingAccept {
        queue: VecDeque<MoqEgressEvent>,
    },
    Accepted {
        alias: TrackAlias,
        forward: bool,
        group_order: GroupOrder,
    },
}

#[derive(Debug, Clone, Copy)]
struct PeerTrackSubscription {
    request_id: RequestId,
    range: SubscriptionRange,
    track_kind: MoqStandardTrackKind,
    track_alias: TrackAlias,
    group_order: GroupOrder,
}

struct PublishDrain {
    last_change: Instant,
    progress: StreamProgress,
}

impl PublishDrain {
    fn deadline(
        &mut self,
        now: Instant,
        progress: StreamProgress,
        idle: Duration,
    ) -> MoqClientResult<Instant> {
        // Renew on stream traffic accompanied by peer acknowledgement,
        // or when a final stream outstanding at EOF is confirmed. Replays
        // after a lost peer and unrelated inbound traffic cannot renew it.
        if progress.pending_fins < self.progress.pending_fins
            || (progress.stream_frames > self.progress.stream_frames
                && progress.ack_frames > self.progress.ack_frames)
        {
            self.progress = progress;
            self.last_change = now;
        }
        self.last_change
            .checked_add(idle)
            .ok_or(moq_proto::errors::MoqProtoError::TimeoutOverflow("idle").into())
    }
}

pub(super) struct Publisher {
    packager: MoqEgressEngine,
    queued: VecDeque<MoqEgressEvent>,
    produced: HashSet<MoqStandardTrackKind>,
    tracks: HashMap<MoqStandardTrackKind, PublishTrackState>,
    next_alias: u64,
    namespace_accepted: bool,
    subscribers: Vec<PeerTrackSubscription>,
    drain: Option<PublishDrain>,
    subgroups_finished: bool,
}

impl Publisher {
    pub(super) fn new() -> Self {
        Self {
            packager: MoqEgressEngine::new(4),
            queued: VecDeque::new(),
            produced: HashSet::new(),
            tracks: HashMap::new(),
            next_alias: 1,
            namespace_accepted: false,
            subscribers: Vec::new(),
            drain: None,
            subgroups_finished: false,
        }
    }

    pub(super) fn accept_namespace(&mut self) {
        self.namespace_accepted = true;
    }

    pub(super) fn cancel(&mut self, id: RequestId) {
        self.subscribers.retain(|sub| sub.request_id != id);
    }

    fn ready_to_finish(&self, publish_mode: MoqPublishMode) -> bool {
        if self.drain.is_none() || self.subgroups_finished || !self.queued.is_empty() {
            return false;
        }
        match publish_mode {
            MoqPublishMode::PublishTracks => self.produced.iter().all(|tk| {
                matches!(
                    self.tracks.get(tk),
                    Some(PublishTrackState::Accepted { .. })
                )
            }),
            MoqPublishMode::PublishNamespace => {
                self.namespace_accepted
                    && self
                        .produced
                        .iter()
                        .all(|tk| self.subscribers.iter().any(|s| s.track_kind == *tk))
            }
        }
    }
}

impl<T: WireTap> MoqClientEngine<T> {
    pub(super) fn start_push(&mut self, now: Instant, publish_mode: MoqPublishMode) {
        let auth_params = self.auth_params();
        if publish_mode == MoqPublishMode::PublishNamespace {
            let ns = self.namespace.clone();
            if let Some(moqt) = self.driver.moqt_mut() {
                let _ = moqt.send_publish_namespace(ns, auth_params);
            }
        } else {
            self.pending_events.push(MoqClientEngineEvent::PublishReady);
        }
        while let Some(ev) = self.publisher.queued.pop_front() {
            self.dispatch_egress_event(now, ev);
        }
    }

    pub(super) fn accept_publish_track(
        &mut self,
        now: Instant,
        track: FullTrackName,
        track_alias: TrackAlias,
        forward: bool,
        group_order: GroupOrder,
    ) {
        if let Some(kind) = MoqStandardTrackKind::from_track_name(&track.name) {
            let queued = match self.publisher.tracks.remove(&kind) {
                Some(PublishTrackState::PendingAccept { queue }) => queue,
                _ => VecDeque::new(),
            };
            self.publisher.tracks.insert(
                kind,
                PublishTrackState::Accepted {
                    alias: track_alias,
                    forward,
                    group_order,
                },
            );
            if forward {
                for item in queued {
                    self.transmit_egress_event_to_alias(now, track_alias, group_order, &item);
                }
            }
        }
    }

    /// Push a [`MediaFrame`] for outbound packaging and transmission (in `MoqSessionMode::Push`).
    pub fn push_frame(&mut self, now: Instant, frame: &MediaFrame) -> MoqClientResult<()> {
        let events = self.publisher.packager.push_frame(frame)?;
        for ev in &events {
            if let MoqEgressEvent::Object(obj) = ev {
                self.publisher.produced.insert(obj.track);
            }
        }
        if !self.setup_completed {
            self.publisher.queued.extend(events);
            return Ok(());
        }
        for ev in events {
            self.dispatch_egress_event(now, ev);
        }
        self.drive(now);
        Ok(())
    }

    /// Request graceful push drain after the caller finishes feeding all [`MediaFrame`]s.
    pub fn begin_graceful_push_drain(&mut self, now: Instant) {
        self.publisher.drain.get_or_insert_with(|| PublishDrain {
            last_change: now,
            progress: self.driver.stream_progress(),
        });
        self.drive(now);
    }

    pub(crate) fn drain_deadline(
        &mut self,
        now: Instant,
        idle: Duration,
    ) -> MoqClientResult<Option<Instant>> {
        self.publisher
            .drain
            .as_mut()
            .map(|drain| drain.deadline(now, self.driver.stream_progress(), idle))
            .transpose()
    }

    /// Returns `true` once all pushed media tracks have been bound, closed with `FIN`, and ACKed by the server.
    pub fn is_push_drain_complete(&self) -> bool {
        if self.publisher.drain.is_none() {
            return false;
        }
        if self.publisher.produced.is_empty() {
            return self.setup_completed && !self.driver.has_pending_outbound_data();
        }
        self.publisher.subgroups_finished && !self.driver.has_pending_outbound_data()
    }

    fn dispatch_egress_event(&mut self, now: Instant, ev: MoqEgressEvent) {
        let MoqSessionMode::Push { publish_mode, .. } = self.mode else {
            return;
        };

        match publish_mode {
            MoqPublishMode::PublishTracks => {
                let track_kind = match &ev {
                    MoqEgressEvent::GroupEnded { track, .. } => *track,
                    MoqEgressEvent::Object(obj) => obj.track,
                };

                if let Some(state) = self.publisher.tracks.get_mut(&track_kind) {
                    match state {
                        PublishTrackState::PendingAccept { queue } => {
                            queue.push_back(ev);
                        }
                        PublishTrackState::Accepted {
                            alias,
                            forward,
                            group_order,
                        } => {
                            if *forward {
                                let alias_val = *alias;
                                let order_val = *group_order;
                                self.transmit_egress_event_to_alias(now, alias_val, order_val, &ev);
                            }
                        }
                    }
                    return;
                }

                let alias = TrackAlias(self.publisher.next_alias);
                self.publisher.next_alias += 1;
                let full_track =
                    FullTrackName::new(self.namespace.clone(), track_kind.track_name());
                let largest = self.publisher.packager.largest_location(track_kind);
                let auth_params = self.auth_params();

                if let Some(moqt) = self.driver.moqt_mut() {
                    let _ = moqt.send_publish(
                        full_track,
                        alias,
                        GroupOrder::Ascending,
                        largest,
                        true,
                        auth_params,
                    );
                }

                let mut queue = VecDeque::with_capacity(8);
                queue.push_back(ev);
                self.publisher
                    .tracks
                    .insert(track_kind, PublishTrackState::PendingAccept { queue });
            }
            MoqPublishMode::PublishNamespace => match ev {
                MoqEgressEvent::GroupEnded { track, group_id } => {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        let name = FullTrackName::new(self.namespace.clone(), track.track_name());
                        moqt.finish_track_group(&name, group_id);
                    }
                }
                MoqEgressEvent::Object(obj) => {
                    for index in 0..self.publisher.subscribers.len() {
                        let sub = self.publisher.subscribers[index];
                        if obj.track == sub.track_kind && sub.range.includes(&obj) {
                            self.transmit_packaged_object(
                                now,
                                sub.track_alias,
                                sub.group_order,
                                &obj,
                            );
                        }
                    }
                }
            },
        }
    }

    pub(super) fn on_peer_subscribe_requested(&mut self, now: Instant, req: SubscribeRequest) {
        let MoqSessionMode::Push {
            publish_mode: MoqPublishMode::PublishNamespace,
            ..
        } = self.mode
        else {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::NotSupported,
                    "endpoint is not publishing namespace",
                );
            }
            return;
        };

        if req.track.namespace != self.namespace {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::TrackDoesNotExist,
                    "namespace mismatch",
                );
            }
            return;
        }

        let Some(track_kind) = MoqStandardTrackKind::from_track_name(&req.track.name) else {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::TrackDoesNotExist,
                    "unknown track",
                );
            }
            return;
        };

        let group_order = req.group_order();
        let filter = req.filter();
        let Some(alias) = self.driver.moqt_mut().map(|moqt| {
            moqt.accept_subscribe(
                req.request_id,
                &req.track,
                track_kind.default_publisher_priority(),
            )
        }) else {
            return;
        };

        let range =
            SubscriptionRange::new(filter, self.publisher.packager.largest_location(track_kind));
        self.publisher.subscribers.push(PeerTrackSubscription {
            request_id: req.request_id,
            range,
            track_kind,
            track_alias: alias,
            group_order,
        });

        if filter != SubscriptionFilter::NextGroupStart {
            for obj in self.publisher.packager.latest_cached_group(track_kind) {
                if range.includes(&obj) {
                    self.transmit_packaged_object(now, alias, group_order, &obj);
                }
            }
        }
    }

    pub(super) fn on_peer_fetch_requested(&mut self, req: FetchRequest) {
        let (track_kind, start, end) = match &req.mode {
            FetchMode::Standalone { track, start, end } => {
                let Some(kind) = MoqStandardTrackKind::from_track_name(&track.name)
                    .filter(|_| track.namespace == self.namespace)
                else {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::TrackDoesNotExist,
                            "unknown track",
                        );
                    }
                    return;
                };
                (kind, *start, *end)
            }
            mode => {
                let mut parent = None;
                let Some(range) = self.publisher.packager.joining_range(mode, |id| {
                    parent = self
                        .publisher
                        .subscribers
                        .iter()
                        .find(|sub| sub.request_id == id);
                    parent.map(|sub| sub.track_kind)
                }) else {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::InvalidJoiningRequestId,
                            "unknown joining_request_id",
                        );
                    }
                    return;
                };
                if !parent.is_some_and(|sub| sub.range.permits(range.1, range.2)) {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        moqt.reject_request(
                            req.request_id,
                            RequestErrorCode::InvalidRange,
                            "FETCH outside parent range",
                        );
                    }
                    return;
                }
                range
            }
        };

        let objs = self.publisher.packager.fetch_range(track_kind, start, end);
        let end_loc = objs.last().map_or(end, |o| Location {
            group: o.group_id,
            object: o.object_id,
        });
        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.fulfill_fetch(req.request_id, req.group_order, end_loc, &objs);
        }
    }

    fn transmit_egress_event_to_alias(
        &mut self,
        now: Instant,
        alias: TrackAlias,
        group_order: GroupOrder,
        ev: &MoqEgressEvent,
    ) {
        match ev {
            MoqEgressEvent::GroupEnded { group_id, .. } => {
                if let Some(moqt) = self.driver.moqt_mut() {
                    moqt.finish_subgroup(alias, *group_id);
                }
            }
            MoqEgressEvent::Object(obj) => {
                self.transmit_packaged_object(now, alias, group_order, obj);
            }
        }
    }

    fn transmit_packaged_object(
        &mut self,
        now: Instant,
        alias: TrackAlias,
        group_order: GroupOrder,
        obj: &PackagedMoqObject,
    ) {
        let use_datagram = matches!(
            self.mode,
            MoqSessionMode::Push {
                audio_over_datagram: true,
                ..
            }
        ) && obj.track == MoqStandardTrackKind::Audio;

        if T::ENABLED {
            if obj.track == MoqStandardTrackKind::Catalog {
                self.tap.on_event(
                    now,
                    TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                        namespace: self.namespace.to_string(),
                        raw_json: obj.payload.clone(),
                    }),
                );
            }
            let unit_id = self.tap_seq.next_unit_id();
            self.tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id: unit_id,
                    direction: TapDir::Tx,
                    kind: TapTransportKind::MoqObject {
                        track_alias: alias.0,
                        group_id: obj.group_id.0,
                        subgroup_id: (!use_datagram).then_some(0),
                        object_id: obj.object_id.0,
                        status: ObjectStatus::Normal.to_wire() as u8,
                        loc_header: encode_loc_header_bytes(&obj.properties),
                    },
                    payload: obj.payload.clone(),
                },
            );
            let frame_seq = self.tap_seq.next_frame_seq();
            self.tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq,
                    units: smallvec![unit_id],
                    missing_fragments: 0,
                    is_keyframe: obj.is_keyframe,
                }),
            );
        }

        if let Some(moqt) = self.driver.moqt_mut() {
            if use_datagram {
                moqt.send_datagram_object(alias, obj);
            } else {
                moqt.send_subgroup_object(alias, obj, group_order);
            }
        }
        // Reset finished flag if a new object opened a subgroup after drain started
        self.publisher.subgroups_finished = false;
    }

    pub(super) fn check_and_advance_push_drain(&mut self) -> bool {
        if !self.setup_completed {
            return false;
        }

        let MoqSessionMode::Push { publish_mode, .. } = self.mode else {
            return false;
        };

        if !self.publisher.ready_to_finish(publish_mode) {
            return false;
        }

        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.finish_all_subgroups();
        }
        self.publisher.subgroups_finished = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_needs_confirmed_progress_not_retransmissions_or_control_acknowledgements() {
        let start = Instant::now();
        let idle = Duration::from_secs(2);
        let sample = |stream_frames, ack_frames, pending_fins| StreamProgress {
            stream_frames,
            ack_frames,
            pending_fins,
        };
        let mut drain = PublishDrain {
            last_change: start,
            progress: sample(1, 1, 2),
        };
        for (t, progress, deadline) in [
            (1, sample(1, 2, 2), 2),
            (1, sample(2, 2, 2), 3),
            (2, sample(3, 3, 2), 4),
            (3, sample(3, 3, 1), 5),
            (4, sample(4, 3, 1), 5),
            (5, sample(5, 3, 1), 5),
        ] {
            assert_eq!(
                drain
                    .deadline(start + Duration::from_secs(t), progress, idle)
                    .unwrap(),
                start + Duration::from_secs(deadline)
            );
        }
        assert!(
            drain
                .deadline(start, sample(5, 3, 1), Duration::MAX)
                .is_err()
        );
    }
}
