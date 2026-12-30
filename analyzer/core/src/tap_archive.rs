//! Read-only navigation of a single, committed JSONL archive. The archive
//! digest scopes all event and session IDs. No media records or packet
//! identities can be reconstructed from these redacted observations.

use std::{
    collections::{HashMap, hash_map::Entry},
    fs::File,
    io::{self, BufRead, BufReader, Read},
    num::NonZeroU64,
    path::Path,
    slice,
};

use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

use stream_types::delivery::QueueFrameRole;
pub use stream_types::rtp::RtpNegotiationId;
pub use stream_types::tap_archive::{
    DeliveryStep, SessionRole, TAP_VERSION, TapRecord, TapSummary, UnitStatus,
};
use stream_types::tap_archive::{Direction, MAX_LINE_BYTES, PacketSummary, RtpSource};

use crate::{
    CaptureLimits, RtpDecision, RtpUnitLinks, RtxBinding, TapUnitBinding, TapUnitConflict,
    TapUnitKind,
};

#[derive(Debug, Clone, Copy)]
pub struct TapLimits {
    /// Includes the line delimiters.
    pub max_bytes: usize,
    pub max_records: usize,
    pub max_sessions: usize,
    /// Frame, submission, unit, negotiation and receiver links. Repeated
    /// contributions cost one each even when they share a reverse lookup.
    pub max_links: usize,
}

impl Default for TapLimits {
    fn default() -> Self {
        let limits = CaptureLimits::default();
        Self {
            max_bytes: limits.max_bytes,
            max_records: limits.max_records,
            max_sessions: 4096,
            max_links: 1_000_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapLimit {
    Bytes,
    LineBytes,
    Records,
    Sessions,
    Links,
}

/// A decoder can include untrusted keys, values and even credentials in
/// its error text. Retain only its position, including in Debug and sources.
#[derive(Debug, Error)]
pub enum TapArchiveError {
    #[error("could not read tap archive at line {line}")]
    Read {
        line: usize,
        #[source]
        source: io::Error,
    },
    #[error("empty tap archive")]
    Empty,
    #[error("tap archive {limit:?} budget exceeded at line {line}")]
    Limit { line: usize, limit: TapLimit },
    #[error("uncommitted tap archive row at line {line} (missing newline)")]
    Truncated { line: usize },
    #[error("invalid or unsupported tap record at line {line}, column {column}")]
    Invalid { line: usize, column: usize },
    #[error("non-contiguous tap event sequence at line {line}")]
    Sequence { line: usize },
    #[error("tap session changed role at line {line}")]
    Role { line: usize },
    #[error("duplicate tap unit in the same session at line {line}")]
    DuplicateUnit { line: usize },
    #[error("RTP receive evidence conflicts with the transport unit at line {line}")]
    RtpTransport { line: usize },
    #[error("RTP evidence conflicts with the receiver identity or mapping at line {line}")]
    RtpReceiver { line: usize },
    #[error("conflicting tap submission in the same session at line {line}")]
    Submission { line: usize },
    #[error("duplicate RTP track configuration in the same negotiation at line {line}")]
    DuplicateTrack { line: usize },
    #[error("invalid or duplicate remote SDP for an RTP negotiation at line {line}")]
    RemoteDescription { line: usize },
}

/// Each lookup beyond the archive timeline requires an explicit session.
/// A zero frame or unit is a real identity.
#[derive(Debug, Clone, Copy)]
pub enum TapSelection {
    Archive,
    Session(NonZeroU64, TapFocus),
}

#[derive(Debug, Clone, Copy)]
pub enum TapFocus {
    Timeline,
    Frame(u64),
    Unit(u64),
    Event(NonZeroU64),
    /// With a track key this returns only the configuration and decisions
    /// carrying that exact key. An SDP has no selected track of its own.
    Negotiation {
        id: RtpNegotiationId,
        track_key: Option<u64>,
    },
}

/// Observed links within one session. Remote signaling can be absent on
/// standalone receivers, and an SDP can precede a failed negotiation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RtpBinding {
    Description {
        recorded_configs: usize,
    },
    Configured {
        remote_sdp_event_seq: Option<NonZeroU64>,
        recorded_decisions: usize,
    },
    Bound {
        remote_sdp_event_seq: Option<NonZeroU64>,
        config_event_seq: NonZeroU64,
    },
    Unknown {
        remote_sdp_event_seq: Option<NonZeroU64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitRole {
    Transport,
    Contribution,
    Input,
    Generation,
    InputAndGeneration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeliveryPeer {
    Recorded { event_seq: NonZeroU64 },
    MissingSubmission,
    MissingOutcome,
}

/// The lineage observation for a frame. Multiple candidates are ambiguous
/// even on a page containing just one of them. Submission and flush never
/// establish a frame's origin.
#[derive(Debug, Default, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FrameOrigin {
    #[default]
    Unknown,
    Observed {
        event_seq: NonZeroU64,
        unit_status: UnitStatus,
        missing_unit_refs: usize,
    },
    Ambiguous,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct FrameSource {
    pub frame_seq: u64,
    #[serde(flatten)]
    pub origin: FrameOrigin,
}

#[derive(Debug, Serialize)]
pub struct TapEventRef<'a> {
    #[serde(flatten)]
    pub record: &'a TapRecord,
    /// Available only for a queue event selected by a particular frame.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_frame_role: Option<QueueFrameRole>,
    /// The role of the selected unit, independent of admission or delivery.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit_role: Option<UnitRole>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtp_binding: Option<RtpBinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_peer: Option<DeliveryPeer>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub frame_sources: Vec<FrameSource>,
    /// Missing physical observations in reference order. The producer's
    /// list and unit_status stay intact even when no matching event exists.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_unit_ids: Vec<u64>,
}

impl TapEventRef<'_> {
    pub fn unknown_configuration(&self) -> bool {
        matches!(
            self.rtp_binding,
            Some(
                RtpBinding::Unknown { .. }
                    | RtpBinding::Description {
                        recorded_configs: 0
                    }
            )
        )
    }

    /// Coverage of direct and referenced frame units, including off-page lineage.
    pub fn unit_statuses(&self) -> impl Iterator<Item = UnitStatus> {
        let direct = match &self.record.summary {
            TapSummary::FrameLineage { unit_status, .. } => Some(*unit_status),
            _ => None,
        };
        direct
            .into_iter()
            .chain(self.frame_sources.iter().map(|frame| match frame.origin {
                FrameOrigin::Observed { unit_status, .. } => unit_status,
                FrameOrigin::Unknown | FrameOrigin::Ambiguous => UnitStatus::Unknown,
            }))
    }

    pub fn missing_event(&self) -> bool {
        !self.missing_unit_ids.is_empty()
            || matches!(
                self.rtp_binding,
                Some(
                    RtpBinding::Bound {
                        remote_sdp_event_seq: None,
                        ..
                    } | RtpBinding::Configured {
                        remote_sdp_event_seq: None,
                        ..
                    }
                )
            )
            || self.frame_sources.iter().any(|frame| {
                matches!(
                    frame.origin,
                    FrameOrigin::Unknown
                        | FrameOrigin::Observed {
                            missing_unit_refs: 1..,
                            ..
                        }
                )
            })
            || matches!(
                self.delivery_peer,
                Some(DeliveryPeer::MissingSubmission | DeliveryPeer::MissingOutcome)
            )
    }
}

pub struct TapArchive {
    records: Vec<TapRecord>,
    sessions: HashMap<NonZeroU64, SessionIndex>,
    sha256: String,
}

struct SessionIndex {
    role: SessionRole,
    timeline: Vec<usize>,
    frames: HashMap<u64, FrameIndex>,
    units: HashMap<u64, UnitIndex>,
    submissions: HashMap<u64, Submission>,
    negotiations: HashMap<RtpNegotiationId, NegotiationIndex>,
}

#[derive(Default)]
struct NegotiationIndex {
    remote_sdp: Option<NonZeroU64>,
    recorded_configs: usize,
    events: Vec<usize>,
    tracks: HashMap<u64, TrackIndex>,
}

#[derive(Default)]
struct TrackIndex {
    configuration: Option<NonZeroU64>,
    rtx: RtxBinding,
    events: Vec<usize>,
}

impl TrackIndex {
    fn constrain_rtx(&mut self, binding: RtxBinding, line: usize) -> Result<(), TapArchiveError> {
        self.rtx = self
            .rtx
            .merge(binding)
            .map_err(|_| TapArchiveError::RtpReceiver { line })?;
        Ok(())
    }
}

#[derive(Default)]
struct FrameIndex {
    events: Vec<usize>,
    origin: FrameOrigin,
}

#[derive(Default)]
struct UnitIndex {
    binding: TapUnitBinding<()>,
    events: Vec<usize>,
}

impl UnitIndex {
    fn insert(
        &mut self,
        summary: &TapSummary,
        role: UnitRole,
        pos: usize,
    ) -> Result<(), TapArchiveError> {
        let line = pos + 1;
        let at_line = |conflict| match conflict {
            TapUnitConflict::Duplicate => TapArchiveError::DuplicateUnit { line },
            TapUnitConflict::Transport => TapArchiveError::RtpTransport { line },
            TapUnitConflict::Receiver => TapArchiveError::RtpReceiver { line },
        };
        if role == UnitRole::Transport {
            let kind = match summary {
                TapSummary::TransportUnit {
                    direction: Direction::Rx,
                    packet:
                        PacketSummary::Rtp {
                            ssrc,
                            seq,
                            payload_type,
                            is_rtx,
                            ..
                        },
                    ..
                } => TapUnitKind::received_rtp(*ssrc, *seq, *payload_type, *is_rtx),
                _ => TapUnitKind::Other,
            };
            self.binding = self.binding.observe(kind, ()).map_err(at_line)?;
        } else if let Some((source, decision)) = rtp_observation(summary) {
            self.binding = self
                .binding
                .claim(
                    source.track_key,
                    source.negotiation,
                    (role != UnitRole::Generation).then_some(decision),
                )
                .map_err(at_line)?;
        }
        // Each append sees the current row last, even for [1, 2, 1].
        if self.events.last() != Some(&pos) {
            self.events.push(pos);
        }
        Ok(())
    }
}

struct Submission {
    frame_seq: u64,
    submitted: Option<NonZeroU64>,
    outcome: Option<NonZeroU64>,
}

impl TapArchive {
    pub fn open(path: &Path) -> Result<Self, TapArchiveError> {
        let file = File::open(path).map_err(|source| TapArchiveError::Read { line: 1, source })?;
        Self::read(BufReader::new(file), TapLimits::default())
    }

    /// Import atomically. LF commits a row, even when the final JSON value
    /// would already parse without it. Raw input is buffered one row at a time.
    pub fn read(mut input: impl BufRead, limits: TapLimits) -> Result<Self, TapArchiveError> {
        let mut records = Vec::new();
        let mut sessions = HashMap::new();
        let mut bytes_left = limits.max_bytes;
        let mut links_left = limits.max_links;
        let mut digest = Sha256::new();
        let mut buf = Vec::new();
        loop {
            let line = records.len() + 1;
            let exceeded = |limit| TapArchiveError::Limit { line, limit };
            // One byte beyond a budget distinguishes exact EOF from overflow.
            // The line bound leaves room for CRLF.
            let cap = if records.len() == limits.max_records {
                1
            } else {
                (MAX_LINE_BYTES + 2).min(bytes_left.saturating_add(1))
            };
            buf.clear();
            let len = Read::by_ref(&mut input)
                .take(cap as u64)
                .read_until(b'\n', &mut buf)
                .map_err(|source| TapArchiveError::Read { line, source })?;
            if len == 0 {
                break;
            }
            bytes_left = bytes_left
                .checked_sub(len)
                .ok_or_else(|| exceeded(TapLimit::Bytes))?;
            if records.len() == limits.max_records {
                return Err(exceeded(TapLimit::Records));
            }
            let row = buf.strip_suffix(b"\n").unwrap_or(&buf);
            let row = row.strip_suffix(b"\r").unwrap_or(row);
            if row.len() > MAX_LINE_BYTES {
                return Err(exceeded(TapLimit::LineBytes));
            }
            if !buf.ends_with(b"\n") {
                return Err(TapArchiveError::Truncated { line });
            }
            let record: TapRecord =
                serde_json::from_slice(row).map_err(|error| TapArchiveError::Invalid {
                    line,
                    column: error.column(),
                })?;
            if record.event_seq.get() != line as u64 {
                return Err(TapArchiveError::Sequence { line });
            }
            let full = sessions.len() == limits.max_sessions;
            let index = match sessions.entry(record.session_id) {
                Entry::Vacant(_) if full => return Err(exceeded(TapLimit::Sessions)),
                Entry::Vacant(slot) => slot.insert(SessionIndex::new(record.session_role)),
                Entry::Occupied(slot) => slot.into_mut(),
            };
            index.insert(&record, records.len(), &mut links_left)?;
            records.push(record);
            digest.update(&buf);
        }
        if records.is_empty() {
            return Err(TapArchiveError::Empty);
        }
        // A tap may report the source after the sink. Resolve once per
        // lineage, without copying its unit list on every header replay.
        for session in sessions.values_mut() {
            session.resolve_origins(&records);
        }
        Ok(Self {
            records,
            sessions,
            sha256: format!("{:x}", digest.finalize()),
        })
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Results are in archive order, independent of wall time and the
    /// relative order in which a contribution and its observation arrived.
    pub fn select(
        &self,
        selection: TapSelection,
    ) -> impl ExactSizeIterator<Item = TapEventRef<'_>> {
        let (positions, focus) = match selection {
            TapSelection::Archive => (None, TapFocus::Timeline),
            TapSelection::Session(id, focus) => (
                Some(
                    self.sessions
                        .get(&id)
                        .map_or(&[][..], |index| index.positions(focus)),
                ),
                focus,
            ),
        };
        let len = positions.map_or(self.records.len(), <[_]>::len);
        (0..len).map(move |i| {
            let record = &self.records[positions.map_or(i, |rows| rows[i])];
            self.sessions[&record.session_id].view(record, focus)
        })
    }
}

impl SessionIndex {
    fn new(role: SessionRole) -> Self {
        Self {
            role,
            timeline: Vec::new(),
            frames: HashMap::new(),
            units: HashMap::new(),
            submissions: HashMap::new(),
            negotiations: HashMap::new(),
        }
    }

    fn insert(
        &mut self,
        row: &TapRecord,
        pos: usize,
        left: &mut usize,
    ) -> Result<(), TapArchiveError> {
        let line = pos + 1;
        if row.session_role != self.role {
            return Err(TapArchiveError::Role { line });
        }
        let mut charge = || {
            *left = left.checked_sub(1).ok_or(TapArchiveError::Limit {
                line,
                limit: TapLimit::Links,
            })?;
            Ok::<_, TapArchiveError>(())
        };
        self.timeline.push(pos);
        for (id, role) in unit_links(&row.summary) {
            charge()?;
            let unit = self.units.entry(id).or_default();
            unit.insert(&row.summary, role, pos)?;
            if role != UnitRole::Contribution
                && let Some((negotiation, key, rtx)) = unit.binding.rtx_binding()
            {
                self.negotiations
                    .entry(negotiation)
                    .or_default()
                    .tracks
                    .entry(key)
                    .or_default()
                    .constrain_rtx(rtx, line)?;
            }
        }
        for seq in frame_links(&row.summary) {
            charge()?;
            self.frames.entry(seq).or_default().events.push(pos);
        }
        if let Some((id, track_key)) = negotiation_key(&row.summary) {
            charge()?;
            let negotiation = self.negotiations.entry(id).or_default();
            negotiation.events.push(pos);
            if let Some(key) = track_key {
                charge()?;
                let track = negotiation.tracks.entry(key).or_default();
                track.events.push(pos);
                if let TapSummary::RtpTrackConfigured(config) = &row.summary {
                    if track.configuration.replace(row.event_seq).is_some() {
                        return Err(TapArchiveError::DuplicateTrack { line });
                    }
                    track.constrain_rtx(RtxBinding::configured(config), line)?;
                    negotiation.recorded_configs += 1;
                }
            } else if !matches!(
                row.summary,
                TapSummary::Sdp {
                    direction: Direction::Rx,
                    ..
                }
            ) || negotiation.remote_sdp.replace(row.event_seq).is_some()
            {
                return Err(TapArchiveError::RemoteDescription { line });
            }
        }
        if let TapSummary::FrameDelivery {
            frame_seq,
            submission: Some(number),
            step,
        } = &row.summary
        {
            charge()?;
            let starts = *step == DeliveryStep::Submitted;
            match self.submissions.entry(*number) {
                Entry::Vacant(slot) => {
                    slot.insert(Submission {
                        frame_seq: *frame_seq,
                        submitted: starts.then_some(row.event_seq),
                        outcome: (!starts).then_some(row.event_seq),
                    });
                }
                Entry::Occupied(mut slot) => {
                    let prior = slot.get_mut();
                    if starts || prior.frame_seq != *frame_seq || prior.outcome.is_some() {
                        return Err(TapArchiveError::Submission { line });
                    }
                    prior.outcome = Some(row.event_seq);
                }
            }
        }
        Ok(())
    }

    fn resolve_origins(&mut self, records: &[TapRecord]) {
        for frame in self.frames.values_mut() {
            for &pos in &frame.events {
                let row = &records[pos];
                if let TapSummary::FrameLineage {
                    unit_status,
                    unit_ids,
                    ..
                } = &row.summary
                {
                    if frame.origin != FrameOrigin::Unknown {
                        frame.origin = FrameOrigin::Ambiguous;
                        break;
                    }
                    frame.origin = FrameOrigin::Observed {
                        event_seq: row.event_seq,
                        unit_status: *unit_status,
                        missing_unit_refs: unit_ids
                            .iter()
                            .filter(|id| self.units[id].binding.observed().is_none())
                            .count(),
                    };
                }
            }
        }
    }

    fn positions(&self, focus: TapFocus) -> &[usize] {
        match focus {
            TapFocus::Timeline => &self.timeline,
            TapFocus::Frame(seq) => self
                .frames
                .get(&seq)
                .map_or(&[], |frame| frame.events.as_slice()),
            TapFocus::Unit(id) => self
                .units
                .get(&id)
                .map_or(&[], |unit| unit.events.as_slice()),
            TapFocus::Event(seq) => usize::try_from(seq.get() - 1)
                .ok()
                .and_then(|pos| self.timeline.binary_search(&pos).ok())
                .map_or(&[], |i| slice::from_ref(&self.timeline[i])),
            TapFocus::Negotiation { id, track_key } => {
                let Some(negotiation) = self.negotiations.get(&id) else {
                    return &[];
                };
                match track_key {
                    None => &negotiation.events,
                    Some(key) => negotiation
                        .tracks
                        .get(&key)
                        .map_or(&[], |track| track.events.as_slice()),
                }
            }
        }
    }

    fn binding(&self, summary: &TapSummary) -> Option<RtpBinding> {
        let Some((id, track_key)) = negotiation_key(summary) else {
            // An unbound input stays unknown, even if there is only one
            // track in the archive with its PT, SSRC or track key.
            return rtp_source(summary).map(|_| RtpBinding::Unknown {
                remote_sdp_event_seq: None,
            });
        };
        let negotiation = &self.negotiations[&id];
        let Some(key) = track_key else {
            return Some(RtpBinding::Description {
                recorded_configs: negotiation.recorded_configs,
            });
        };
        let track = &negotiation.tracks[&key];
        let remote_sdp_event_seq = negotiation.remote_sdp;
        Some(match track.configuration {
            None => RtpBinding::Unknown {
                remote_sdp_event_seq,
            },
            Some(_) if matches!(summary, TapSummary::RtpTrackConfigured(_)) => {
                RtpBinding::Configured {
                    remote_sdp_event_seq,
                    recorded_decisions: track.events.len() - 1,
                }
            }
            Some(config_event_seq) => RtpBinding::Bound {
                remote_sdp_event_seq,
                config_event_seq,
            },
        })
    }

    fn view<'a>(&self, record: &'a TapRecord, focus: TapFocus) -> TapEventRef<'a> {
        let queue_frame_role = match (&record.summary, focus) {
            (TapSummary::LiveQueue(decision), TapFocus::Frame(seq)) => decision
                .related_frames_with_roles()
                .find_map(|(frame, role)| (frame == seq).then_some(role)),
            _ => None,
        };
        let mut missing_unit_ids = Vec::new();
        let mut unit_role = None;
        for (id, role) in unit_links(&record.summary) {
            if matches!(focus, TapFocus::Unit(selected) if id == selected) {
                unit_role = Some(role);
            }
            if self.units[&id].binding.observed().is_none() {
                missing_unit_ids.push(id);
            }
        }
        let delivery_peer = match &record.summary {
            TapSummary::FrameDelivery {
                submission: Some(number),
                step,
                ..
            } => {
                let peer = &self.submissions[number];
                let (other, missing) = if *step == DeliveryStep::Submitted {
                    (peer.outcome, DeliveryPeer::MissingOutcome)
                } else {
                    (peer.submitted, DeliveryPeer::MissingSubmission)
                };
                Some(other.map_or(missing, |event_seq| DeliveryPeer::Recorded { event_seq }))
            }
            _ => None,
        };
        TapEventRef {
            record,
            queue_frame_role,
            unit_role,
            rtp_binding: self.binding(&record.summary),
            delivery_peer,
            frame_sources: frame_links(&record.summary)
                .map(|frame_seq| FrameSource {
                    frame_seq,
                    origin: self.frames[&frame_seq].origin,
                })
                // A unique lineage already carries its own observation. An
                // ambiguous one must expose the conflict on every candidate.
                .filter(|source| match source.origin {
                    FrameOrigin::Observed { event_seq, .. } => event_seq != record.event_seq,
                    FrameOrigin::Unknown | FrameOrigin::Ambiguous => true,
                })
                .collect(),
            missing_unit_ids,
        }
    }
}

fn rtp_source(summary: &TapSummary) -> Option<&RtpSource> {
    rtp_observation(summary).map(|(source, _)| source)
}

fn rtp_observation(summary: &TapSummary) -> Option<(&RtpSource, RtpDecision)> {
    Some(match *summary {
        TapSummary::SequenceGap {
            ref source,
            expected_seq,
            actual_seq,
        } => (
            source,
            RtpDecision::SequenceGap {
                expected_seq,
                actual_seq,
            },
        ),
        TapSummary::RtpAdmission {
            ref source,
            seq,
            decision,
        } => (
            source,
            RtpDecision::Admission {
                seq,
                outcome: decision,
            },
        ),
        TapSummary::RtxRecovered {
            ref source,
            rtx_ssrc,
            rtx_seq,
            recovered_seq,
            repaired_gap,
        } => (
            source,
            RtpDecision::RtxRecovered {
                rtx_ssrc,
                rtx_seq,
                recovered_seq,
                repaired_gap,
            },
        ),
        TapSummary::RtxSkipped {
            ref source,
            rtx_ssrc,
            rtx_seq,
            reason,
        } => (
            source,
            RtpDecision::RtxSkipped {
                rtx_ssrc,
                rtx_seq,
                reason,
            },
        ),
        _ => return None,
    })
}

fn negotiation_key(summary: &TapSummary) -> Option<(RtpNegotiationId, Option<u64>)> {
    match summary {
        TapSummary::Sdp { negotiation, .. } => negotiation.map(|id| (id, None)),
        TapSummary::RtpTrackConfigured(config) => {
            Some((config.negotiation, Some(config.track_key)))
        }
        _ => {
            let source = rtp_source(summary)?;
            Some((source.negotiation?, Some(source.track_key)))
        }
    }
}

fn frame_links(summary: &TapSummary) -> impl Iterator<Item = u64> {
    let (frame, queue) = match summary {
        TapSummary::FrameDelivery { frame_seq, .. }
        | TapSummary::FrameLineage { frame_seq, .. } => (Some(*frame_seq), None),
        TapSummary::LiveQueue(decision) => (None, Some(*decision)),
        _ => (None, None),
    };
    frame.into_iter().chain(
        queue
            .into_iter()
            .flat_map(|decision| decision.related_frames()),
    )
}

// Keep generation references distinct from actual RTP inputs and from
// contributions asserted by the producer. Both directions use this projection.
fn unit_links(summary: &TapSummary) -> impl Iterator<Item = (u64, UnitRole)> + '_ {
    let (ids, role): (&[u64], _) = match summary {
        TapSummary::TransportUnit { id, .. } => (slice::from_ref(id), UnitRole::Transport),
        TapSummary::MoqObject { moq } => (slice::from_ref(&moq.unit_id), UnitRole::Transport),
        TapSummary::FrameLineage { unit_ids, .. } => (unit_ids, UnitRole::Contribution),
        _ => (&[], UnitRole::Transport),
    };
    let rtp = rtp_source(summary).into_iter().flat_map(|source| {
        RtpUnitLinks::new(source.unit, source.generation)
            .links()
            .map(move |id| {
                let role = if id != source.unit {
                    UnitRole::Generation
                } else if source.generation == Some(id) {
                    UnitRole::InputAndGeneration
                } else {
                    UnitRole::Input
                };
                (id, role)
            })
    });
    ids.iter().map(move |&id| (id, role)).chain(rtp)
}
