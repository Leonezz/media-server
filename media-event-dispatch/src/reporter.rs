use media_events::{
    Consumer, EventKind, MediaEvent, PrimaryTracks, PublicationEnd, Publisher, ServerState,
    SourceState, StateRevision, SubscriptionEnd, Versioned, VideoLayers, relay,
};
use std::time::SystemTime;
use stream_types::{PublicationKey, SubscriptionId};
use uuid::Uuid;

use crate::Reporter;

/// The position of one committed change. Only the owner advances it.
/// Typed reporters build payloads lazily, after checking route capacity.
#[must_use]
pub struct Commit<'a> {
    pub(crate) reporter: &'a Reporter,
    pub(crate) revision: StateRevision,
}

impl Reporter {
    /// For owners that already serialize state in a command loop, e.g. the
    /// publication directory. Advance even if no observer is installed.
    pub fn commit(&self, revision: &mut StateRevision) -> Commit<'_> {
        Commit {
            reporter: self,
            revision: revision.advance(),
        }
    }
}

impl Commit<'_> {
    pub fn published(
        self,
        key: &PublicationKey,
        publisher: Publisher,
        started_at: SystemTime,
        initial: &SourceState,
    ) {
        self.reporter
            .send(EventKind::Publication, || MediaEvent::Published {
                catalog_revision: self.revision,
                key: key.clone(),
                publisher,
                started_at,
                tracks: initial.tracks.clone(),
                layers: initial.layers.clone(),
            });
    }

    pub fn closing(self, key: &PublicationKey) {
        self.reporter
            .send(EventKind::Publication, || MediaEvent::Closing {
                catalog_revision: self.revision,
                key: key.clone(),
            });
    }

    pub fn unpublished(self, key: &PublicationKey, reason: PublicationEnd) {
        self.reporter
            .send(EventKind::Publication, || MediaEvent::Unpublished {
                catalog_revision: self.revision,
                key: key.clone(),
                reason,
            });
    }

    pub fn tracks_changed(self, key: &PublicationKey, tracks: PrimaryTracks, layers: VideoLayers) {
        self.reporter
            .send(EventKind::Tracks, || MediaEvent::TracksChanged {
                state_revision: self.revision,
                key: key.clone(),
                tracks,
                layers,
            });
    }

    pub fn subscribed(
        self,
        key: &PublicationKey,
        id: SubscriptionId,
        consumer: Consumer,
        count: usize,
    ) {
        self.reporter
            .send(EventKind::Subscription, || MediaEvent::Subscribed {
                state_revision: self.revision,
                key: key.clone(),
                id,
                consumer,
                count,
            });
    }

    pub fn unsubscribed(
        self,
        key: &PublicationKey,
        id: SubscriptionId,
        reason: SubscriptionEnd,
        count: usize,
    ) {
        self.reporter
            .send(EventKind::Subscription, || MediaEvent::Unsubscribed {
                state_revision: self.revision,
                key: key.clone(),
                id,
                reason,
                count,
            });
    }

    pub fn relay_changed(self, job: &relay::Job, state: relay::State) {
        self.reporter
            .send(EventKind::Relay, || MediaEvent::RelayChanged {
                state_revision: self.revision,
                job: job.clone(),
                state,
            });
    }

    pub fn relay_removed(self, id: &str, revision: Uuid) {
        self.reporter
            .send(EventKind::Relay, || MediaEvent::RelayRemoved {
                catalog_revision: self.revision,
                id: id.to_owned(),
                revision,
            });
    }

    pub fn server(self, state: ServerState) {
        self.reporter.send(EventKind::Server, || {
            MediaEvent::Server(Versioned {
                revision: self.revision,
                value: state,
            })
        });
    }
}
