//! Source-local, snapshot-safe track analysis. The owner constructs the set
//! before indexing. No registration, shared decoder or I/O occurs on the hot path.
use std::{any::Any, fmt::Debug};

use crate::presentation::{PresentationIndex, Restart};
use crate::{
    AnalyzerResult, ByteSource, CodecId, FrameId, FrameKind, InputFormat, Key, MediaFrame,
    ReferenceLists, SnapshotVec, SubUnit,
};

/// CICP description from one source. Preserve unrecognized code points and
/// distinguish an absent full-range flag from an explicit limited range.
/// Container fields can be wider than the eight bits used in a video stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct VideoColor {
    pub primaries: Option<u16>,
    pub transfer: Option<u16>,
    pub matrix: Option<u16>,
    pub full_range: Option<bool>,
}

impl VideoColor {
    pub fn new(primaries: u16, transfer: u16, matrix: u16, full_range: bool) -> Self {
        Self {
            primaries: Some(primaries),
            transfer: Some(transfer),
            matrix: Some(matrix),
            full_range: Some(full_range),
        }
    }
}

/// Fields attested by a container. An absent description is distinct from
/// a description whose configuration was unreadable.
#[derive(Debug, Clone, Copy)]
pub struct SampleDescription {
    pub index: u32,
    pub generation: u64,
    pub has_configuration: bool,
    pub in_band: bool,
    pub supported: bool,
    /// The selected description may be supported even when the interpreter
    /// rejected this sample. Its readable syntax cannot update codec state.
    pub inspection_only: bool,
}

/// One complete unit supplied in decoding order by the record reader.
/// A reconstructed header has no physical sub-unit ID. The backing retains
/// the original fragments and owns only this projection's temporary bytes.
#[derive(Debug)]
pub struct SourceUnit {
    pub unit: Option<crate::SubUnitId>,
    pub packet: Option<crate::PacketId>,
    pub target: crate::InspectTarget,
    pub backing: crate::ByteBacking,
    /// Positions for querying and committing record-local configuration.
    /// They order updates. Only the backing describes physical byte ranges.
    pub before: usize,
    pub after: usize,
}

/// Presentation evidence supplied by the reader before codec analysis.
/// A source without a clock must not acquire a timestamp from packet order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordOutput {
    Suppressed,
    Unclocked,
    Timed {
        start: crate::FrameTime,
        duration_us: Option<u64>,
    },
}

#[derive(Clone, Copy)]
pub struct RecordContext<'a> {
    pub format: InputFormat,
    pub source: &'a ByteSource,
    pub frame: &'a MediaFrame,
    pub units: &'a SnapshotVec<SubUnit>,
    /// None selects the indexed children. A failed reader projection is an
    /// unavailable record and must never fall back to individual fragments.
    pub projected: Option<Result<&'a [SourceUnit], &'a crate::AnalyzerError>>,
    pub sample: bool,
    pub output: RecordOutput,
    pub epoch: Option<u64>,
    pub description: Option<SampleDescription>,
}

impl<'a> RecordContext<'a> {
    pub fn children(self) -> impl Iterator<Item = &'a SubUnit> {
        self.frame
            .sub_units
            .iter()
            .filter_map(|id| self.units.get(id.0 as usize))
    }
}

/// Sample timing is independent of PCM availability. In particular a decoder
/// must not be initialized to estimate a track's position on the timeline.
#[derive(Clone, Copy)]
pub struct AudioTiming<'a> {
    pub source: &'a ByteSource,
    pub format: InputFormat,
    pub frame: &'a MediaFrame,
    pub configuration: Option<FrameId>,
    /// A fixed access-unit duration from an out-of-band declaration. The
    /// analyzer decides whether this clock applies to this particular sample.
    pub configured_duration_us: Option<u64>,
    pub fallback_us: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewKind {
    Structure,
    Presentation,
    References,
    AudioTiming,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewDescriptor {
    pub key: Key,
    pub title: &'static str,
    pub kind: ViewKind,
}

/// Providers can keep per-track timelines and open pictures. Cloning one
/// must preserve the old revision. Large histories should be persistent.
pub trait VideoAnalyzer: Any + Debug + Send + Sync {
    fn views(&self) -> &'static [ViewDescriptor] {
        &[]
    }
    fn observe(
        &mut self,
        record: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> AnalyzerResult<Option<FrameId>>;
    fn finish(&mut self, _graph: &mut PresentationIndex) {}
    fn pending_start(&self, _graph: &PresentationIndex) -> Option<usize> {
        None
    }
    fn prefix_unchanged(&self, _before: &PresentationIndex, _after: &PresentationIndex) -> bool {
        true
    }
    fn references(&self) -> Option<&dyn ReferenceLists> {
        None
    }
}

/// Facts local to a coded access unit. A track summary can describe a
/// different epoch. These values are available before any PCM is allocated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AudioProperties {
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub bit_rate: Option<u32>,
}

pub trait AudioAnalyzer: Any + Debug + Send + Sync {
    fn properties(
        &self,
        _session: &crate::AnalysisSession,
        _frame: &MediaFrame,
    ) -> Option<AudioProperties> {
        None
    }
    /// True for formats that carry the decoder configuration in an access unit.
    fn configuration_in_sample(&self, _format: InputFormat) -> bool {
        false
    }
    fn views(&self) -> &'static [ViewDescriptor] {
        &[]
    }
    /// False leaves the previous usable configuration active.
    fn observe(
        &mut self,
        record: RecordContext<'_>,
        _graph: &mut PresentationIndex,
    ) -> AnalyzerResult<bool> {
        Ok(record.frame.kind == FrameKind::Config)
    }
    fn duration_us(&self, timing: AudioTiming<'_>) -> Option<u64> {
        timing.fallback_us
    }
}

trait VideoSnapshot: VideoAnalyzer {
    fn snapshot(&self) -> Box<dyn VideoSnapshot>;
}
impl<T: VideoAnalyzer + Clone> VideoSnapshot for T {
    fn snapshot(&self) -> Box<dyn VideoSnapshot> {
        Box::new(self.clone())
    }
}
trait AudioSnapshot: AudioAnalyzer {
    fn snapshot(&self) -> Box<dyn AudioSnapshot>;
}
impl<T: AudioAnalyzer + Clone> AudioSnapshot for T {
    fn snapshot(&self) -> Box<dyn AudioSnapshot> {
        Box::new(self.clone())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RegistrationError {
    #[error("codec already registered: {0:?}")]
    Duplicate(CodecId),
    #[error("input already bound to {first:?}, cannot bind {second:?}")]
    DuplicateInput { first: CodecId, second: CodecId },
    #[error("duplicate view {key} for {codec:?}")]
    DuplicateView { codec: CodecId, key: Key },
    #[error("incompatible view {key} for {codec:?}")]
    InvalidView { codec: CodecId, key: Key },
}

#[derive(Debug)]
enum Provider {
    Video(Box<dyn VideoSnapshot>),
    Audio(Box<dyn AudioSnapshot>),
}
impl Clone for Provider {
    fn clone(&self) -> Self {
        match self {
            Self::Video(p) => Self::Video(p.snapshot()),
            Self::Audio(p) => Self::Audio(p.snapshot()),
        }
    }
}
impl Provider {
    fn views(&self) -> &'static [ViewDescriptor] {
        match self {
            Self::Video(v) => v.views(),
            Self::Audio(a) => a.views(),
        }
    }
}

/// The entries are few and bound to a source. Lookup never compares a
/// display string, a file extension, or an unrecognized codec declaration.
#[derive(Default, Debug, Clone)]
pub struct TrackAnalyzers(Vec<(CodecId, Provider)>);

/// Navigation facts committed after the provider has processed a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordAnalysis {
    pub recovered_key: Option<FrameId>,
    pub configuration: bool,
}

impl TrackAnalyzers {
    pub fn register_video(
        &mut self,
        id: CodecId,
        provider: impl VideoAnalyzer + Clone,
    ) -> Result<(), RegistrationError> {
        self.insert(id, Provider::Video(Box::new(provider)))
    }
    pub fn register_audio(
        &mut self,
        id: CodecId,
        provider: impl AudioAnalyzer + Clone,
    ) -> Result<(), RegistrationError> {
        self.insert(id, Provider::Audio(Box::new(provider)))
    }
    fn insert(&mut self, codec: CodecId, provider: Provider) -> Result<(), RegistrationError> {
        if self.get(codec).is_some() {
            return Err(RegistrationError::Duplicate(codec));
        }
        let views = provider.views();
        for (i, view) in views.iter().enumerate() {
            let key = view.key;
            if views[..i].iter().any(|other| other.key == key) {
                return Err(RegistrationError::DuplicateView { codec, key });
            }
            if view.title.trim().is_empty()
                || matches!(
                    (&provider, view.kind),
                    (Provider::Video(_), ViewKind::AudioTiming)
                        | (
                            Provider::Audio(_),
                            ViewKind::Presentation | ViewKind::References
                        )
                )
            {
                return Err(RegistrationError::InvalidView { codec, key });
            }
        }
        self.0.push((codec, provider));
        Ok(())
    }
    fn get(&self, id: CodecId) -> Option<&Provider> {
        Some(&self.0.iter().find(|(key, _)| *key == id)?.1)
    }
    pub fn video(&self, id: CodecId) -> Option<&dyn VideoAnalyzer> {
        match self.get(id)? {
            Provider::Video(v) => Some(&**v),
            _ => None,
        }
    }
    /// Install a container's already committed state on a matching provider
    /// before linking the new records in a snapshot.
    pub fn video_mut(&mut self, id: CodecId) -> Option<&mut dyn VideoAnalyzer> {
        match self.0.iter_mut().find(|(key, _)| *key == id)?.1 {
            Provider::Video(ref mut video) => Some(&mut **video),
            Provider::Audio(_) => None,
        }
    }
    pub fn audio(&self, id: CodecId) -> Option<&dyn AudioAnalyzer> {
        match self.get(id)? {
            Provider::Audio(a) => Some(&**a),
            _ => None,
        }
    }
    pub fn views(&self, id: CodecId) -> &'static [ViewDescriptor] {
        self.get(id).map_or(&[], Provider::views)
    }

    /// Exactly one record is opened even when the decoder and the analyzer
    /// are absent. Providers may attach zero, one or several actions.
    pub fn observe(
        &mut self,
        record: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> AnalyzerResult<RecordAnalysis> {
        let frame = record.frame;
        let restart = match frame.kind {
            _ if frame.is_corrupted => Restart::Damaged,
            FrameKind::VideoKey => Restart::Candidate,
            FrameKind::VideoDelta => Restart::Dependent,
            _ => Restart::Unknown,
        };
        if record.sample {
            graph.begin_sample(
                frame.id,
                frame.track_id,
                restart,
                record.epoch,
                record.description.map(|d| d.index),
            );
        } else {
            graph.begin_unit(frame.id, frame.track_id, restart);
        }
        let selected = frame
            .codec
            .id()
            .and_then(|id| self.0.iter_mut().find(|(key, _)| *key == id))
            .map(|(_, p)| p);
        let mut configuration = frame.kind == FrameKind::Config;
        let mut recovered = None;
        match selected {
            Some(Provider::Video(p)) => recovered = p.observe(record, graph)?,
            Some(Provider::Audio(p)) => configuration = p.observe(record, graph)?,
            None => {}
        }
        if record.output == RecordOutput::Suppressed {
            graph.suppress_output(frame.id);
        }
        Ok(RecordAnalysis {
            recovered_key: recovered,
            configuration,
        })
    }
    fn videos(&self) -> impl Iterator<Item = &dyn VideoAnalyzer> {
        self.0.iter().filter_map(|(_, p)| match p {
            Provider::Video(v) => Some(&**v as &dyn VideoAnalyzer),
            _ => None,
        })
    }
    pub fn finish(&mut self, graph: &mut PresentationIndex) {
        for (_, p) in &mut self.0 {
            if let Provider::Video(v) = p {
                v.finish(graph)
            }
        }
    }
    pub fn pending_start(&self, graph: &PresentationIndex) -> Option<usize> {
        self.videos().filter_map(|v| v.pending_start(graph)).min()
    }
    pub fn prefix_unchanged(&self, before: &PresentationIndex, after: &PresentationIndex) -> bool {
        before.field_prefix_unchanged(after)
            && self.videos().all(|v| v.prefix_unchanged(before, after))
    }
}

use crate::presentation::{ConfigurationId, DecodeActionId, DisplayEventId, PictureId, SampleId};
use crate::{AnalysisSession, EntityAnchor, SourceId, SubUnitId, TrackId};

/// A display occurrence has its trigger's time. Selecting the referenced
/// picture instead navigates to the record that originally produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnalysisEntity {
    Record(FrameId),
    Sample(SampleId),
    Unit(SubUnitId),
    Configuration(ConfigurationId),
    Action(DecodeActionId),
    Picture(PictureId),
    Display(DisplayEventId),
}

/// Selection and async cache key. A different revision may have completed
/// an open picture and needs a newly resolved key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AnalysisKey {
    pub source: SourceId,
    pub revision: u64,
    pub track: TrackId,
    pub view: Key,
    pub entity: AnalysisEntity,
}

impl AnalysisSession {
    pub fn entity_anchor(&self, entity: AnalysisEntity) -> Option<EntityAnchor> {
        let g = self.presentation();
        let action_anchor = |id| {
            let action = g.action(id)?;
            Some(
                action
                    .units
                    .first()
                    .copied()
                    .map(EntityAnchor::SubUnit)
                    .unwrap_or(EntityAnchor::Frame(action.record)),
            )
        };
        match entity {
            AnalysisEntity::Record(id) => Some(EntityAnchor::Frame(self.frame(id)?.id)),
            AnalysisEntity::Unit(id) => Some(EntityAnchor::SubUnit(self.sub_unit(id)?.id)),
            AnalysisEntity::Sample(id) => Some(EntityAnchor::Frame(g.sample(id)?.record)),
            AnalysisEntity::Configuration(id) => {
                Some(EntityAnchor::Frame(g.configuration(id)?.record))
            }
            AnalysisEntity::Action(id) => action_anchor(id),
            AnalysisEntity::Picture(id) => action_anchor(g.picture(id)?.producer),
            AnalysisEntity::Display(id) => action_anchor(g.display(id)?.trigger),
        }
    }
    pub fn analysis_key(&self, view: Key, entity: AnalysisEntity) -> Option<AnalysisKey> {
        let anchor = self.entity_anchor(entity)?;
        let record = match anchor {
            EntityAnchor::Frame(id) => id,
            EntityAnchor::SubUnit(id) => self.sub_unit(id)?.frame_id,
            _ => return None,
        };
        let frame = self.frame(record)?;
        let descriptors = self.queries().analyzers()?.views(frame.codec.id()?);
        let descriptor = descriptors.iter().find(|d| d.key == view)?;
        if matches!(
            entity,
            AnalysisEntity::Action(_) | AnalysisEntity::Picture(_) | AnalysisEntity::Display(_)
        ) && descriptor.kind != ViewKind::Presentation
        {
            return None;
        }
        Some(AnalysisKey {
            source: self.source_id,
            revision: self.revision,
            track: frame.track_id,
            view,
            entity,
        })
    }
    pub fn resolve_analysis(&self, key: AnalysisKey) -> Option<EntityAnchor> {
        if self.analysis_key(key.view, key.entity)? != key {
            return None;
        }
        self.entity_anchor(key.entity)
    }
}
