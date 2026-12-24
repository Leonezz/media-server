//! Peer SUBSCRIBE and FETCH requests against the publisher's cache.
use std::time::Instant;

use client_utils::tap::WireTap;
use moq_adapter::egress::{MoqStandardTrackKind, SubscriptionRange};
use moq_formats::{
    primitives::Location,
    transport::{
        error_codes::RequestErrorCode,
        messages::{FetchMode, FetchRequest, SubscribeRequest},
        params::SubscriptionFilter,
    },
};

use super::{MoqClientEngine, MoqPublishMode, MoqSessionMode, PeerTrackSubscription};

impl<T: WireTap> MoqClientEngine<T> {
    pub(in crate::engine) fn on_peer_subscribe_requested(
        &mut self,
        now: Instant,
        req: SubscribeRequest,
    ) {
        if self.publisher.sealed() {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(
                    req.request_id,
                    RequestErrorCode::GoingAway,
                    "publication ended",
                );
            }
            return;
        }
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

        let Some(track_kind) = req
            .track
            .name_str()
            .and_then(MoqStandardTrackKind::from_track_name)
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

        // Repeating a drained subscription cannot replay the same objects
        // or keep renewing the idle timer with data already acknowledged.
        if self.publisher.drain.is_some() && self.publisher.submitted_tail(track_kind) {
            if let Some(moqt) = self.driver.moqt_mut() {
                moqt.reject_request(req.request_id, RequestErrorCode::GoingAway, "track drained");
            }
            return;
        }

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
        let sub = PeerTrackSubscription {
            request_id: req.request_id,
            range,
            track_kind,
            track_alias: alias,
            group_order,
        };
        self.publisher.subscribers.push(sub);
        if filter != SubscriptionFilter::NextGroupStart {
            self.bootstrap_subscription(now, sub);
        }
    }

    pub(super) fn bootstrap_subscription(&mut self, now: Instant, sub: PeerTrackSubscription) {
        let objects = if self.publisher.drain.is_some() {
            self.publisher.packager.final_cached_group(sub.track_kind)
        } else {
            self.publisher.packager.latest_cached_group(sub.track_kind)
        };
        for obj in objects {
            if sub.range.includes(&obj) {
                self.transmit_packaged_object(now, sub.track_alias, sub.group_order, &obj);
            }
        }
    }

    pub(in crate::engine) fn on_peer_fetch_requested(&mut self, req: FetchRequest) {
        let (track_kind, start, end) = match &req.mode {
            FetchMode::Standalone { track, start, end } => {
                let Some(kind) = track
                    .name_str()
                    .and_then(MoqStandardTrackKind::from_track_name)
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
        let sent = self.driver.moqt_mut().is_some_and(|moqt| {
            moqt.fulfill_fetch(req.request_id, req.group_order, end_loc, &objs)
        });
        if sent {
            for obj in &objs {
                self.publisher.record_published_media(
                    obj.track,
                    Location {
                        group: obj.group_id,
                        object: obj.object_id,
                    },
                );
            }
        }
    }
}
