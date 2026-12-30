//! Source-local identities. An encoded record, a reconstruction target and
//! the occurrence that presents it have different lifetimes. No decoded
//! pixels, decoder handles or codec-specific state live in this index.
use std::ops::Range;

use crate::{AnalysisSession, FrameId, FrameTime, SnapshotVec, SourceSpan, SubUnitId, TrackId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SampleId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConfigurationId(pub u32);
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct DecodeActionId(pub u32);
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct PictureId(pub u32);
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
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
    /// AV2 extended layer (X), independent of its embedded layer (M).
    pub extended: Option<u8>,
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
    /// The action's own occurrence at this anchor, including a terminal
    /// release of its own reconstruction. See `is_direct_display` for
    /// occurrences established by the instruction itself.
    /// Use `displays_for_action` to include output released from earlier pictures.
    pub display: Option<DisplayEventId>,
}

/// Output signalling of an individual reconstruction. Multiple reconstructions
/// in one source record can have different output decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PictureOutput {
    /// The reconstruction itself triggers a display event.
    Immediate,
    /// Explicitly withheld at reconstruction. A later action can redisplay it.
    Hidden,
    /// A later trigger can release this picture for display.
    Implicit,
    /// An output event or explicit suppression has not been established.
    Unknown,
}

/// A reconstruction target established by syntax. Rendering it requires
/// independent decoder evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picture {
    pub id: PictureId,
    pub producer: DecodeActionId,
    pub layer: Option<PictureLayer>,
    pub output: PictureOutput,
}

/// What established an occurrence in presentation order.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayRelease {
    /// A decode or display instruction, including its implicit releases.
    #[default]
    Instruction,
    /// The end of a complete bitstream released a pending reconstruction.
    EndOfBitstream,
}

/// Role of a coded auxiliary plane. An occurrence stays inspectable even
/// when ordinary playback only presents the texture. Unrecognized and
/// conflicting declarations must not turn a mask into a colour picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuxiliaryPlane {
    Alpha,
    Depth,
    ObjectMask,
    Segmentation,
    GainMap,
    Unspecified(u8),
    Reserved(u8),
    Conflicting,
}

/// One presentation occurrence in trigger order. An implicit output keeps
/// the composition time of its coded sample. Explicit redisplay uses the
/// sample with the display instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayEvent {
    pub id: DisplayEventId,
    /// For a terminal release this is the last frame instruction, used
    /// only as a navigation anchor. It does not supply the picture's clock.
    pub trigger: DecodeActionId,
    pub release: DisplayRelease,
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

#[derive(Debug, Clone, Default)]
struct RecordLinks {
    sample: Option<SampleId>,
    actions: Range<usize>,
    restart: Restart,
    has_display: Option<bool>,
    // A container may timestamp a group without identifying the presentation
    // instant of any individual picture in it.
    unbound_display_time: bool,
    // A movie edit is applied to the sample supplying composition time.
    // The same action can still release another sample's pending picture.
    excluded_clock: bool,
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
    // Only actions that release other pictures need a range. An ordinary
    // action already identifies its sole event.
    display_groups: imbl::HashMap<DecodeActionId, Range<usize>>,
    // Reverse links for later triggers, including first implicit output.
    repeats: imbl::HashMap<PictureId, SnapshotVec<DisplayEventId>>,
    // The first coded unit identifies an auxiliary instruction even when
    // its output is released by a different record or a different layer.
    auxiliary: imbl::HashMap<SubUnitId, AuxiliaryPlane>,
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

    pub fn first_display_for_picture(&self, id: PictureId) -> Option<&DisplayEvent> {
        let action = self.action(self.picture(id)?.producer)?;
        action
            .display
            .and_then(|event| self.display(event))
            .or_else(|| self.redisplays(id).next())
    }

    fn direct_display_action(&self, id: DisplayEventId) -> Option<&DecodeAction> {
        let event = self.display(id)?;
        let action = self.action(event.trigger)?;
        (event.release == DisplayRelease::Instruction && action.display == Some(id))
            .then_some(action)
    }

    /// The trigger instruction's own display. A terminal occurrence can
    /// share both its anchor and picture with that instruction.
    pub fn is_direct_display(&self, id: DisplayEventId) -> bool {
        self.direct_display_action(id).is_some()
    }

    /// Only the show-existing instruction's own occurrence is explicit.
    /// The same action may also release a pending output of the same picture.
    pub fn is_explicit_redisplay(&self, id: DisplayEventId) -> bool {
        self.direct_display_action(id)
            .is_some_and(|a| matches!(a.kind, ActionKind::ShowExisting { .. }))
    }

    /// The output signalled by the reconstruction, excluding independent
    /// requests to show it again. An earlier redisplay cannot satisfy a
    /// pending implicit output or supply its composition timestamp.
    pub fn reconstruction_display(&self, id: PictureId) -> Option<&DisplayEvent> {
        let picture = self.picture(id)?;
        match picture.output {
            PictureOutput::Immediate => self.display(self.action(picture.producer)?.display?),
            PictureOutput::Implicit => self
                .action(picture.producer)?
                .display
                .and_then(|event| self.display(event))
                .or_else(|| {
                    self.redisplays(id)
                        .find(|e| !self.is_explicit_redisplay(e.id))
                }),
            PictureOutput::Unknown | PictureOutput::Hidden => None,
        }
    }

    /// The occurrence owned by this instruction, excluding other pictures
    /// it releases and later redisplays of the picture it produced.
    pub fn instruction_display(&self, id: DecodeActionId) -> Option<&DisplayEvent> {
        let action = self.action(id)?;
        match action.kind {
            ActionKind::Reconstruct(picture) => self.reconstruction_display(picture),
            ActionKind::ShowExisting { .. } => self.display(action.display?),
            _ => None,
        }
    }

    /// All the occurrences triggered by this action, in presentation order.
    pub fn displays_for_action(&self, id: DecodeActionId) -> impl Iterator<Item = &DisplayEvent> {
        let range = self.display_groups.get(&id).cloned().unwrap_or_else(|| {
            self.action(id)
                .and_then(|a| a.display)
                .map_or(0..0, |event| {
                    let start = event.0 as usize;
                    start..start + 1
                })
        });
        self.displays.range(range)
    }

    pub fn sample_for_record(&self, record: FrameId) -> Option<&Sample> {
        self.sample(self.records.get(record.0 as usize)?.sample?)
    }

    pub fn restart(&self, record: FrameId) -> Restart {
        self.records
            .get(record.0 as usize)
            .map_or(Restart::Unknown, |r| r.restart)
    }

    /// Some(false) means that the bitstream or the enclosing container
    /// explicitly suppresses output at this record.
    /// Unknown formats still have navigable container timestamps. A display
    /// with a missing picture remains an occurrence at its own time.
    pub fn has_display(&self, record: FrameId) -> Option<bool> {
        self.records.get(record.0 as usize)?.has_display
    }

    /// The container excludes this record's clock from presentation. The
    /// record can still release a visible picture with a different clock.
    pub fn clock_excluded(&self, record: FrameId) -> bool {
        self.records
            .get(record.0 as usize)
            .is_some_and(|r| r.excluded_clock)
    }

    /// Whether the sample itself can be used for a record-based preview.
    /// An explicit display may still be addressed through its trigger.
    pub fn allows_record_preview(&self, record: FrameId) -> bool {
        !self.clock_excluded(record) && self.has_display(record) != Some(false)
    }

    /// The unique independent occurrence when an API cannot select among
    /// siblings. The default card shows the last release.
    pub fn sole_record_display(&self, record: FrameId) -> Option<&DisplayEvent> {
        if !self.allows_record_preview(record) {
            return None;
        }
        let mut displays = self.displays_for_record(record);
        let only = displays.next()?;
        displays.next().is_none().then_some(only)
    }

    /// Only record-oriented media may use the source clock directly.
    /// Once coded pictures or show instructions are indexed, an occurrence
    /// needs its own display clock. A pending producer does not supply one.
    pub fn uses_record_presentation(&self, record: FrameId) -> bool {
        !self
            .records
            .get(record.0 as usize)
            .is_some_and(|r| r.has_display.is_some() || r.unbound_display_time)
            && !self.actions_for_record(record).any(|a| {
                matches!(
                    a.kind,
                    ActionKind::Reconstruct(_) | ActionKind::ShowExisting { .. }
                )
            })
    }

    /// Independent presentations. Auxiliary occurrences remain inspectable
    /// on their actions and in the full display list.
    pub fn displays_for_record(&self, record: FrameId) -> impl Iterator<Item = &DisplayEvent> {
        self.actions_for_record(record)
            .flat_map(|a| self.displays_for_action(a.id))
            .filter(|event| !self.is_auxiliary_display(event.id))
    }

    /// The last independent release for a record-oriented preview. A movie
    /// edit may exclude the trigger while leaving another picture visible.
    /// Such a release remains addressable by its explicit display ID.
    pub fn default_display(&self, record: FrameId) -> Option<&DisplayEvent> {
        if !self.allows_record_preview(record) {
            return None;
        }
        self.displays_for_record(record).last()
    }

    /// Bind the auxiliary role to the instruction's first unit before indexing it.
    pub fn mark_auxiliary(&mut self, first: SubUnitId, plane: AuxiliaryPlane) {
        self.auxiliary.insert(first, plane);
    }

    fn instruction_plane(&self, action: &DecodeAction) -> Option<AuxiliaryPlane> {
        self.auxiliary.get(action.units.first()?).copied()
    }

    /// The instruction supplying an occurrence's clock and associated
    /// planes. An explicit redisplay and an implicit release may refer to
    /// the same picture in one batch yet have different instructions.
    pub fn display_instruction(&self, id: DisplayEventId) -> Option<&DecodeAction> {
        let event = self.display(id)?;
        if self.is_explicit_redisplay(id) {
            return self.action(event.trigger);
        }
        let clock = event
            .target
            .ok()
            .and_then(|picture| self.picture(picture))
            .filter(|p| p.output == PictureOutput::Implicit)
            .map_or(event.trigger, |p| p.producer);
        self.action(clock)
    }

    /// Resolve the role at the output instruction, including a delayed
    /// release whose trigger belongs to another layer or configuration.
    pub fn auxiliary_plane(&self, id: DisplayEventId) -> Option<AuxiliaryPlane> {
        if self.auxiliary.is_empty() {
            return None;
        }
        self.instruction_plane(self.display_instruction(id)?)
    }

    /// A reconstruction keeps its own role even when a later instruction
    /// presents it under another declaration or it is never displayed.
    pub fn picture_plane(&self, id: PictureId) -> Option<AuxiliaryPlane> {
        self.instruction_plane(self.action(self.picture(id)?.producer)?)
    }

    pub fn is_auxiliary_display(&self, id: DisplayEventId) -> bool {
        self.auxiliary_plane(id).is_some()
    }

    /// A record with no output may still have one inspectable producer.
    /// This does not create a display or make a hidden picture visible.
    pub fn sole_reconstruction(&self, record: FrameId) -> Option<PictureId> {
        if self.has_display(record).is_some() {
            return None;
        }
        let mut actions = self
            .actions_for_record(record)
            .filter(|a| !matches!(a.kind, ActionKind::Configure(_)));
        let producer = actions.next()?;
        let ActionKind::Reconstruct(id) = producer.kind else {
            return None;
        };
        (self.instruction_plane(producer).is_none()
            && actions.next().is_none()
            && matches!(
                self.picture(id)?.output,
                PictureOutput::Unknown | PictureOutput::Implicit
            ))
        .then_some(id)
    }

    /// Apply a container constraint after observing every codec action in
    /// the sample. Preserve the coded display events for inspection and
    /// keep reconstructions in the reference graph for future pictures.
    pub fn suppress_output(&mut self, record: FrameId) {
        self.records[record.0 as usize].has_display = Some(false);
    }

    /// Register the edit before observing codec actions. An excluded sample
    /// can remain a decode dependency or be shown again by a later instruction.
    pub(crate) fn exclude_clock(&mut self, record: FrameId) {
        self.records[record.0 as usize].excluded_clock = true;
        self.no_display(record);
    }

    pub fn no_display(&mut self, record: FrameId) {
        // Multiple pictures can belong to one record. Any display wins.
        self.records[record.0 as usize]
            .has_display
            .get_or_insert(false);
    }

    /// Preserve the source record's clock without assigning it to the
    /// display events of an aggregate or a fragment.
    pub fn unbind_display_time(&mut self, record: FrameId) {
        self.records[record.0 as usize].unbound_display_time = true;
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

    pub fn begin(&mut self, record: FrameId, restart: Restart) {
        debug_assert_eq!(record.0 as usize, self.records.len());
        self.records.push(RecordLinks {
            sample: None,
            actions: self.actions.len()..self.actions.len(),
            restart,
            has_display: None,
            unbound_display_time: false,
            excluded_clock: false,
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

    pub fn add_sample(
        &mut self,
        record: FrameId,
        track: TrackId,
        epoch: Option<u64>,
        description: Option<u32>,
        configuration: Option<ConfigurationId>,
    ) {
        let id = SampleId(self.samples.len() as u32);
        self.samples.push(Sample {
            id,
            record,
            track,
            epoch,
            description,
            configuration,
        });
        self.records[record.0 as usize].sample = Some(id);
    }

    /// A sample exists before its first action, even if the codec is unknown.
    pub fn set_sample_configuration(
        &mut self,
        record: FrameId,
        configuration: Option<ConfigurationId>,
    ) {
        if let Some(sample) = self.records.get(record.0 as usize).and_then(|r| r.sample) {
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
            sample: links.sample,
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
        let output = if show {
            PictureOutput::Immediate
        } else {
            self.no_display(self.actions[producer.0 as usize].record);
            PictureOutput::Hidden
        };
        self.complete_with_output(producer, layer, output)
    }

    /// Commit one reconstruction and any immediate display. For aggregate
    /// records, the caller can only assert `no_display` after examining all
    /// instructions, including unresolved ones.
    pub fn complete_with_output(
        &mut self,
        producer: DecodeActionId,
        layer: Option<PictureLayer>,
        output: PictureOutput,
    ) -> Picture {
        self.complete_with_implicit_outputs(producer, layer, output, &[], &[])
    }

    /// Commit the picture before resolving output references. A refresh can
    /// release this very picture, even if its instruction is not immediate.
    pub fn complete_with_implicit_outputs(
        &mut self,
        producer: DecodeActionId,
        layer: Option<PictureLayer>,
        output: PictureOutput,
        before: &[SubUnitId],
        after: &[SubUnitId],
    ) -> Picture {
        let id = PictureId(self.pictures.len() as u32);
        self.actions[producer.0 as usize].kind = ActionKind::Reconstruct(id);
        let picture = Picture {
            id,
            producer,
            layer,
            output,
        };
        self.pictures.push(picture);
        self.present_with_implicit_outputs(
            producer,
            (output == PictureOutput::Immediate).then_some(id),
            before,
            after,
        );
        picture
    }

    /// Resolve a batch of deferred outputs on either a reconstruction or
    /// a show-existing action. An unresolved source invalidates the entire
    /// inferred order, while the explicit output remains authoritative.
    pub fn present_with_implicit_outputs(
        &mut self,
        trigger: DecodeActionId,
        current: Option<PictureId>,
        before: &[SubUnitId],
        after: &[SubUnitId],
    ) {
        let track = self.actions[trigger.0 as usize].track;
        let (before, after) = self
            .resolve_implicit(track, before)
            .zip(self.resolve_implicit(track, after))
            .unwrap_or_default();
        let start = self.displays.len();
        for &prior in &before {
            self.append_implicit(trigger, prior, DisplayRelease::Instruction);
        }
        if let Some(picture) = current {
            self.present(trigger, Ok(picture));
        }
        for &prior in &after {
            self.append_implicit(trigger, prior, DisplayRelease::Instruction);
        }
        if !before.is_empty() || !after.is_empty() {
            self.display_groups
                .insert(trigger, start..self.displays.len());
        }
    }

    fn resolve_implicit(&self, track: TrackId, units: &[SubUnitId]) -> Option<Vec<PictureId>> {
        units
            .iter()
            .map(|&unit| {
                let action = self.action_for_unit(unit)?;
                let ActionKind::Reconstruct(picture) = action.kind else {
                    return None;
                };
                (action.track == track && self.picture(picture)?.output == PictureOutput::Implicit)
                    .then_some(picture)
            })
            .collect()
    }

    /// Append the codec's final batch while the last frame instruction is
    /// still current. Its displays stay first, with their original causes.
    /// Reject an incomplete or repeated batch before publishing any part.
    #[must_use]
    pub fn finish_implicit_outputs(&mut self, anchor: DecodeActionId, units: &[SubUnitId]) -> bool {
        let Some(action) = self.actions.last().filter(|a| a.id == anchor) else {
            return false;
        };
        if !matches!(
            action.kind,
            ActionKind::Reconstruct(_) | ActionKind::ShowExisting { .. }
        ) || units.len() > self.pictures.len()
        {
            return false;
        }
        if units.is_empty() {
            return true;
        }
        let Some(pictures) = self.resolve_implicit(action.track, units) else {
            return false;
        };
        let mut seen = std::collections::HashSet::with_capacity(pictures.len());
        for &picture in &pictures {
            // Apply the movie edit at append_display, exactly as for an
            // in-band release. An excluded producer is still a valid ID.
            if !seen.insert(picture) || self.reconstruction_display(picture).is_some() {
                return false;
            }
        }
        let start = self
            .displays_for_action(anchor)
            .next()
            .map_or(self.displays.len(), |e| e.id.0 as usize);
        for picture in pictures {
            self.append_implicit(anchor, picture, DisplayRelease::EndOfBitstream);
        }
        self.display_groups
            .insert(anchor, start..self.displays.len());
        true
    }

    pub fn present(
        &mut self,
        trigger: DecodeActionId,
        target: Result<PictureId, MissingDependency>,
    ) {
        debug_assert!(self.actions[trigger.0 as usize].display.is_none());
        let id = self.append_display(trigger, target, trigger, DisplayRelease::Instruction);
        self.actions[trigger.0 as usize].display = id;
    }

    fn append_implicit(
        &mut self,
        trigger: DecodeActionId,
        picture: PictureId,
        release: DisplayRelease,
    ) {
        let producer = self.pictures[picture.0 as usize].producer;
        self.append_display(trigger, Ok(picture), producer, release);
    }

    fn append_display(
        &mut self,
        trigger: DecodeActionId,
        target: Result<PictureId, MissingDependency>,
        clock: DecodeActionId,
        release: DisplayRelease,
    ) -> Option<DisplayEventId> {
        let record = self.actions[trigger.0 as usize].record;
        let time = self.actions[clock.0 as usize].record;
        if self.records[time.0 as usize].excluded_clock {
            return None;
        }
        let id = DisplayEventId(self.displays.len() as u32);
        if let Ok(picture) = target
            && let Some(produced) = self.picture(picture)
        {
            if produced.producer == trigger {
                self.actions[trigger.0 as usize].display = Some(id);
            } else {
                self.repeats.entry(picture).or_default().push(id);
            }
        }
        // An auxiliary occurrence says nothing about the other instructions
        // in this record. Only the owner of the complete record can exclude
        // it from the presentation-time index.
        if self.auxiliary.is_empty()
            || self
                .instruction_plane(&self.actions[clock.0 as usize])
                .is_none()
        {
            self.records[record.0 as usize].has_display = Some(true);
        }
        self.displays.push(DisplayEvent {
            id,
            trigger,
            release,
            target,
        });
        Some(id)
    }
}

impl AnalysisSession {
    pub fn presentation(&self) -> &PresentationIndex {
        &self.navigation().presentation
    }

    /// Sample supplying the composition clock and duration. A deferred
    /// output keeps the producer's sample even when a show-existing
    /// instruction displayed the same picture earlier in the same batch.
    /// This identity alone does not bind a group timestamp to an occurrence.
    pub fn display_clock_record(&self, id: DisplayEventId) -> Option<FrameId> {
        Some(self.presentation().display_instruction(id)?.record)
    }

    pub fn display_time(&self, id: DisplayEventId) -> Option<FrameTime> {
        let record = self.display_clock_record(id)?;
        if self
            .presentation()
            .records
            .get(record.0 as usize)?
            .unbound_display_time
        {
            return None;
        }
        self.frame_time(record)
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

    /// Last physical input needed to preserve this record's presentation.
    /// A deferred picture can be released by a later, independently coded
    /// action. Separate redisplay requests have their own composition clock.
    pub fn presentation_end_record(&self, owner: FrameId) -> FrameId {
        let graph = self.presentation();
        let mut end = self.picture_continuation(owner).unwrap_or(owner);
        for action in graph.actions_for_record(owner) {
            let ActionKind::Reconstruct(picture) = action.kind else {
                continue;
            };
            let Some(display) = graph.reconstruction_display(picture) else {
                continue;
            };
            if display.trigger != action.id
                && let Some(trigger) = graph.action(display.trigger)
            {
                end = end.max(trigger.record);
                if let Some(last) = self.action_last_record(trigger.id) {
                    end = end.max(last);
                }
            }
        }
        end
    }

    /// Identify auxiliary tracks included in the primary presentation.
    pub fn is_paired_auxiliary(&self, track: TrackId) -> bool {
        self.queries()
            .container()
            .is_some_and(|c| c.is_paired_auxiliary(track))
    }

    /// Extend a presentation-time cut through the necessary release
    /// instructions on the main track and any paired auxiliary planes.
    pub fn presentation_clip_end(&self, owner: FrameId) -> FrameId {
        let end = self.presentation_end_record(owner);
        match (self.queries().container(), self.frame(owner)) {
            (Some(container), Some(frame)) => container.paired_clip_end(frame.track_id, end),
            _ => end,
        }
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
        let configuration = self.presentation().configuration(id);
        let base = configuration.and_then(|c| self.queries().container()?.configuration_base(c));
        base.into_iter()
            .map(|range| SourceSpan {
                source: self.source_id,
                range,
            })
            .chain(self.unit_spans(configuration.into_iter().flat_map(|c| &c.units)))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_redisplay_cannot_confirm_or_replace_the_reconstructions_implicit_output() {
        let mut graph = PresentationIndex::default();
        graph.begin(FrameId(0), Restart::Unknown);
        let source = SubUnitId(0);
        let producer = graph.push(
            FrameId(0),
            TrackId(0),
            None,
            ActionKind::Unresolved(MissingDependency::MissingPayload),
            vec![source],
        );
        let picture = graph.complete_with_output(producer, None, PictureOutput::Implicit);
        graph.begin(FrameId(1), Restart::Unknown);
        let show = graph.push(
            FrameId(1),
            TrackId(0),
            None,
            ActionKind::ShowExisting { slot: 1 },
            vec![SubUnitId(1)],
        );
        graph.present(show, Ok(picture.id));
        let first = graph.first_display_for_picture(picture.id).unwrap();
        assert!(graph.is_explicit_redisplay(first.id));
        assert!(graph.reconstruction_display(picture.id).is_none());
        graph.begin(FrameId(2), Restart::Unknown);
        let next = graph.push(
            FrameId(2),
            TrackId(0),
            None,
            ActionKind::ShowExisting { slot: 1 },
            vec![SubUnitId(2)],
        );
        graph.present_with_implicit_outputs(next, Some(picture.id), &[], &[source]);
        assert!(graph.is_explicit_redisplay(DisplayEventId(1)));
        let actual = graph.reconstruction_display(picture.id).unwrap();
        assert_eq!(actual.id, DisplayEventId(2));
        assert!(!graph.is_explicit_redisplay(actual.id));
    }

    #[test]
    fn a_sole_display_at_its_producer_can_require_the_end_of_the_bitstream() {
        for (output, direct) in [
            (PictureOutput::Immediate, true),
            (PictureOutput::Implicit, false),
        ] {
            let mut graph = PresentationIndex::default();
            graph.begin(FrameId(0), Restart::Candidate);
            let unit = SubUnitId(0);
            let producer = graph.push(
                FrameId(0),
                TrackId(0),
                None,
                ActionKind::Unresolved(MissingDependency::MissingPayload),
                vec![unit],
            );
            graph.complete_with_output(producer, None, output);
            if !direct {
                assert!(graph.finish_implicit_outputs(producer, &[unit]));
            }
            let event = graph.instruction_display(producer).unwrap();
            assert_eq!(event.trigger, producer);
            assert_eq!(graph.action(producer).unwrap().display, Some(event.id));
            assert_eq!(graph.displays_for_action(producer).count(), 1);
            assert_eq!(graph.is_direct_display(event.id), direct);
            assert_eq!(graph.display_instruction(event.id).unwrap().id, producer);
            assert_eq!(
                serde_json::json!(event.release),
                if direct {
                    "instruction"
                } else {
                    "end_of_bitstream"
                }
            );
        }
        assert_eq!(DisplayRelease::default(), DisplayRelease::Instruction);
    }

    #[test]
    fn terminal_batch_is_atomic_and_keeps_the_last_instructions_redisplay() {
        let mut graph = PresentationIndex::default();
        for (id, output) in [
            PictureOutput::Implicit,
            PictureOutput::Hidden,
            PictureOutput::Implicit,
        ]
        .into_iter()
        .enumerate()
        {
            let record = FrameId(id as u32);
            graph.begin(record, Restart::Unknown);
            let action = graph.push(
                record,
                TrackId(0),
                None,
                ActionKind::Unresolved(MissingDependency::MissingPayload),
                vec![SubUnitId(record.0)],
            );
            graph.complete_with_output(action, None, output);
        }
        graph.begin(FrameId(3), Restart::Unknown);
        let show = graph.push(
            FrameId(3),
            TrackId(0),
            None,
            ActionKind::ShowExisting { slot: 1 },
            vec![SubUnitId(3)],
        );
        graph.present_with_implicit_outputs(show, Some(PictureId(0)), &[SubUnitId(2)], &[]);
        for bad in [0, 1, 2, 3, 4] {
            assert!(!graph.finish_implicit_outputs(show, &[SubUnitId(0), SubUnitId(bad)]));
            assert_eq!(graph.displays().len(), 2);
            assert!(graph.reconstruction_display(PictureId(0)).is_none());
        }
        assert!(graph.finish_implicit_outputs(show, &[SubUnitId(0)]));
        let events: Vec<_> = graph.displays_for_action(show).collect();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].release, DisplayRelease::Instruction);
        assert_eq!(events[1].release, DisplayRelease::Instruction);
        assert_eq!(events[2].release, DisplayRelease::EndOfBitstream);
        assert_eq!(events[1].target, events[2].target);
        assert_eq!(graph.instruction_display(show), Some(events[1]));
        assert_eq!(graph.reconstruction_display(PictureId(0)), Some(events[2]));
        assert_eq!(
            graph.display_instruction(events[2].id).unwrap().record,
            FrameId(0)
        );
        assert!(!graph.is_explicit_redisplay(events[2].id));
        assert!(!graph.finish_implicit_outputs(show, &[SubUnitId(0)]));
        assert_eq!(graph.displays().len(), 3);
    }

    #[test]
    fn movie_edits_filter_explicit_and_delayed_occurrences_by_their_own_clocks() {
        for excluded in [FrameId(0), FrameId(1)] {
            let mut graph = PresentationIndex::default();
            let source = SubUnitId(0);
            graph.begin(FrameId(0), Restart::Unknown);
            if excluded == FrameId(0) {
                graph.exclude_clock(excluded);
            }
            let producer = graph.push(
                FrameId(0),
                TrackId(0),
                None,
                ActionKind::Unresolved(MissingDependency::MissingPayload),
                vec![source],
            );
            let picture = graph.complete_with_output(producer, None, PictureOutput::Implicit);
            graph.begin(FrameId(1), Restart::Unknown);
            if excluded == FrameId(1) {
                graph.exclude_clock(excluded);
            }
            let show = graph.push(
                FrameId(1),
                TrackId(0),
                None,
                ActionKind::ShowExisting { slot: 1 },
                vec![SubUnitId(1)],
            );
            graph.present_with_implicit_outputs(show, Some(picture.id), &[], &[source]);
            assert_eq!(graph.displays().len(), 1);
            let display = graph.displays_for_action(show).next().unwrap();
            assert_eq!(display.target, Ok(picture.id));
            assert_eq!(
                graph.is_explicit_redisplay(display.id),
                excluded == FrameId(0)
            );
            assert_eq!(
                graph.reconstruction_display(picture.id).is_some(),
                excluded == FrameId(1)
            );
            assert_eq!(graph.has_display(FrameId(1)), Some(true));
            assert_eq!(graph.displays_for_record(FrameId(1)).count(), 1);
            let expected = (excluded == FrameId(0)).then_some(display.id);
            assert_eq!(
                graph.sole_record_display(FrameId(1)).map(|d| d.id),
                expected
            );
            assert_eq!(graph.default_display(FrameId(1)).map(|d| d.id), expected);
        }
    }

    #[test]
    fn only_record_oriented_media_uses_the_sample_clock_directly() {
        let mut graph = PresentationIndex::default();
        graph.begin(FrameId(0), Restart::Unknown);
        assert!(graph.uses_record_presentation(FrameId(0)));
        for (record, output) in [
            (1, PictureOutput::Immediate),
            (2, PictureOutput::Implicit),
            (3, PictureOutput::Unknown),
            (4, PictureOutput::Hidden),
        ] {
            graph.begin(FrameId(record), Restart::Unknown);
            let action = graph.push(
                FrameId(record),
                TrackId(0),
                None,
                ActionKind::Unresolved(MissingDependency::MissingPayload),
                vec![],
            );
            let picture = graph.complete_with_output(action, None, output);
            assert!(!graph.uses_record_presentation(FrameId(record)));
            assert_eq!(
                graph.sole_reconstruction(FrameId(record)),
                matches!(output, PictureOutput::Unknown | PictureOutput::Implicit)
                    .then_some(picture.id)
            );
        }
        graph.begin(FrameId(5), Restart::Unknown);
        graph.begin(FrameId(6), Restart::Unknown);
        graph.suppress_output(FrameId(5));
        graph.unbind_display_time(FrameId(6));
        assert!(!graph.uses_record_presentation(FrameId(5)));
        assert!(!graph.uses_record_presentation(FrameId(6)));
        assert_eq!(graph.displays().len(), 1);
        graph.begin(FrameId(7), Restart::Unknown);
        for output in [PictureOutput::Implicit, PictureOutput::Unknown] {
            let action = graph.push(
                FrameId(7),
                TrackId(0),
                None,
                ActionKind::Unresolved(MissingDependency::MissingPayload),
                vec![],
            );
            graph.complete_with_output(action, None, output);
        }
        assert!(graph.sole_reconstruction(FrameId(7)).is_none());
    }
}
