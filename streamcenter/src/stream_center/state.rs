//! Read-only capability over the existing bounded command path. Directory
//! reads sample committed source views without sending commands to every source.
use std::sync::Arc;

use media_events::{
    Capacity, PublicationInfo, PublicationPhase, StreamCapacity, SubscriptionInfo, Versioned,
};
use stream_types::{MAX_STREAM_SEGMENT_BYTES, PublicationKey, StreamIdentifier};
use tokio::sync::Semaphore;

use super::{
    Charged, Dispatch, MEDIA_POOL_BYTES, PublicationSelector, StreamCenter, StreamCenterEvent,
    StreamCenterHandle, StreamSourceHandles, charge_reply, charge_rows, request,
    requests::TRACK_SNAPSHOT_BYTES,
};
use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    events::PublicationObservation,
};

#[derive(Clone, Debug)]
pub struct StreamCenterReader(Arc<Dispatch>);

impl StreamCenterHandle {
    /// Does not grant publication, subscription, or shutdown authority.
    pub fn reader(&self) -> StreamCenterReader {
        StreamCenterReader(self.0.clone())
    }
}

impl StreamCenterReader {
    /// One directory position, including closing generations. Each source
    /// revision is independent. This is not a cross-source transaction.
    pub async fn publications(&self) -> StreamCenterResult<Versioned<Vec<PublicationInfo>>> {
        request(&self.0, |result_sender| StreamCenterEvent::Publications {
            result_sender,
        })?
        .await
        .map(|(view, _bytes)| view)
    }

    /// Read the exact generation, including during drain. A same-name
    /// replacement cannot satisfy a stale key.
    pub async fn publication(
        &self,
        key: &PublicationKey,
    ) -> StreamCenterResult<Versioned<PublicationInfo>> {
        request(&self.0, |result_sender| StreamCenterEvent::Publication {
            key: key.clone(),
            result_sender,
        })?
        .await
        .map(|(view, _bytes)| view)
    }

    /// The source serializes this list with registration and release. Its
    /// revision is comparable only with the same generation's source view.
    /// A closing publication no longer admits commands to its source.
    pub async fn subscriptions(
        &self,
        key: &PublicationKey,
    ) -> StreamCenterResult<Versioned<Vec<SubscriptionInfo>>> {
        request(&self.0, |result_sender| StreamCenterEvent::Subscriptions {
            key: key.clone(),
            result_sender,
        })?
        .await
        .map(|(view, _bytes)| view)
    }

    /// Independent permit samples, never reservations or admission promises.
    pub async fn capacity(&self) -> StreamCenterResult<StreamCapacity> {
        request(&self.0, |result_sender| StreamCenterEvent::Capacity {
            result_sender,
        })?
        .await
    }
}

impl StreamSourceHandles {
    fn discoverable(&self) -> bool {
        // Unlike directory reads, discovery excludes draining generations.
        // An explicit close can precede its queued Stop, and an EOF can
        // terminate the source before the registry joins its task.
        self.phase == PublicationPhase::Active
            && self.ticket.lifetime.is_active()
            && !self.signal_sender.is_closed()
    }

    fn observation(&self, stream_id: StreamIdentifier) -> PublicationObservation {
        PublicationObservation {
            key: PublicationKey {
                stream_id,
                id: self.publication_id,
            },
            tracks: self.tracks.clone(),
            lifetime: self.ticket.lifetime.clone(),
            publisher: self.publisher_session.clone(),
        }
    }
}

impl StreamCenter {
    pub(super) fn current_publication(
        &self,
        stream_id: StreamIdentifier,
    ) -> Option<PublicationObservation> {
        let stream = self.streams.get(&stream_id)?;
        stream.discoverable().then(|| stream.observation(stream_id))
    }

    pub(super) fn current_publications(
        &self,
        selector: &PublicationSelector,
        limit: usize,
    ) -> StreamCenterResult<Charged<Vec<PublicationObservation>>> {
        match selector {
            PublicationSelector::All => self.observe_rows(self.streams.iter(), limit),
            PublicationSelector::App(app) => {
                self.observe_rows(self.streams.iter().filter(|(id, _)| id.app() == app), limit)
            }
            PublicationSelector::Exact(id) => {
                self.observe_rows(self.streams.get_key_value(id).into_iter(), limit)
            }
        }
    }

    fn observe_rows<'a>(
        &self,
        rows: impl Iterator<Item = (&'a StreamIdentifier, &'a StreamSourceHandles)> + Clone,
        limit: usize,
    ) -> StreamCenterResult<Charged<Vec<PublicationObservation>>> {
        // Only the two name segments are copied. Tracks, lifetime and publisher
        // are shared handles. No allocation is based on the caller's limit.
        const ROW_BYTES: usize = size_of::<PublicationObservation>() + 2 * MAX_STREAM_SEGMENT_BYTES;
        let active = rows.filter(|(_, stream)| stream.discoverable());
        let count = active.clone().take(limit.saturating_add(1)).count();
        if count > limit {
            return Err(StreamCenterError::ObservationLimitExceeded);
        }
        let permit = charge_rows(&self.reply_bytes, count, ROW_BYTES)?;
        // Registry membership is fixed during this command. A source can
        // concurrently become inactive, but it cannot become active again.
        let mut observations = Vec::with_capacity(count);
        observations.extend(active.map(|(id, stream)| stream.observation(id.clone())));
        Ok((observations, permit))
    }

    fn info(&self, id: &StreamIdentifier, stream: &StreamSourceHandles) -> PublicationInfo {
        PublicationInfo {
            key: PublicationKey {
                stream_id: id.clone(),
                id: stream.publication_id,
            },
            publisher: stream.publisher,
            started_at: stream.started_at,
            phase: stream.phase,
            source: stream.state.snapshot(),
            subscription_slots: Capacity {
                limit: self.limits.subscriptions_per_source,
                available: stream.subscriptions.available_permits(),
            },
        }
    }

    pub(super) fn publications(
        &self,
    ) -> StreamCenterResult<Charged<Versioned<Vec<PublicationInfo>>>> {
        let permit = charge_rows(
            &self.reply_bytes,
            self.streams.len(),
            TRACK_SNAPSHOT_BYTES as usize,
        )?;
        let value = self
            .streams
            .iter()
            .map(|(id, stream)| self.info(id, stream))
            .collect();
        Ok((
            Versioned {
                revision: self.catalog_revision,
                value,
            },
            permit,
        ))
    }

    pub(super) fn publication(
        &self,
        key: &PublicationKey,
    ) -> StreamCenterResult<Charged<Versioned<PublicationInfo>>> {
        let stream = self
            .streams
            .get(&key.stream_id)
            .ok_or_else(|| StreamCenterError::StreamNotFound(key.stream_id.clone()))?;
        if stream.publication_id != key.id {
            return Err(StreamCenterError::PublicationChanged);
        }
        let permit = charge_reply(&self.reply_bytes, TRACK_SNAPSHOT_BYTES as usize)?;
        let value = self.info(&key.stream_id, stream);
        Ok((
            Versioned {
                revision: self.catalog_revision,
                value,
            },
            permit,
        ))
    }

    pub(super) fn capacity(&self) -> StreamCapacity {
        let sample = |limit, pool: &Semaphore| Capacity {
            limit,
            available: pool.available_permits(),
        };
        StreamCapacity {
            publications: sample(self.limits.publications, &self.publications),
            subscriptions: sample(self.limits.subscriptions, &self.subscriptions),
            cache_bytes: sample(MEDIA_POOL_BYTES, &self.media.cache),
            delivery_bytes: sample(MEDIA_POOL_BYTES, &self.media.delivery),
        }
    }
}
