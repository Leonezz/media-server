//! Serve SUBSCRIBE, FETCH and TRACK_STATUS from the same bounded track cache.
//! Resolve the snapshot once per message, before acknowledging the request.
use std::time::Instant;

use client_utils::tap::WireTap;
use moq_adapter::egress::{
    FetchWindow, FillSettings, MoqStandardTrackKind as Kind, PackagedMoqObject, SubscriptionRange,
    SubscriptionSettings,
};
use moq_formats::{
    primitives::{FullTrackName, Location, RequestId},
    transport::{
        error_codes::RequestErrorCode,
        messages::{FetchRequest, RequestUpdateMessage, SubscribeRequest, TrackStatusRequest},
        params::{GroupOrder, MessageParameter},
    },
};

use super::{
    MoqClientEngine, MoqClientEngineEvent, MoqPublishMode, MoqSessionMode, PeerTrackSubscription,
    PublishTrackState, Publisher, Transmission,
};

struct Fill {
    order: GroupOrder,
    window: FetchWindow,
}

impl Publisher {
    fn subscription_mut(&mut self, id: RequestId) -> Option<&mut PeerTrackSubscription> {
        self.subscribers
            .iter_mut()
            .find(|s| s.request_id == id)
            .or_else(|| {
                self.tracks.values_mut().find_map(|track| match track {
                    PublishTrackState::Accepted { subscription }
                        if subscription.request_id == id =>
                    {
                        Some(subscription)
                    }
                    _ => None,
                })
            })
    }
}

impl<T: WireTap> MoqClientEngine<T> {
    fn fetch_window(&self, kind: Kind, start: Location, end: Location) -> FetchWindow {
        let mut window = self.publisher.packager.fetch_window(kind, start, end);
        if self.uses_datagrams(kind) {
            window = window.with_datagram_delivery();
        }
        if self.publisher.drain.is_some()
            && let Some(last) = self.publisher.packager.largest_location(kind)
        {
            window = window.with_track_end(last);
        }
        window
    }

    fn prepare_fill(
        &self,
        kind: Kind,
        settings: Option<FillSettings>,
        largest: Option<Location>,
    ) -> Option<Fill> {
        let settings = settings?;
        let (start, end) = SubscriptionRange::fill(settings.filter, largest)?;
        Some(Fill {
            order: settings.order,
            window: self.fetch_window(kind, start, end),
        })
    }

    pub(in crate::engine) fn reject_peer(
        &mut self,
        id: RequestId,
        code: RequestErrorCode,
        reason: &'static str,
    ) {
        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.reject_request(id, code, reason);
        }
    }

    fn peer_track(&mut self, id: RequestId, track: &FullTrackName) -> Option<Kind> {
        if self.publisher.sealed() {
            self.reject_peer(id, RequestErrorCode::GoingAway, "publication ended");
            return None;
        }
        if !matches!(self.mode, MoqSessionMode::Push { .. }) {
            self.reject_peer(
                id,
                RequestErrorCode::NotSupported,
                "endpoint is not publishing",
            );
            return None;
        }
        let kind = track
            .name_str()
            .and_then(Kind::from_track_name)
            .filter(|_| track.namespace == self.namespace);
        if kind.is_none() {
            self.reject_peer(id, RequestErrorCode::DoesNotExist, "unknown track");
        }
        kind
    }

    pub(in crate::engine) fn on_peer_subscribe_requested(
        &mut self,
        now: Instant,
        req: SubscribeRequest,
    ) {
        let id = req.request_id;
        let Some(kind) = self.peer_track(id, &req.track) else {
            return;
        };
        if !matches!(
            self.mode,
            MoqSessionMode::Push {
                publish_mode: MoqPublishMode::PublishNamespace,
                ..
            }
        ) {
            self.reject_peer(
                id,
                RequestErrorCode::NotSupported,
                "endpoint is not publishing a namespace",
            );
            return;
        }
        if self.publisher.drain.is_some() && self.publisher.submitted_tail(kind) {
            self.reject_peer(id, RequestErrorCode::GoingAway, "track drained");
            return;
        }

        let largest = self.publisher.packager.largest_location(kind);
        let settings = SubscriptionSettings::new(&req);
        let fill = self.prepare_fill(kind, settings.fill(req.fill_parameters()), largest);
        let Some(alias) = self.driver.moqt_mut().and_then(|moqt| {
            moqt.accept_subscribe(
                id,
                &req.track,
                largest,
                kind.track_properties(req.include_properties()),
            )
        }) else {
            return;
        };
        let sub = PeerTrackSubscription {
            request_id: id,
            track_kind: kind,
            track_alias: alias,
            settings,
            range: SubscriptionRange::new(settings.filter, largest),
            live_after: largest,
        };
        self.publisher.subscribers.push(sub);
        self.send_fill(now, sub, id, fill);
        self.maybe_request_group(kind, largest, &req.parameters);
    }

    pub(in crate::engine) fn on_peer_update(
        &mut self,
        now: Instant,
        id: RequestId,
        update: RequestUpdateMessage,
    ) {
        // A cancellation may have arrived in the same transport batch.
        if !self
            .driver
            .moqt()
            .is_some_and(|moqt| moqt.update_active(id, update.request_id))
        {
            return;
        }
        let result = self.prepare_update(id, &update);
        let Some(moqt) = self.driver.moqt_mut() else {
            return;
        };
        match result {
            Ok((sub, largest, fill)) => {
                moqt.accept_update(id, update.request_id, largest);
                self.send_fill(now, sub, update.request_id, fill);
                self.maybe_request_group(sub.track_kind, largest, &update.parameters);
            }
            Err(code) => {
                moqt.reject_update(id, update.request_id, code);
                self.publisher.cancel(id);
            }
        }
    }

    fn prepare_update(
        &mut self,
        id: RequestId,
        update: &RequestUpdateMessage,
    ) -> Result<(PeerTrackSubscription, Option<Location>, Option<Fill>), RequestErrorCode> {
        if self.publisher.sealed() {
            return Err(RequestErrorCode::GoingAway);
        }
        let mut sub = self
            .publisher
            .subscription_mut(id)
            .copied()
            .ok_or(RequestErrorCode::DoesNotExist)?;
        let largest = self.publisher.packager.largest_location(sub.track_kind);
        let settings = sub.settings.updated(update);
        if update
            .parameters
            .iter()
            .any(|p| matches!(p, MessageParameter::LocationFilter(_)))
        {
            let range = SubscriptionRange::new(settings.filter, largest);
            if !range.is_subset_of(&sub.range) {
                return Err(RequestErrorCode::Unauthorized);
            }
            sub.range = range;
        }
        let fill = self.prepare_fill(
            sub.track_kind,
            settings.fill(update.fill_parameters()),
            largest,
        );
        if sub.settings.paused || fill.is_some() {
            sub.live_after = largest;
        }
        sub.settings = settings;
        *self
            .publisher
            .subscription_mut(id)
            .ok_or(RequestErrorCode::DoesNotExist)? = sub;
        Ok((sub, largest, fill))
    }

    fn maybe_request_group(
        &mut self,
        kind: Kind,
        largest: Option<Location>,
        params: &[MessageParameter],
    ) {
        if kind == Kind::Video && self.publisher.drain.is_none() && params.iter().any(|param| {
            matches!(param, MessageParameter::NewGroupRequest(next) if *next == 0 || largest.is_none_or(|loc| *next > loc.group.0))
        }) {
            self.pending_events.push(MoqClientEngineEvent::KeyframeRequested);
        }
    }

    fn send_fill(
        &mut self,
        now: Instant,
        sub: PeerTrackSubscription,
        id: RequestId,
        fill: Option<Fill>,
    ) {
        let Some(Fill { order, window }) = fill else {
            return;
        };
        if self
            .driver
            .moqt_mut()
            .is_some_and(|moqt| moqt.fulfill_fill(id, order, &window))
        {
            self.record_read(
                now,
                id,
                Transmission::Fill {
                    owner: sub.track_alias,
                    subscription: sub.request_id,
                    subgroup: window.subgroup_id(),
                },
                order,
                window.objects(),
            );
        }
    }

    fn record_read(
        &mut self,
        now: Instant,
        id: RequestId,
        transmission: Transmission,
        order: GroupOrder,
        objects: &[PackagedMoqObject],
    ) {
        // The cache is ascending. FETCH reverses only the group order.
        let mut groups = objects.chunk_by(|a, b| a.group_id == b.group_id);
        while let Some(group) = match order {
            GroupOrder::Ascending => groups.next(),
            GroupOrder::Descending => groups.next_back(),
        } {
            for obj in group {
                self.record_transmission(now, id, transmission, obj);
            }
        }
    }

    pub(in crate::engine) fn on_peer_fetch_requested(&mut self, now: Instant, req: FetchRequest) {
        let id = req.request_id;
        let Some(kind) = self.peer_track(id, &req.track) else {
            return;
        };
        let largest = self.publisher.packager.largest_location(kind);
        let Some((start, end)) = SubscriptionRange::fetch(req.filter(), largest) else {
            self.reject_peer(id, RequestErrorCode::InvalidRange, "invalid FETCH range");
            return;
        };
        let window = self.fetch_window(kind, start, end);
        let largest = largest.filter(|last| *last <= end);
        if self.driver.moqt_mut().is_some_and(|moqt| {
            moqt.fulfill_fetch(
                id,
                req.group_order(),
                largest,
                kind.track_properties(req.include_properties()),
                &window,
            )
        }) {
            self.record_read(
                now,
                id,
                Transmission::Fetch {
                    subgroup: window.subgroup_id(),
                },
                req.group_order(),
                window.objects(),
            );
        }
    }

    pub(in crate::engine) fn on_peer_track_status(&mut self, req: TrackStatusRequest) {
        let id = req.request_id;
        let Some(kind) = self.peer_track(id, &req.track) else {
            return;
        };
        let largest = self.publisher.packager.largest_location(kind);
        if let Some(moqt) = self.driver.moqt_mut() {
            moqt.accept_track_status(id, largest, kind.track_properties(req.include_properties()));
        }
    }
}
