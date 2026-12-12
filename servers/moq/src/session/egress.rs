//! One StreamCenter subscription feeds the cache and every active track alias.

use std::time::{Duration, Instant};

use moq_adapter::egress::{
    MoqEgressEngine, MoqEgressEvent, MoqStandardTrackKind, PackagedMoqObject,
};
use moq_formats::{
    primitives::{Location, RequestId, TrackAlias},
    transport::{
        messages::{FetchMode, FetchRequest, SubscribeRequest},
        params::{GroupOrder, SubscriptionFilter},
    },
};
use moq_proto::moqt_engine::MoqtSessionEngine;
use stream_center::{
    control::StreamControl,
    events::{MediaReceiver, SubscribeResponse},
    gop::MediaFrame,
};
use tokio::sync::mpsc;

use crate::obs::{MoqSessionObs, MoqTrackSnapshot};

struct SubscriberTrack {
    request_id: RequestId,
    kind: MoqStandardTrackKind,
    alias: TrackAlias,
    order: GroupOrder,
    groups: u64,
    objects: u64,
    bytes: u64,
}

impl SubscriberTrack {
    fn send(&mut self, moqt: &mut MoqtSessionEngine, obj: &PackagedMoqObject) {
        self.groups += u64::from(obj.object_id.0 == 0);
        self.objects += 1;
        self.bytes += obj.payload.len() as u64;
        moqt.send_subgroup_object(self.alias, obj, self.order);
    }
}

pub(super) struct Egress {
    pub(super) media_rx: MediaReceiver,
    control_tx: mpsc::Sender<StreamControl>,
    packager: MoqEgressEngine,
    tracks: Vec<SubscriberTrack>,
}

impl Egress {
    pub(super) async fn new(response: SubscribeResponse, moqt: &mut MoqtSessionEngine) -> Self {
        let mut out = Self {
            media_rx: response.media_receiver,
            control_tx: response.control_sender,
            packager: MoqEgressEngine::default(),
            tracks: Vec::new(),
        };
        out.dispatch_pending(moqt, None);
        // A new publication may have announced its tracks before sending its first frame.
        if out
            .packager
            .largest_location(MoqStandardTrackKind::Video)
            .is_none()
            && out
                .packager
                .largest_location(MoqStandardTrackKind::Audio)
                .is_none()
            && let Ok(Some(first)) =
                tokio::time::timeout(Duration::from_millis(60), out.media_rx.recv()).await
        {
            out.dispatch_frame(moqt, None, first);
            out.dispatch_pending(moqt, None);
        }
        out
    }

    pub(super) fn subscribe(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        request: SubscribeRequest,
        kind: MoqStandardTrackKind,
    ) {
        let alias = moqt.accept_subscribe(
            request.request_id,
            &request.track,
            kind.default_publisher_priority(),
        );
        let mut track = SubscriberTrack {
            request_id: request.request_id,
            kind,
            alias,
            order: request.group_order(),
            groups: 0,
            objects: 0,
            bytes: 0,
        };
        if kind == MoqStandardTrackKind::Catalog
            || request.filter() != SubscriptionFilter::NextGroupStart
        {
            for object in self.packager.latest_cached_group(kind) {
                track.send(moqt, &object);
            }
        }
        self.tracks.push(track);
    }

    pub(super) fn is_subscribed(&self, request_id: RequestId) -> bool {
        self.tracks.iter().any(|t| t.request_id == request_id)
    }

    pub(super) fn cancel(&mut self, request_id: RequestId) {
        self.tracks.retain(|t| t.request_id != request_id);
    }

    pub(super) fn request_keyframe(&self) {
        let _ = self.control_tx.try_send(StreamControl::RequestKeyFrame);
    }

    pub(super) fn joining_range(
        &self,
        mode: &FetchMode,
    ) -> Option<(MoqStandardTrackKind, Location, Location)> {
        self.packager.joining_range(mode, |id| {
            self.tracks
                .iter()
                .find(|track| track.request_id == id)
                .map(|track| track.kind)
        })
    }

    pub(super) fn fetch(
        &self,
        moqt: &mut MoqtSessionEngine,
        request: &FetchRequest,
        kind: MoqStandardTrackKind,
        start: Location,
        end: Location,
    ) {
        let objects = self.packager.fetch_range(kind, start, end);
        let end_location = objects.last().map_or(end, |o| Location {
            group: o.group_id,
            object: o.object_id,
        });
        moqt.fulfill_fetch(
            request.request_id,
            request.group_order,
            end_location,
            &objects,
        );
    }

    /// Take a queue snapshot so a continuous publisher cannot starve signaling. Even
    /// during another SUBSCRIBE or FETCH, existing aliases must see every object and FIN.
    pub(super) fn dispatch_pending(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        obs: Option<&MoqSessionObs>,
    ) {
        for _ in 0..self.media_rx.len() {
            let Ok(frame) = self.media_rx.try_recv() else {
                break;
            };
            self.dispatch_frame(moqt, obs, frame);
        }
    }

    pub(super) fn dispatch_batch(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        obs: Option<&MoqSessionObs>,
        first: MediaFrame,
    ) {
        const MAX_NORMAL_BATCH: usize = 32;
        const LAG_FAST_FORWARD_THRESHOLD: usize = 180;

        let mut batch = Vec::with_capacity(MAX_NORMAL_BATCH);
        batch.push(first);
        let pending = self.media_rx.len();
        let drain_limit = if pending > LAG_FAST_FORWARD_THRESHOLD {
            pending.min(2048)
        } else {
            pending.min(MAX_NORMAL_BATCH - 1)
        };
        for _ in 0..drain_limit {
            let Ok(frame) = self.media_rx.try_recv() else {
                break;
            };
            batch.push(frame);
        }
        if pending > LAG_FAST_FORWARD_THRESHOLD {
            if let Some(last_keyframe) = batch.iter().rposition(MediaFrame::is_video_key_frame) {
                let mut index = 0;
                batch.retain(|frame| {
                    let keep =
                        index >= last_keyframe || frame.is_sequence_header() || frame.is_metadata();
                    index += 1;
                    keep
                });
            } else if pending > LAG_FAST_FORWARD_THRESHOLD * 2 {
                self.request_keyframe();
            }
        }
        for frame in batch {
            self.dispatch_frame(moqt, obs, frame);
        }
    }

    fn dispatch_frame(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        obs: Option<&MoqSessionObs>,
        frame: MediaFrame,
    ) {
        let events = match self.packager.push_frame(&frame) {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!(%error, "failed to package MoQ frame");
                return;
            }
        };
        for event in events {
            match event {
                MoqEgressEvent::GroupEnded { track, group_id } => {
                    for sub in &self.tracks {
                        if sub.kind == track {
                            moqt.finish_subgroup(sub.alias, group_id);
                        }
                    }
                }
                MoqEgressEvent::Object(obj) => {
                    let mut bytes = 0;
                    for sub in &mut self.tracks {
                        if sub.kind == obj.track {
                            sub.send(moqt, &obj);
                            bytes += obj.payload.len();
                        }
                    }
                    if bytes > 0
                        && let Some(obs) = obs
                    {
                        obs.on_media_bytes(Instant::now(), bytes, frame.ingested_at());
                    }
                }
            }
        }
    }

    pub(super) fn snapshots(&self) -> impl Iterator<Item = MoqTrackSnapshot> + '_ {
        self.tracks.iter().map(|sub| MoqTrackSnapshot {
            name: sub.kind.track_name().to_owned(),
            direction: "outbound".to_owned(),
            alias: sub.alias.0,
            codec: None,
            groups_total: sub.groups,
            objects_total: sub.objects,
            bytes_total: sub.bytes,
        })
    }
}
