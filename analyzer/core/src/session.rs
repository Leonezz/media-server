//! The publication boundary between an input and its readers.
use crate::*;
use std::{
    any::Any,
    fmt::Debug,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
pub use stream_types::delivery::{
    DeliveryStep, LiveQueueDecision, QueueEffect, QueueFrameAction, QueueTrigger, RecoveryCause,
    VideoConfigChange,
};
pub use stream_types::rtp::{
    MediaKind as RtpMediaKind, RtpAdmission, RtpNegotiationId, RtpTrackConfig, RtxSkip,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOrigin {
    Recording,
    LiveTransport,
    Reconstructed,
}

/// A source retains its identity across snapshots. Entity IDs are dense within that source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
pub struct SourceId(u64);

/// Exact in-process identity. A source ID is not a content fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
pub struct SnapshotRef {
    pub source_id: SourceId,
    pub revision: u64,
}

impl AnalysisSession {
    pub fn snapshot_ref(&self) -> SnapshotRef {
        SnapshotRef {
            source_id: self.source_id,
            revision: self.revision,
        }
    }
}

impl SourceId {
    pub fn allocate() -> Self {
        static NEXT_SOURCE: AtomicU64 = AtomicU64::new(1);
        Self(NEXT_SOURCE.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Records<C = ()> {
    pub capture: Option<CaptureBoundary>,
    pub live_source: Option<LiveSource>,
    pub container_configs: C,
    pub frame_times: imbl::HashMap<crate::FrameId, crate::FrameTime>,
    pub container_header_range: Option<Range<usize>>,
    pub tracks: Vec<MediaTrack>,
    pub frames: crate::SnapshotVec<MediaFrame>,
    pub sub_units: crate::SnapshotVec<SubUnit>,
    pub packets: crate::SnapshotVec<PacketRecord>,
    pub transport: crate::SnapshotVec<TransportEvent>,
    pub signaling: crate::SnapshotVec<SignalingEvent>,
}

/// The receiver's validated codec, in canonical SDP spelling. The name is
/// supplied by the codec owner and never borrowed from a remote description.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct RtpCodec {
    pub media: RtpMediaKind,
    pub name: &'static str,
}

/// A negotiation or selected track can be referenced before its defining
/// event arrives. Distinct claims on one identity remain ambiguous.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", content = "id", rename_all = "snake_case")]
pub enum RtpLookup<T> {
    #[default]
    Missing,
    Unique(T),
    Conflict,
}

/// Receive-side evidence from one concrete RTP input, scoped to this
/// session. The unit is a capture identity, independent of RTP sequence
/// numbers. Its optional packet link refers to the observed datagram, never
/// to synthetic bytes reconstructed by a loss detector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct RtpEvidence {
    pub unit: u64,
    pub packet_id: Option<PacketId>,
    /// None means this decision came without a negotiation identity.
    pub negotiation: Option<RtpNegotiationId>,
    pub track_key: u64,
    pub media_ssrc: Option<u32>,
    /// First observed accepted unit of this reorder window, when known.
    pub generation: Option<u64>,
    pub decision: RtpDecision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RtpDecision {
    /// The triggering packet advanced a high-water mark. Loss is not final.
    SequenceGap {
        expected_seq: u16,
        actual_seq: u16,
    },
    /// A recovered OSN is a decapsulation result. The flag describes only
    /// the loss detector. Admission and media contribution are separate.
    RtxRecovered {
        rtx_ssrc: u32,
        rtx_seq: u16,
        recovered_seq: u16,
        repaired_gap: bool,
    },
    RtxSkipped {
        rtx_ssrc: u32,
        rtx_seq: u16,
        reason: RtxSkip,
    },
    Admission {
        seq: u16,
        outcome: RtpAdmission,
    },
}

/// A sink operation in one capture. A replay can have the same frame sequence
/// and a different submission. Only a successful local flush confirms delivery.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DeliveryEvidence {
    pub frame_seq: u64,
    pub submission: Option<u64>,
    pub step: DeliveryStep,
    /// Actual media accepted by the capture sink for this submission.
    pub record: Option<FrameId>,
    /// Original contributors at offer time, even for a rejected offer.
    /// A later replay can use the same frame sequence without another offer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<DeliverySource>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DeliverySource {
    pub units: Vec<u64>,
    pub missing_fragments: u16,
}

/// Immutable queries belonging to exactly one published revision. Readers
/// opt in to independent capabilities. No optional service is a prerequisite
/// for navigating a track, its timestamps, diagnostics or original bytes.
pub trait SessionQueries: Any + Debug + Send + Sync {
    fn navigation(&self) -> &Navigation;
    fn container(&self) -> Option<&dyn ContainerProjection> {
        None
    }
    fn inspector(&self) -> Option<&dyn inspect::Inspector> {
        None
    }
    fn lineage(&self) -> Option<&dyn lineage::LineageProvider> {
        None
    }
    fn exporter(&self) -> Option<&dyn export::ClipExporter> {
        None
    }
    fn analyzers(&self) -> Option<&TrackAnalyzers> {
        None
    }
    fn references(&self, codec: CodecId) -> Option<&dyn ReferenceLists> {
        self.analyzers()?.video(codec)?.references()
    }
    fn audio_duration_us(&self, _session: &AnalysisSession, _id: FrameId) -> Option<u64> {
        None
    }
    fn decode_time_us(&self, _session: &AnalysisSession, _id: FrameId) -> Option<i64> {
        None
    }
    fn has_decode_clock(&self) -> bool {
        false
    }
    fn frame_time(&self, _session: &AnalysisSession, _id: FrameId) -> Option<FrameTime> {
        None
    }
    /// Ordered, disjoint source ranges forming one sample payload. Omission
    /// means the frame already carries a single contiguous payload range.
    fn sample_fragments(&self, _id: FrameId) -> Option<&[Range<usize>]> {
        None
    }
    /// A nested syntax unit may itself cross disjoint transport fragments.
    fn unit_fragments(&self, _unit: &SubUnit) -> Option<&[Range<usize>]> {
        None
    }
    /// Shared container pages can carry fragments of different records.
    /// When present, these extents are more specific than the owning packets.
    fn frame_fragments(&self, _id: FrameId) -> Option<&[Range<usize>]> {
        None
    }
    fn fragmented(&self, _frame: &MediaFrame) -> bool {
        false
    }
    fn maps_transport_bytes(&self, _origin: SessionOrigin) -> bool {
        false
    }
    /// A separate metadata record may belong to exactly one packet even
    /// when none of its bytes are present in the packet's payload.
    fn related_packet(&self, _record: TransportId) -> Option<PacketId> {
        None
    }
    /// Runtime observations are absent from recordings without a receive tap.
    /// A packet can have several independent records and zero or more frames.
    fn rtp_evidence(&self, _record: TransportId) -> Option<&RtpEvidence> {
        None
    }
    /// The exact committed configuration, even if another event has claimed
    /// the same track key within this negotiation.
    fn rtp_track_config(&self, _event: TransportId) -> Option<&RtpTrackConfig<RtpCodec>> {
        None
    }
    /// Only a remote SDP can supply the identity of a receive negotiation.
    fn rtp_negotiation(&self, _description: SignalingId) -> Option<RtpNegotiationId> {
        None
    }
    fn rtp_remote_sdp(&self, _negotiation: RtpNegotiationId) -> RtpLookup<SignalingId> {
        RtpLookup::Missing
    }
    fn rtp_configuration(
        &self,
        _negotiation: RtpNegotiationId,
        _track_key: u64,
    ) -> RtpLookup<TransportId> {
        RtpLookup::Missing
    }
    /// Configuration and receive events in capture order. None selects all
    /// tracks in this negotiation. Some(0) selects exactly track zero.
    fn rtp_track_events(
        &self,
        _negotiation: RtpNegotiationId,
        _track_key: Option<u64>,
    ) -> Option<&crate::SnapshotVec<TransportId>> {
        None
    }
    fn delivery_evidence(&self, _event: TransportId) -> Option<&DeliveryEvidence> {
        None
    }
    /// The policy owner recorded this decision independently of the sink.
    fn live_queue_decision(&self, _event: TransportId) -> Option<&LiveQueueDecision> {
        None
    }
    /// Session-local inputs can trigger a decision or be affected by it
    /// without ever producing a delivered FrameId.
    fn live_queue_events(&self, _frame_seq: u64) -> Option<&crate::SnapshotVec<TransportId>> {
        None
    }
    /// Includes the submission and its observed flush outcome, if present.
    fn delivery_events(&self, _record: FrameId) -> Option<&crate::SnapshotVec<TransportId>> {
        None
    }
    fn backlink_width(&self) -> Option<usize> {
        None
    }
    fn backlink_packet(&self, _packet: &PacketRecord) -> bool {
        false
    }
}

impl SessionQueries for Navigation {
    fn navigation(&self) -> &Navigation {
        self
    }
}

impl AnalysisSession {
    pub fn queries(&self) -> &dyn SessionQueries {
        &*self.queries
    }
    pub fn navigation(&self) -> &Navigation {
        self.queries().navigation()
    }
    pub fn analysis_views(&self, track: TrackId) -> &'static [ViewDescriptor] {
        self.track(track)
            .and_then(|t| t.codec.id())
            .and_then(|id| self.queries().analyzers().map(|a| a.views(id)))
            .unwrap_or_default()
    }
    pub fn reference_lists(&self, id: FrameId) -> Option<&dyn ReferenceLists> {
        self.queries().references(self.frame(id)?.codec.id()?)
    }
    pub fn audio_properties(&self, id: FrameId) -> Option<crate::AudioProperties> {
        let frame = self.frame(id)?;
        if frame.kind != FrameKind::Audio {
            return None;
        }
        if let Some(properties) = frame
            .codec
            .id()
            .and_then(|id| self.queries().analyzers()?.audio(id))
            .and_then(|analyzer| analyzer.properties(self, frame))
        {
            return Some(properties);
        }
        let track = self.track(frame.track_id)?;
        Some(crate::AudioProperties {
            sample_rate: track.sample_rate,
            channels: track.channels,
            bit_rate: None,
        })
    }

    /// Tracks from other containers need not fabricate an ISO BMFF
    /// handler, sample entry or initialization box to describe availability.
    pub fn track_capabilities(&self, id: TrackId) -> Option<&TrackCapabilities> {
        self.queries()
            .container()
            .and_then(|c| c.track_capabilities(id))
            .or_else(|| Some(&self.track(id)?.container_info.as_ref()?.capabilities))
    }

    /// Two adjacent timestamps can each be rounded by half a source
    /// tick. Normalizing their units must not discard that information.
    pub fn timestamp_resolution_us(&self, id: FrameId) -> Option<u64> {
        if let Some(ns) = self
            .queries()
            .container()
            .and_then(|c| c.timestamp_resolution_ns(self.frame(id)?))
        {
            return Some(ns.div_ceil(1_000));
        }
        let t = self.frame_time(id)?;
        Some((1_000_000 * u64::from(t.numerator)).div_ceil(u64::from(t.denominator.max(1))))
    }

    pub fn audio_duration_us(&self, id: FrameId) -> Option<u64> {
        self.queries().audio_duration_us(self, id)
    }
}

/// The writer supplies the closed snapshot after indexing and diagnostics.
/// Only a certified append of the immediately preceding source may share
/// caches. Replays, source changes and interrupted revisions break the chain.
pub struct Publication {
    pub source_id: SourceId,
    pub revision: u64,
    pub origin: SessionOrigin,
    pub has_packet_arrivals: bool,
    pub format: InputFormat,
    pub queries: Arc<dyn SessionQueries>,
}
impl Publication {
    pub fn publish<C>(
        self,
        source: ByteSource,
        draft: Records<C>,
        diagnostics: SnapshotVec<DiagnosticIssue>,
        summary: SessionSummary,
        stable_prefix: Option<&AnalysisSession>,
    ) -> AnalysisSession {
        let stable_revisions = stable_prefix
            .filter(|s| {
                s.source_id == self.source_id
                    && s.revision.checked_add(1) == Some(self.revision)
                    && s.revision == s.stable_revisions.end
            })
            .map_or(self.revision, |s| s.stable_revisions.start)
            ..self.revision;
        AnalysisSession {
            stable_revisions,
            source_id: self.source_id,
            revision: self.revision,
            origin: self.origin,
            capture: draft.capture,
            has_packet_arrivals: self.has_packet_arrivals,
            name: source.display_name().to_owned(),
            source,
            format: self.format,
            container_header_range: draft.container_header_range,
            tracks: draft.tracks,
            frames: draft.frames,
            sub_units: draft.sub_units,
            packets: draft.packets,
            transport: draft.transport,
            signaling: draft.signaling,
            diagnostics,
            summary,
            queries: self.queries,
            frame_times: draft.frame_times,
        }
    }
}

/// Identity of the history that may be used to reconstruct a sample.
/// Keep the configuration ID even when its bytes are carried in-band.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SampleBinding {
    pub configuration: Option<FrameId>,
    pub generation: Option<u64>,
    pub description: Option<u32>,
    pub discontinuity: Option<u64>,
}

/// The definition and exclusive media-byte end of the composition field
/// selected by the reader. The wire occurrence supplies its start and width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompositionInput {
    pub record: FrameId,
    pub track: TrackId,
    pub field: wire_codec::FieldSpec,
    pub media_end: usize,
}

/// A physical modifier selected by the reader, including an explicit zero.
/// The corresponding field evidence carries its identity and coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(transparent)]
pub struct ClockModifier {
    #[serde(skip)]
    pub field: wire_codec::FieldSpec,
    pub value: u32,
}

/// Preceding access units within one record and their cumulative sample clock.
/// The offset is the one used by the demuxer, before conversion to microseconds.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SampleOffset {
    pub media: Range<usize>,
    pub elapsed_samples: u64,
    pub sample_rate_hz: u32,
    pub offset_ns: u64,
}

/// Additional inputs when the record timestamp alone did not determine DTS.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ClockAdjustment {
    pub record: FrameId,
    pub base_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modifier_ns: Option<ClockModifier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_offset: Option<SampleOffset>,
}

/// Optional per-sample facts. Presence means a reader has evidence for
/// the value. An unknown duration stays unknown even for a known codec.
pub trait ContainerProjection {
    /// A resolved auxiliary plane is accounted for by a primary picture.
    /// A declaration without a complete pairing is insufficient.
    fn is_paired_auxiliary(&self, _id: TrackId) -> bool {
        false
    }
    /// Last primary record needed for every contributing plane to be
    /// complete. Explicit physical ranges do not use this extension.
    fn paired_clip_end(&self, _track: TrackId, end: FrameId) -> FrameId {
        end
    }

    fn track_capabilities(&self, _id: TrackId) -> Option<&TrackCapabilities> {
        None
    }
    /// True only for a container record that carries side information without
    /// changing video decoder state, configuration or continuity. Commands
    /// and end-of-sequence markers do not qualify.
    fn is_video_metadata(&self, _id: FrameId) -> bool {
        false
    }
    fn sample_binding(&self, _id: FrameId) -> Option<SampleBinding> {
        None
    }
    /// The exact physical field consumed to compute this frame's presentation time.
    fn composition_input(&self, _id: FrameId) -> Option<CompositionInput> {
        None
    }
    fn clock_adjustment(&self, _id: FrameId) -> Option<&ClockAdjustment> {
        None
    }
    fn presentations(&self) -> usize {
        0
    }
    fn initialization(&self, _id: FrameId) -> Option<PacketId> {
        None
    }
    /// The decoder record used to seed a derived configuration when its
    /// container did not emit a separate record for that description.
    fn configuration_base(
        &self,
        _configuration: &crate::presentation::Configuration,
    ) -> Option<std::ops::Range<usize>> {
        None
    }
    /// The audible part of an untrimmed packet in the decoder's output
    /// clock. A container can declare a different rate before reconstruction.
    fn audible_samples(&self, _id: FrameId, _output_rate: u32) -> Option<std::ops::Range<usize>> {
        None
    }
    /// Precision of the original timestamp if the reader rescaled it
    /// into a finer clock to retain fractional offsets.
    fn timestamp_resolution_ns(&self, _frame: &MediaFrame) -> Option<u64> {
        None
    }
    fn duration_us(&self, _id: FrameId) -> Option<u64> {
        None
    }
    fn enclosing_packet(
        &self,
        _s: &AnalysisSession,
        _f: &MediaFrame,
    ) -> Option<(PacketId, &'static str)> {
        None
    }
    fn framing(&self) -> Option<&FramingIndex> {
        None
    }
    fn length_width(&self, _s: &AnalysisSession, _id: FrameId) -> Option<u8> {
        None
    }
    fn truncated_length(&self, _s: &AnalysisSession, _id: FrameId) -> Option<(u64, usize)> {
        None
    }
}

impl AnalysisSession {
    pub fn sample_ranges<'a>(&'a self, frame: &'a MediaFrame) -> &'a [Range<usize>] {
        self.queries()
            .sample_fragments(frame.id)
            .unwrap_or_else(|| std::slice::from_ref(&frame.payload_range))
    }

    /// Only a whole-sample unit inherits every packet fragment. A nested
    /// syntax element keeps its own original extent.
    pub fn unit_ranges<'a>(&'a self, unit: &'a SubUnit) -> &'a [Range<usize>] {
        if let Some(ranges) = self.queries().unit_fragments(unit) {
            return ranges;
        }
        self.frame(unit.frame_id)
            .filter(|frame| frame.payload_range == unit.byte_range)
            .map(|frame| self.sample_ranges(frame))
            .unwrap_or_else(|| std::slice::from_ref(&unit.byte_range))
    }

    /// Length in the coded unit's own coordinates, excluding packet gaps.
    pub fn unit_byte_len(&self, unit: &SubUnit) -> Option<usize> {
        self.unit_ranges(unit)
            .iter()
            .try_fold(0usize, |len, range| len.checked_add(range.len()))
    }

    pub fn sample_byte_len(&self, frame: &MediaFrame) -> usize {
        self.sample_ranges(frame)
            .iter()
            .map(|range| range.len())
            .sum()
    }

    /// Read only the bytes owned by the sample, skipping intervening packet
    /// headers and unrelated streams. Bound the allocation before gathering.
    pub fn sample_bytes(
        &self,
        frame: &MediaFrame,
        limit: usize,
    ) -> AnalyzerResult<tokio_util::bytes::Bytes> {
        self.source.gather_bytes(self.sample_ranges(frame), limit)
    }

    pub fn sample_binding(&self, frame: &MediaFrame) -> SampleBinding {
        self.queries()
            .container()
            .and_then(|reader| reader.sample_binding(frame.id))
            .unwrap_or_else(|| SampleBinding {
                configuration: self
                    .config_before(frame.track_id, frame.id)
                    .filter(|header| header.codec == frame.codec)
                    .map(|header| header.id),
                ..SampleBinding::default()
            })
    }

    /// Link to the actual declaration, or the sample carrying an in-band
    /// declaration. A synthetic zero-byte record has no inspectable fields.
    pub fn audio_configuration(&self, id: FrameId) -> Option<FrameId> {
        let frame = self.frame(id)?;
        if frame.kind != FrameKind::Audio {
            return None;
        }
        if let Some(config) = self.sample_binding(frame).configuration {
            let header = self.frame(config)?;
            if header.track_id != frame.track_id || header.codec != frame.codec {
                return None;
            }
            if !header.payload_range.is_empty() {
                return Some(config);
            }
        }
        self.queries()
            .analyzers()?
            .audio(frame.codec.id()?)?
            .configuration_in_sample(self.format)
            .then_some(id)
            .filter(|_| !frame.is_corrupted && !frame.payload_range.is_empty())
    }

    pub fn enclosing_packet(&self, frame: &MediaFrame) -> Option<(PacketId, &'static str)> {
        self.queries().container()?.enclosing_packet(self, frame)
    }
    pub fn framing(&self) -> Option<&FramingIndex> {
        self.queries().container()?.framing()
    }
    pub fn sample_length_width(&self, id: FrameId) -> Option<u8> {
        self.queries().container()?.length_width(self, id)
    }
    pub fn truncated_length(&self, id: FrameId) -> Option<(u64, usize)> {
        self.queries().container()?.truncated_length(self, id)
    }
}
