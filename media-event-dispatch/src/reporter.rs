use std::collections::HashMap;

use codec_identity::VideoCodecCommon;
use media_events::{
    Consumer, EventKind, MediaEvent, PrimaryTracks, PublicationEnd, Publisher, ServerState,
    SubscriptionEnd, relay,
};
use stream_types::{PublicationKey, SubscriptionId, TrackState};
use uuid::Uuid;

use crate::Reporter;

impl Reporter {
    pub fn published(&self, key: &PublicationKey, publisher: Publisher, tracks: PrimaryTracks) {
        self.send(EventKind::Publication, || MediaEvent::Published {
            key: key.clone(),
            publisher,
            tracks,
        });
    }

    pub fn closing(&self, key: &PublicationKey) {
        self.send(EventKind::Publication, || MediaEvent::Closing {
            key: key.clone(),
        });
    }

    pub fn unpublished(&self, key: &PublicationKey, reason: PublicationEnd) {
        self.send(EventKind::Publication, || MediaEvent::Unpublished {
            key: key.clone(),
            reason,
        });
    }

    pub fn tracks_changed(
        &self,
        key: &PublicationKey,
        tracks: PrimaryTracks,
        layers: &HashMap<String, TrackState<VideoCodecCommon>>,
    ) {
        self.send(EventKind::Tracks, || MediaEvent::TracksChanged {
            key: key.clone(),
            tracks,
            layers: layers.clone(),
        });
    }

    pub fn subscribed(
        &self,
        key: &PublicationKey,
        id: SubscriptionId,
        consumer: Consumer,
        count: usize,
    ) {
        self.send(EventKind::Subscription, || MediaEvent::Subscribed {
            key: key.clone(),
            id,
            consumer,
            count,
        });
    }

    pub fn unsubscribed(
        &self,
        key: &PublicationKey,
        id: SubscriptionId,
        reason: SubscriptionEnd,
        count: usize,
    ) {
        self.send(EventKind::Subscription, || MediaEvent::Unsubscribed {
            key: key.clone(),
            id,
            reason,
            count,
        });
    }

    pub fn relay_changed(&self, job: &relay::Job, state: relay::State) {
        self.send(EventKind::Relay, || MediaEvent::RelayChanged {
            job: job.clone(),
            state,
        });
    }

    pub fn relay_removed(&self, id: &str, revision: Uuid) {
        self.send(EventKind::Relay, || MediaEvent::RelayRemoved {
            id: id.to_owned(),
            revision,
        });
    }

    pub fn server(&self, state: ServerState) {
        self.send(EventKind::Server, || MediaEvent::Server(state));
    }
}
