use std::fmt;
use uuid::Uuid;

use crate::StreamIdentifier;

/// Identity of a single publication. The center assigns a fresh UUID at registration.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default)]
pub struct PublicationId(Uuid);

/// Identity of one registration on a publication, independent of any transport session.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct SubscriptionId(Uuid);

impl From<Uuid> for PublicationId {
    fn from(value: Uuid) -> Self {
        Self(value)
    }
}

impl From<Uuid> for SubscriptionId {
    fn from(value: Uuid) -> Self {
        Self(value)
    }
}

impl fmt::Display for SubscriptionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Display for PublicationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Both fields must match before applying a late operation to a named stream.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PublicationKey {
    pub stream_id: StreamIdentifier,
    pub id: PublicationId,
}

/// Comparable only for the same track and RID of one publication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackRevision(pub u64);

/// Unknown is distinct from an explicitly absent track (e.g. a video-only offer).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TrackState<C> {
    #[default]
    Unknown,
    Absent,
    Present {
        codec: C,
        revision: TrackRevision,
    },
}

impl<C: Copy> TrackState<C> {
    pub fn codec(&self) -> Option<C> {
        match self {
            Self::Present { codec, .. } => Some(*codec),
            _ => None,
        }
    }

    pub fn revision(&self) -> Option<TrackRevision> {
        match self {
            Self::Present { revision, .. } => Some(*revision),
            _ => None,
        }
    }

    /// Advance the revision exactly when the decoder configuration changed.
    pub fn observe(&mut self, codec: C, changed: bool) {
        let revision = self.revision().map_or(0, |revision| revision.0);
        *self = Self::Present {
            codec,
            revision: TrackRevision(revision + u64::from(changed)),
        };
    }
}
