//! Read-only capability over the existing bounded command path. Directory
//! reads sample committed source views without sending commands to every source.
use std::sync::Arc;

use media_events::{
    Capacity, PublicationInfo, PublicationPhase, StreamCapacity, SubscriptionInfo, Versioned,
};
use stream_types::{PublicationKey, StreamIdentifier};
use tokio::sync::Semaphore;

use super::{
    Charged, Dispatch, MEDIA_POOL_BYTES, StreamCenter, StreamCenterEvent, StreamCenterHandle,
    StreamSourceHandles, charge_reply, charge_rows, request, requests::TRACK_SNAPSHOT_BYTES,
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

impl StreamCenter {
    pub(super) fn current_publication(
        &self,
        stream_id: StreamIdentifier,
    ) -> Option<PublicationObservation> {
        let stream = self.streams.get(&stream_id)?;
        // Unlike directory reads, discovery excludes draining generations.
        // An explicit close can precede its queued Stop, and an EOF can
        // terminate the source before the registry joins its task.
        if stream.phase != PublicationPhase::Active
            || !stream.ticket.lifetime.is_active()
            || stream.signal_sender.is_closed()
        {
            return None;
        }
        Some(PublicationObservation {
            key: PublicationKey {
                stream_id,
                id: stream.publication_id,
            },
            tracks: stream.tracks.clone(),
            lifetime: stream.ticket.lifetime.clone(),
            publisher: stream.publisher_session.clone(),
        })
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
