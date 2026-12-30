//! Receive negotiations are scoped to one capture. Configuration and
//! decision events can arrive in either order, with or without the SDP.
use std::sync::Arc;

use imbl::{HashMap, hashmap::Entry};

use super::ContainerConfigs;
use crate::{
    PacketId, RtpCodec, RtpEvidence, RtpLookup, RtpNegotiationId, RtpTrackConfig, RtpUnitLinks,
    RtxBinding, SignalingId, SnapshotVec, TapUnitBinding, TapUnitConflict, TransportId,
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
    #[error("transport event {0:?} has an inconsistent RTP selection")]
    Configuration(TransportId),
    #[error("RTX evidence conflicts with the selected receiver")]
    Receiver(#[from] TapUnitConflict),
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RtpIndex {
    pub(crate) observations: HashMap<TransportId, RtpObservation>,
    pub(crate) descriptions: HashMap<SignalingId, RtpNegotiationId>,
    negotiations: HashMap<RtpNegotiationId, Scope<SignalingId>>,
    tracks: HashMap<(RtpNegotiationId, u64), Track>,
}

#[derive(Debug, Clone, Default)]
struct Track {
    scope: Scope<TransportId>,
    rtx: RtxBinding,
}

impl Track {
    fn constrain(&mut self, requirement: RtxBinding) -> Result<(), RtpConflict> {
        // A second definition is visible as a conflict. Do not choose one
        // of the competing mappings to validate subsequent payloads.
        if self.scope.definition != RtpLookup::Conflict {
            self.rtx = self.rtx.merge(requirement)?;
        }
        Ok(())
    }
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
            .map_or(RtpLookup::Missing, |track| track.scope.definition)
    }

    pub(crate) fn events(
        &self,
        id: RtpNegotiationId,
        key: Option<u64>,
    ) -> Option<&SnapshotVec<TransportId>> {
        match key {
            None => Some(&self.negotiations.get(&id)?.events),
            Some(key) => Some(&self.tracks.get(&(id, key))?.scope.events),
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

    /// The bounded link set belongs to a receive decision. A configuration
    /// has no physical input.
    pub fn record_rtp_transport(
        &mut self,
        event: TransportId,
        observation: RtpObservation,
        units: Option<RtpUnitLinks<TapUnitBinding<PacketId>>>,
    ) -> Result<RtpUpdate, RtpConflict> {
        if self.local_delivery.contains_key(&event) {
            return Err(RtpConflict::Transport(event));
        }
        let entry = match self.rtp.observations.entry(event) {
            Entry::Occupied(entry) if *entry.get() == observation => {
                return Ok(RtpUpdate::Stable);
            }
            Entry::Occupied(_) => return Err(RtpConflict::Transport(event)),
            Entry::Vacant(entry) => entry,
        };
        let (negotiation, key, mut rtx) = match &observation {
            RtpObservation::Configured(config) => {
                if !config.map_codec(|codec| codec.media).is_consistent() {
                    return Err(RtpConflict::Configuration(event));
                }
                (
                    config.negotiation,
                    config.track_key,
                    RtxBinding::configured(config),
                )
            }
            RtpObservation::Decision(evidence) => match evidence.negotiation {
                Some(id) => {
                    let rtx = if evidence.decision.rtx_header().is_some() {
                        RtxBinding::Required
                    } else {
                        RtxBinding::Unknown
                    };
                    (id, evidence.track_key, rtx)
                }
                None => {
                    // An earlier event may have identified this very unit's
                    // receiver. Check the new header without binding this
                    // event or creating a reverse link for it.
                    if let Some(links) = units
                        && let Some((id, key, requirement)) = links.input().rtx_binding()
                        && let Some(track) = self.rtp.tracks.get_mut(&(id, key))
                    {
                        track.constrain(requirement)?;
                    }
                    entry.insert(observation);
                    return Ok(RtpUpdate::Stable);
                }
            },
        };
        // Stage both the input and generation before registering the event.
        // A conflicting second unit must leave the earlier lookup unchanged.
        for unit in units.into_iter().flat_map(RtpUnitLinks::links) {
            if let Some((id, unit_key, requirement)) = unit.rtx_binding() {
                if (id, unit_key) != (negotiation, key) {
                    return Err(TapUnitConflict::Receiver.into());
                }
                rtx = rtx.merge(requirement)?;
            }
        }
        let track = self.rtp.tracks.entry((negotiation, key)).or_default();
        if matches!(observation, RtpObservation::Decision(_))
            || track.scope.definition == RtpLookup::Missing
        {
            track.constrain(rtx)?;
        }
        let update = match entry.insert(observation) {
            RtpObservation::Configured(_) => track.scope.define(event),
            RtpObservation::Decision(_) => RtpUpdate::Stable,
        };
        track.scope.events.push(event);
        self.rtp
            .negotiations
            .entry(negotiation)
            .or_default()
            .events
            .push(event);
        Ok(update)
    }

    /// A late outer packet may be the first evidence of the actual RTX PT.
    /// Check it before storing any bytes or satisfying any waiters.
    pub fn record_rtp_packet(
        &mut self,
        unit: &TapUnitBinding<PacketId>,
    ) -> Result<(), RtpConflict> {
        if let Some((id, key, requirement)) = unit.rtx_binding()
            && let Some(track) = self.rtp.tracks.get_mut(&(id, key))
        {
            track.constrain(requirement)?;
        }
        Ok(())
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
