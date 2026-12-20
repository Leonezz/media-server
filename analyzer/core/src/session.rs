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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOrigin {
    Recording,
    LiveTransport,
    Reconstructed,
}

/// A source retains its identity across snapshots. Entity IDs are dense within that source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
pub struct SourceId(u64);

impl SourceId {
    pub fn allocate() -> Self {
        static NEXT_SOURCE: AtomicU64 = AtomicU64::new(1);
        Self(NEXT_SOURCE.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Records<C = ()> {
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
    fn fragmented(&self, _frame: &MediaFrame) -> bool {
        false
    }
    fn maps_transport_bytes(&self, _origin: SessionOrigin) -> bool {
        false
    }
    fn is_text_event(&self, _event: &SignalingEvent) -> bool {
        false
    }
    fn has_backlinks(&self) -> bool {
        false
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

/// Optional per-sample facts. Presence means a reader has evidence for
/// the value. An unknown duration stays unknown even for a known codec.
pub trait ContainerProjection {
    fn presentations(&self) -> usize {
        0
    }
    fn initialization(&self, _id: FrameId) -> Option<PacketId> {
        None
    }
    fn audible_samples(&self, _id: FrameId) -> Option<&std::ops::Range<usize>> {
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
    fn length_width(&self, _s: &AnalysisSession, _id: FrameId) -> Option<u8> {
        None
    }
    fn truncated_length(&self, _s: &AnalysisSession, _id: FrameId) -> Option<(u64, usize)> {
        None
    }
}

impl AnalysisSession {
    pub fn enclosing_packet(&self, frame: &MediaFrame) -> Option<(PacketId, &'static str)> {
        self.queries().container()?.enclosing_packet(self, frame)
    }
    pub fn sample_length_width(&self, id: FrameId) -> Option<u8> {
        self.queries().container()?.length_width(self, id)
    }
    pub fn truncated_length(&self, id: FrameId) -> Option<(u64, usize)> {
        self.queries().container()?.truncated_length(self, id)
    }
}
