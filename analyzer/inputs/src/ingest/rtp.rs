//! Receive negotiations are scoped to one capture. Configuration and
//! decision events can arrive in either order, with or without the SDP.
use std::sync::Arc;

use imbl::{HashMap, hashmap::Entry};

use super::ContainerConfigs;
use crate::{
    PacketId, RtpCodec, RtpEvidence, RtpLookup, RtpNegotiationId, RtpTrackConfig, SignalingId,
    SnapshotVec, TransportId,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtpObservation {
    /// Keep infrequent payload maps out of the per-packet allocation.
    Configured(Arc<RtpTrackConfig<RtpCodec>>),
    Decision(RtpEvidence),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtpUpdate {
    /// All earlier lookups are unchanged, including on an exact retry.
    Stable,
    /// A newly observed definition changed a lookup on an earlier event.
    Rebound,
}

/// Reusing an event ID is a registration error. Distinct events claiming
/// the same definition both survive, with RtpLookup::Conflict on lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RtpConflict {
    #[error("transport event {0:?} already has different evidence")]
    Transport(TransportId),
    #[error("signaling event {0:?} already identifies another negotiation")]
    Signaling(SignalingId),
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RtpIndex {
    pub(crate) observations: HashMap<TransportId, RtpObservation>,
    pub(crate) descriptions: HashMap<SignalingId, RtpNegotiationId>,
    negotiations: HashMap<RtpNegotiationId, Scope<SignalingId>>,
    tracks: HashMap<(RtpNegotiationId, u64), Scope<TransportId>>,
}

/// Keep one reverse list per negotiation and one per selected track.
/// A missing definition need not prevent observations from being indexed.
#[derive(Debug, Clone)]
struct Scope<T> {
    definition: RtpLookup<T>,
    events: SnapshotVec<TransportId>,
}

impl<T> Default for Scope<T> {
    fn default() -> Self {
        Self {
            definition: RtpLookup::Missing,
            events: SnapshotVec::default(),
        }
    }
}

impl<T> Scope<T> {
    /// Called only on first registration of a distinct event.
    fn define(&mut self, id: T) -> RtpUpdate {
        match self.definition {
            RtpLookup::Missing => {
                self.definition = RtpLookup::Unique(id);
                if self.events.is_empty() {
                    RtpUpdate::Stable
                } else {
                    RtpUpdate::Rebound
                }
            }
            RtpLookup::Unique(_) => {
                self.definition = RtpLookup::Conflict;
                RtpUpdate::Rebound
            }
            RtpLookup::Conflict => RtpUpdate::Stable,
        }
    }
}

impl RtpIndex {
    pub(crate) fn remote_sdp(&self, id: RtpNegotiationId) -> RtpLookup<SignalingId> {
        self.negotiations
            .get(&id)
            .map_or(RtpLookup::Missing, |s| s.definition)
    }

    pub(crate) fn configuration(&self, id: RtpNegotiationId, key: u64) -> RtpLookup<TransportId> {
        self.tracks
            .get(&(id, key))
            .map_or(RtpLookup::Missing, |s| s.definition)
    }

    pub(crate) fn events(
        &self,
        id: RtpNegotiationId,
        key: Option<u64>,
    ) -> Option<&SnapshotVec<TransportId>> {
        match key {
            None => Some(&self.negotiations.get(&id)?.events),
            Some(key) => Some(&self.tracks.get(&(id, key))?.events),
        }
    }
}

impl ContainerConfigs {
    pub fn record_rtp_description(
        &mut self,
        signal: SignalingId,
        negotiation: RtpNegotiationId,
    ) -> Result<RtpUpdate, RtpConflict> {
        match self.rtp.descriptions.entry(signal) {
            Entry::Occupied(entry) if *entry.get() == negotiation => Ok(RtpUpdate::Stable),
            Entry::Occupied(_) => Err(RtpConflict::Signaling(signal)),
            Entry::Vacant(entry) => {
                entry.insert(negotiation);
                Ok(self
                    .rtp
                    .negotiations
                    .entry(negotiation)
                    .or_default()
                    .define(signal))
            }
        }
    }

    pub fn record_rtp_transport(
        &mut self,
        event: TransportId,
        observation: RtpObservation,
    ) -> Result<RtpUpdate, RtpConflict> {
        if self.local_delivery.contains_key(&event) {
            return Err(RtpConflict::Transport(event));
        }
        let observation = match self.rtp.observations.entry(event) {
            Entry::Occupied(entry) if *entry.get() == observation => {
                return Ok(RtpUpdate::Stable);
            }
            Entry::Occupied(_) => return Err(RtpConflict::Transport(event)),
            Entry::Vacant(entry) => entry.insert(observation),
        };
        let (negotiation, key) = match observation {
            RtpObservation::Configured(config) => (config.negotiation, config.track_key),
            RtpObservation::Decision(decision) => match decision.negotiation {
                Some(id) => (id, decision.track_key),
                None => return Ok(RtpUpdate::Stable),
            },
        };
        let track = self.rtp.tracks.entry((negotiation, key)).or_default();
        let update = match observation {
            RtpObservation::Configured(_) => track.define(event),
            RtpObservation::Decision(_) => RtpUpdate::Stable,
        };
        track.events.push(event);
        self.rtp
            .negotiations
            .entry(negotiation)
            .or_default()
            .events
            .push(event);
        Ok(update)
    }

    /// Resolve a late datagram only through the original capture unit.
    pub fn link_rtp_packet(&mut self, record: TransportId, unit: u64, packet: PacketId) {
        if let Some(RtpObservation::Decision(evidence)) = self.rtp.observations.get_mut(&record)
            && evidence.unit == unit
            && evidence.packet_id.is_none()
        {
            evidence.packet_id = Some(packet);
        }
    }
}
