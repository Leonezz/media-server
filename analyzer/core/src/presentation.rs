//! Source-local identities. An encoded record, a reconstruction target and
//! the occurrence that presents it have different lifetimes. No decoded
//! pixels, decoder handles or codec-specific state live in this index.
mod fields;
pub use fields::{FieldMismatch, FieldPair, Pairing};

use std::ops::Range;

use crate::{AnalysisSession, FrameId, FrameTime, SnapshotVec, SourceSpan, SubUnitId, TrackId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SampleId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConfigurationId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
pub struct DecodeActionId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
pub struct PictureId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DisplayEventId(pub u32);

/// One container sample. The record owns the byte ranges, syntax units
/// and packet links. Raw elementary streams can supply units directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub id: SampleId,
    pub record: FrameId,
    pub track: TrackId,
    pub epoch: Option<u64>,
    pub description: Option<u32>,
    /// Active at the beginning of the record. An action can activate an
    /// in-band replacement inside this same record.
    pub configuration: Option<ConfigurationId>,
}

impl Sample {
    /// For codecs resolving parameter sets at each unit, two configuration
    /// records may name the same active sets. The codec still checks those
    /// sets. A transition into or out of a configured stream is a boundary.
    pub fn same_decode_timeline(&self, other: &Self) -> bool {
        self.track == other.track
            && self.epoch == other.epoch
            && self.description == other.description
            && self.configuration.is_some() == other.configuration.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigurationCause {
    Description,
    SequenceHeader,
    InBand,
}

/// The record where the update became effective and the ordered inputs
/// that explain it. A derived update can also retain a previous generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Configuration {
    pub id: ConfigurationId,
    pub track: TrackId,
    pub record: FrameId,
    pub cause: ConfigurationCause,
    pub description: Option<u32>,
    pub generation: u64,
    pub previous: Option<ConfigurationId>,
    pub units: Vec<SubUnitId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureLayer {
    pub temporal: u8,
    pub spatial: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MissingDependency {
    #[error("no validated configuration")]
    Configuration,
    #[error("damaged input")]
    DamagedInput,
    #[error("reference slot {0} is empty")]
    EmptySlot(u8),
    #[error("the picture in slot {0} cannot be shown again")]
    NotShowable(u8),
    #[error("the display frame ID differs from the picture in slot {0}")]
    FrameIdMismatch(u8),
    #[error("missing frame header")]
    MissingHeader,
    #[error("missing coded payload")]
    MissingPayload,
    #[error("missing complementary field")]
    UnpairedField,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    Configure(ConfigurationId),
    Reconstruct(PictureId),
    ShowExisting { slot: u8 },
    Unresolved(MissingDependency),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeAction {
    pub id: DecodeActionId,
    pub track: TrackId,
    pub record: FrameId,
    pub sample: Option<SampleId>,
    pub configuration: Option<ConfigurationId>,
    pub units: Vec<SubUnitId>,
    pub kind: ActionKind,
    pub display: Option<DisplayEventId>,
}

/// A reconstruction target established by syntax. Rendering it requires
/// independent decoder evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picture {
    pub id: PictureId,
    pub producer: DecodeActionId,
    pub layer: Option<PictureLayer>,
}

/// One presentation occurrence in trigger order. Its media clock belongs
/// to the trigger even when the picture was coded in an earlier sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayEvent {
    pub id: DisplayEventId,
    pub trigger: DecodeActionId,
    pub target: Result<PictureId, MissingDependency>,
}

/// A candidate is a syntax-level starting point, independent of container
/// flags and of any particular backend's ability to decode the target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Restart {
    #[default]
    Unknown,
    Damaged,
    MissingConfiguration,
    Dependent,
    Candidate,
}

#[derive(Debug, Clone, Copy)]
enum RecordSource {
    Unit(TrackId),
    Sample(SampleId),
}

impl RecordSource {
    fn sample(self) -> Option<SampleId> {
        match self {
            Self::Unit(_) => None,
            Self::Sample(id) => Some(id),
        }
    }
}

#[derive(Debug, Clone)]
struct RecordLinks {
    source: RecordSource,
    actions: Range<usize>,
    restart: Restart,
    has_display: Option<bool>,
}

/// The vectors use copy-on-write pages. Completing a multi-unit action on
/// the live tail cannot change an earlier published action.
#[derive(Debug, Clone, Default)]
pub struct PresentationIndex {
    samples: SnapshotVec<Sample>,
    configurations: SnapshotVec<Configuration>,
    actions: SnapshotVec<DecodeAction>,
    pictures: SnapshotVec<Picture>,
    displays: SnapshotVec<DisplayEvent>,
    field_decisions: SnapshotVec<fields::FieldDecision>,
    field_by_source: imbl::HashMap<FrameId, usize>,
    // Only repeat presentations need a reverse entry. The immediate display
    // is already on the reconstruction action.
    repeats: imbl::HashMap<PictureId, SnapshotVec<DisplayEventId>>,
    records: SnapshotVec<RecordLinks>,
    owners: SnapshotVec<Option<DecodeActionId>>,
    // A structurally valid record can have an invalid conditional header.
    // Preserve raw ingest flags so replay always starts from the same evidence.
    pub rejected: SnapshotVec<FrameId>,
}

impl PresentationIndex {
    pub fn samples(&self) -> &SnapshotVec<Sample> {
        &self.samples
    }
    pub fn configurations(&self) -> &SnapshotVec<Configuration> {
        &self.configurations
    }
    pub fn actions(&self) -> &SnapshotVec<DecodeAction> {
        &self.actions
    }
    pub fn pictures(&self) -> &SnapshotVec<Picture> {
        &self.pictures
    }
    pub fn displays(&self) -> &SnapshotVec<DisplayEvent> {
        &self.displays
    }
    pub fn sample(&self, id: SampleId) -> Option<&Sample> {
        self.samples.get(id.0 as usize)
    }
    pub fn configuration(&self, id: ConfigurationId) -> Option<&Configuration> {
        self.configurations.get(id.0 as usize)
    }
    pub fn action(&self, id: DecodeActionId) -> Option<&DecodeAction> {
        self.actions.get(id.0 as usize)
    }
    pub fn picture(&self, id: PictureId) -> Option<&Picture> {
        self.pictures.get(id.0 as usize)
    }
    pub fn redisplays(&self, id: PictureId) -> impl Iterator<Item = &DisplayEvent> {
        self.repeats
            .get(&id)
            .into_iter()
            .flat_map(|ids| ids.iter())
            .filter_map(|id| self.display(*id))
    }
    pub fn display(&self, id: DisplayEventId) -> Option<&DisplayEvent> {
        self.displays.get(id.0 as usize)
    }

    pub fn sample_for_record(&self, record: FrameId) -> Option<&Sample> {
        self.sample(self.records.get(record.0 as usize)?.source.sample()?)
    }

    /// Configuration in force at the first coded action. NAL samples can
    /// activate a replacement without emitting a reconstruction action.
    /// The physical sample itself retains its state at entry.
    pub fn sample_for_decode(&self, record: FrameId) -> Option<Sample> {
        let mut sample = *self.sample_for_record(record)?;
        for action in self.actions_for_record(record) {
            match action.kind {
                ActionKind::Configure(id) => sample.configuration = Some(id),
                _ => {
                    sample.configuration = action.configuration;
                    break;
                }
            }
        }
        Some(sample)
    }

    pub fn record_count(&self) -> usize {
        self.records.len()
    }

    pub fn restart(&self, record: FrameId) -> Restart {
        self.records
            .get(record.0 as usize)
            .map_or(Restart::Unknown, |r| r.restart)
    }

    /// Some(false) means that the bitstream or the enclosing container
    /// explicitly suppresses output at this record, or another field owns its display.
    /// Unknown formats still have navigable container timestamps. A display
    /// with a missing picture remains an occurrence at its own time.
    pub fn has_display(&self, record: FrameId) -> Option<bool> {
        self.records.get(record.0 as usize)?.has_display
    }

    pub fn displays_for_record(&self, record: FrameId) -> impl Iterator<Item = &DisplayEvent> {
        self.actions_for_record(record)
            .filter_map(|a| self.display(a.display?))
    }

    /// Apply a container constraint after observing every codec action in
    /// the sample. Preserve the coded display events for inspection and
    /// keep reconstructions in the reference graph for future pictures.
    pub fn suppress_output(&mut self, record: FrameId) {
        self.records[record.0 as usize].has_display = Some(false);
    }

    pub fn no_display(&mut self, record: FrameId) {
        // Multiple pictures can belong to one record. Any display wins.
        self.records[record.0 as usize]
            .has_display
            .get_or_insert(false);
    }

    pub fn action_for_unit(&self, unit: SubUnitId) -> Option<&DecodeAction> {
        self.action((*self.owners.get(unit.0 as usize)?)?)
    }

    /// The record that starts reconstruction of a coded unit. A continuation
    /// retains its original physical record and byte range for navigation.
    pub fn reconstruction_record(&self, unit: &crate::SubUnit) -> FrameId {
        self.action_for_unit(unit.id)
            .filter(|a| matches!(a.kind, ActionKind::Reconstruct(_)))
            .map_or(unit.frame_id, |a| a.record)
    }

    /// Some records only supply more coded units for an earlier picture.
    /// In-band configuration stays local to the sample that supplied it.
    /// A hidden picture can still have its own actions and reference users.
    pub fn continuation_of(&self, frame: &crate::MediaFrame) -> Option<FrameId> {
        if self.has_display(frame.id) != Some(false)
            || self
                .actions_for_record(frame.id)
                .any(|a| !matches!(a.kind, ActionKind::Configure(_)))
        {
            return None;
        }
        let mut owners = frame
            .sub_units
            .iter()
            .filter_map(|&id| self.action_for_unit(id))
            .filter(|a| !matches!(a.kind, ActionKind::Configure(_)));
        let first = owners.next()?;
        (first.record < frame.id
            && matches!(first.kind, ActionKind::Reconstruct(_))
            && owners.all(|a| a.id == first.id))
        .then_some(first.record)
    }

    /// Actions triggered by this record. A continuation unit can instead
    /// belong to an earlier action, reachable through action_for_unit.
    pub fn actions_for_record(
        &self,
        id: FrameId,
    ) -> impl DoubleEndedIterator<Item = &DecodeAction> {
        let range = self
            .records
            .get(id.0 as usize)
            .map_or(0..0, |r| r.actions.clone());
        self.actions.range(range)
    }

    pub(crate) fn begin_unit(&mut self, record: FrameId, track: TrackId, restart: Restart) {
        self.begin(record, RecordSource::Unit(track), restart);
    }

    fn begin(&mut self, record: FrameId, source: RecordSource, restart: Restart) {
        debug_assert_eq!(record.0 as usize, self.records.len());
        self.records.push(RecordLinks {
            source,
            actions: self.actions.len()..self.actions.len(),
            restart,
            has_display: None,
        });
    }

    pub fn set_restart(&mut self, id: FrameId, value: Restart) {
        let current = &mut self.records[id.0 as usize].restart;
        if *current == Restart::Damaged {
            return;
        }
        if value == Restart::Damaged {
            self.rejected.push(id);
        }
        *current = value;
    }

    pub fn begin_sample(
        &mut self,
        record: FrameId,
        track: TrackId,
        restart: Restart,
        epoch: Option<u64>,
        description: Option<u32>,
    ) {
        let id = SampleId(self.samples.len() as u32);
        self.samples.push(Sample {
            id,
            record,
            track,
            epoch,
            description,
            configuration: None,
        });
        self.begin(record, RecordSource::Sample(id), restart);
    }

    /// A sample exists before its first action, even if the codec is unknown.
    pub fn set_sample_configuration(
        &mut self,
        record: FrameId,
        configuration: Option<ConfigurationId>,
    ) {
        if let Some(sample) = self
            .records
            .get(record.0 as usize)
            .and_then(|r| r.source.sample())
        {
            self.samples[sample.0 as usize].configuration = configuration;
        }
    }

    pub fn configure(
        &mut self,
        build: impl FnOnce(ConfigurationId) -> Configuration,
    ) -> ConfigurationId {
        let id = ConfigurationId(self.configurations.len() as u32);
        self.configurations.push(build(id));
        id
    }

    pub fn push(
        &mut self,
        record: FrameId,
        track: TrackId,
        configuration: Option<ConfigurationId>,
        kind: ActionKind,
        units: Vec<SubUnitId>,
    ) -> DecodeActionId {
        let id = DecodeActionId(self.actions.len() as u32);
        for unit in &units {
            self.link(*unit, id);
        }
        let links = &mut self.records[record.0 as usize];
        debug_assert_eq!(links.actions.end, self.actions.len());
        links.actions.end += 1;
        self.actions.push(DecodeAction {
            id,
            record,
            track,
            configuration,
            kind,
            sample: links.source.sample(),
            units,
            display: None,
        });
        id
    }

    fn link(&mut self, unit: SubUnitId, action: DecodeActionId) {
        while self.owners.len() <= unit.0 as usize {
            self.owners.push(None);
        }
        self.owners[unit.0 as usize] = Some(action);
    }

    pub fn extend(&mut self, action: DecodeActionId, unit: SubUnitId) {
        self.link(unit, action);
        self.actions[action.0 as usize].units.push(unit);
    }

    /// Keep the physical inputs of a pending action when the producer
    /// learns why it cannot complete the picture.
    pub fn reject_pending(&mut self, id: DecodeActionId, reason: MissingDependency) {
        let action = &mut self.actions[id.0 as usize];
        debug_assert!(matches!(action.kind, ActionKind::Unresolved(_)));
        action.kind = ActionKind::Unresolved(reason);
    }

    pub fn reconstruct(
        &mut self,
        record: FrameId,
        track: TrackId,
        configuration: Option<ConfigurationId>,
        unit: SubUnitId,
        layer: Option<PictureLayer>,
        show: bool,
    ) -> Picture {
        let producer = self.push(
            record,
            track,
            configuration,
            ActionKind::Unresolved(MissingDependency::MissingPayload),
            vec![unit],
        );
        self.complete(producer, layer, show)
    }

    pub fn complete(
        &mut self,
        producer: DecodeActionId,
        layer: Option<PictureLayer>,
        show: bool,
    ) -> Picture {
        let id = PictureId(self.pictures.len() as u32);
        self.actions[producer.0 as usize].kind = ActionKind::Reconstruct(id);
        let picture = Picture {
            id,
            producer,
            layer,
        };
        self.pictures.push(picture);
        if show {
            self.present(producer, Ok(id));
        } else {
            self.no_display(self.actions[producer.0 as usize].record);
        }
        picture
    }

    pub fn present(
        &mut self,
        trigger: DecodeActionId,
        target: Result<PictureId, MissingDependency>,
    ) {
        let id = DisplayEventId(self.displays.len() as u32);
        debug_assert!(self.actions[trigger.0 as usize].display.is_none());
        if let Ok(picture) = target
            && self.picture(picture).is_some_and(|p| p.producer != trigger)
        {
            self.repeats.entry(picture).or_default().push(id);
        }
        self.actions[trigger.0 as usize].display = Some(id);
        let record = self.actions[trigger.0 as usize].record;
        self.records[record.0 as usize].has_display = Some(true);
        self.displays.push(DisplayEvent {
            id,
            trigger,
            target,
        });
    }
}

impl AnalysisSession {
    pub fn presentation(&self) -> &PresentationIndex {
        &self.navigation().presentation
    }

    pub fn display_time(&self, id: DisplayEventId) -> Option<FrameTime> {
        let event = self.presentation().display(id)?;
        self.frame_time(self.presentation().action(event.trigger)?.record)
    }

    /// The final physical record consumed by the action, in decoding order.
    pub fn action_last_record(&self, id: DecodeActionId) -> Option<FrameId> {
        let action = self.presentation().action(id)?;
        Some(self.sub_unit(*action.units.last()?)?.frame_id)
    }

    /// The last continuation supplying a picture owned by this record.
    /// A later hidden picture with its own action does not extend this one.
    pub fn picture_continuation(&self, owner: FrameId) -> Option<FrameId> {
        let graph = self.presentation();
        graph
            .actions_for_record(owner)
            .filter(|a| matches!(a.kind, ActionKind::Reconstruct(_)))
            .filter_map(|a| self.action_last_record(a.id))
            .filter(|&id| {
                id > owner && self.frame(id).and_then(|f| graph.continuation_of(f)) == Some(owner)
            })
            .max()
    }

    /// Each origin remains in its own source coordinate system. Never
    /// replace disjoint units with their bounding byte range.
    pub fn action_spans(&self, id: DecodeActionId) -> impl Iterator<Item = SourceSpan> + '_ {
        self.unit_spans(
            self.presentation()
                .action(id)
                .into_iter()
                .flat_map(|a| &a.units),
        )
    }

    /// Direct inputs of this generation only. Follow Configuration::previous
    /// for inputs retained from a prior in-band generation.
    pub fn configuration_spans(
        &self,
        id: ConfigurationId,
    ) -> impl Iterator<Item = SourceSpan> + '_ {
        self.unit_spans(
            self.presentation()
                .configuration(id)
                .into_iter()
                .flat_map(|c| &c.units),
        )
    }

    fn unit_spans<'a>(
        &'a self,
        units: impl Iterator<Item = &'a SubUnitId> + 'a,
    ) -> impl Iterator<Item = SourceSpan> + 'a {
        units
            .filter_map(|unit| self.sub_unit(*unit))
            .flat_map(|unit| self.unit_ranges(unit))
            .map(|range| SourceSpan {
                source: self.source_id,
                range: range.clone(),
            })
    }

    pub fn sample_spans(&self, id: SampleId) -> impl Iterator<Item = SourceSpan> + '_ {
        self.presentation()
            .sample(id)
            .into_iter()
            .filter_map(|s| self.frame(s.record))
            .flat_map(|frame| self.sample_ranges(frame))
            .map(|range| SourceSpan {
                source: self.source_id,
                range: range.clone(),
            })
    }
}
