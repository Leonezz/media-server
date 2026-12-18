//! One StreamCenter subscription feeds the cache and every active track alias.

use std::time::Instant;

use moq_adapter::egress::{
    MoqEgressEngine, MoqEgressEvent, MoqStandardTrackKind, PackagedMoqObject, SubscriptionRange,
};
use moq_formats::{
    primitives::{FullTrackName, Location, RequestId, TrackAlias, TrackNamespace},
    transport::{
        messages::{FetchMode, FetchRequest, SubscribeRequest},
        params::{GroupOrder, SubscriptionFilter},
    },
};
use moq_proto::moqt_engine::MoqtSessionEngine;
use observability::VideoProgress;
use server_utils::auth::Grant;
use stream_center::{
    errors::StreamCenterResult,
    events::{Subscription, TryRecvError},
    gop::MediaFrame,
};

use yams_diagnostics::{FailureCount, log_failure, reason};

use crate::obs::{MoqSessionObs, MoqTrackSnapshot};

struct SubscriberTrack {
    request_id: RequestId,
    kind: MoqStandardTrackKind,
    range: SubscriptionRange,
    alias: TrackAlias,
    order: GroupOrder,
    groups: u64,
    objects: u64,
    bytes: u64,
    encoding_failures: FailureCount,
}

impl SubscriberTrack {
    fn send(&mut self, moqt: &mut MoqtSessionEngine, obj: &PackagedMoqObject) -> bool {
        if !self.range.includes(obj) {
            return false;
        }
        match moqt.send_subgroup_object(self.alias, obj, self.order) {
            Ok(true) => {}
            Ok(false) => return false,
            Err(error) => {
                if let Some(count) = self.encoding_failures.record() {
                    log_failure!(
                        WARN,
                        "moq.send",
                        &error,
                        reason!("moq.object_encoding"),
                        "unencodable MoQ object dropped",
                        request_id = self.request_id.0,
                        dropped = count
                    );
                }
                return false;
            }
        }
        self.groups += u64::from(obj.object_id.0 == 0);
        self.objects += 1;
        self.bytes += obj.payload.len() as u64;
        true
    }
}

pub(super) struct Egress {
    pub(super) grant: Grant,
    pub(super) subscription: Subscription,
    packager: MoqEgressEngine,
    video_progress: VideoProgress,
    tracks: Vec<SubscriberTrack>,
    ended: bool,
    packaging_failures: FailureCount,
    keyframe_failures: FailureCount,
}

impl Egress {
    pub(super) fn new(
        subscription: Subscription,
        moqt: &mut MoqtSessionEngine,
        grant: Grant,
    ) -> StreamCenterResult<Self> {
        let mut out = Self {
            grant,
            subscription,
            packager: MoqEgressEngine::default(),
            video_progress: VideoProgress::default(),
            tracks: Vec::new(),
            ended: false,
            packaging_failures: FailureCount::default(),
            keyframe_failures: FailureCount::default(),
        };
        out.dispatch_pending(moqt, None)?;
        // An empty snapshot is valid. The session loop will receive the first
        // frame without delaying QUIC timers or unrelated request streams.
        Ok(out)
    }

    pub(super) const fn is_ended(&self) -> bool {
        self.ended
    }

    pub(super) fn mark_ended(&mut self, moqt: &mut MoqtSessionEngine) {
        self.ended = true;
        moqt.set_evict_stale_video_groups(false);
        for track in self.tracks.iter_mut().filter(|track| track.objects == 0) {
            for object in self.packager.final_cached_group(track.kind) {
                track.send(moqt, &object);
            }
        }
        moqt.finish_all_subgroups();
    }

    pub(super) fn has_unclaimed_media(&self) -> bool {
        [MoqStandardTrackKind::Video, MoqStandardTrackKind::Audio]
            .into_iter()
            .any(|kind| {
                self.packager.largest_location(kind).is_some()
                    && !self
                        .tracks
                        .iter()
                        .any(|track| track.kind == kind && track.objects > 0)
            })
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
            range: SubscriptionRange::new(request.filter(), self.packager.largest_location(kind)),
            alias,
            order: request.group_order(),
            groups: 0,
            objects: 0,
            bytes: 0,
            encoding_failures: FailureCount::default(),
        };
        if request.filter() != SubscriptionFilter::NextGroupStart {
            let objects = if self.ended {
                self.packager.final_cached_group(kind)
            } else {
                self.packager.latest_cached_group(kind)
            };
            for object in objects {
                track.send(moqt, &object);
            }
        }
        self.tracks.push(track);
        if self.ended {
            moqt.finish_all_subgroups();
        }
    }

    pub(super) fn is_subscribed(&self, request_id: RequestId) -> bool {
        self.tracks.iter().any(|t| t.request_id == request_id)
    }

    pub(super) fn cancel(&mut self, request_id: RequestId) {
        self.tracks.retain(|t| t.request_id != request_id);
    }

    pub(super) fn request_keyframe(&mut self) {
        if let Err(error) = self.subscription.request_keyframe()
            && let Some(count) = self.keyframe_failures.record()
        {
            log_failure!(
                DEBUG,
                "moq.keyframe",
                &error,
                error.reason(),
                "MoQ keyframe request was not delivered",
                count = count,
                subscription_id = tracing::field::display(self.subscription.id())
            );
        }
    }

    pub(super) fn permits_join(&self, id: RequestId, first: Location, last: Location) -> bool {
        !self.grant.is_expired()
            && self
                .tracks
                .iter()
                .any(|t| t.request_id == id && t.range.permits(first, last))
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

    fn next_pending(&mut self) -> StreamCenterResult<Option<MediaFrame>> {
        match self.subscription.try_recv() {
            Ok(frame) => Ok(frame),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Failed(err)) => Err(err),
        }
    }

    /// Take a queue snapshot so a continuous publisher cannot starve signaling. Even
    /// during another SUBSCRIBE or FETCH, existing aliases must see every object and FIN.
    pub(super) fn dispatch_pending(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        obs: Option<&MoqSessionObs>,
    ) -> StreamCenterResult<()> {
        for _ in 0..self.subscription.len().min(64) {
            let Some(frame) = self.next_pending()? else {
                break;
            };
            self.dispatch_frame(moqt, obs, frame);
        }
        Ok(())
    }

    pub(super) fn dispatch_batch(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        obs: Option<&MoqSessionObs>,
        first: MediaFrame,
    ) -> StreamCenterResult<()> {
        self.dispatch_frame(moqt, obs, first);
        // Signaling gets a turn after every bounded batch. The shared
        // packager also feeds independent audio aliases and historical FETCH.
        for _ in 0..self.subscription.len().min(31) {
            let Some(frame) = self.next_pending()? else {
                break;
            };
            self.dispatch_frame(moqt, obs, frame);
        }
        Ok(())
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
                if let Some(count) = self.packaging_failures.record() {
                    log_failure!(
                        WARN,
                        "moq.package",
                        &error,
                        error.reason(),
                        "MoQ frame dropped",
                        dts_ns = frame.get_decode_timestamp_ns(),
                        dropped = count
                    );
                }
                return;
            }
        };
        for event in events {
            match event {
                MoqEgressEvent::GroupEnded { track, group_id } => {
                    let stream = &self.subscription.publication().stream_id;
                    let namespace =
                        TrackNamespace::from_yams_stream(stream.app(), stream.stream_name());
                    moqt.finish_track_group(
                        &FullTrackName::new(namespace, track.track_name()),
                        group_id,
                    );
                }
                MoqEgressEvent::Object(obj) => {
                    let mut bytes = 0;
                    for sub in &mut self.tracks {
                        if sub.kind == obj.track && sub.send(moqt, &obj) {
                            bytes += obj.payload.len();
                        }
                    }
                    if bytes > 0
                        && let Some(obs) = obs
                    {
                        let video = if obj.track == MoqStandardTrackKind::Video {
                            frame.coded_video_timing()
                        } else {
                            None
                        };
                        obs.on_media_sent(
                            Instant::now(),
                            bytes,
                            frame.ingested_at(),
                            video,
                            &mut self.video_progress,
                        );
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
