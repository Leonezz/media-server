//! Source-local identities. An encoded record, a reconstruction target and
//! the occurrence that presents it have different lifetimes. No decoded
//! pixels, decoder handles or codec-specific state live in this index.
use std::ops::Range;

use crate::{AnalysisSession, FrameId, FrameTime, SnapshotVec, SourceSpan, SubUnitId, TrackId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SampleId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConfigurationId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DecodeActionId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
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

#[derive(Debug, Clone, Default)]
struct RecordLinks {
    sample: Option<SampleId>,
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
    records: SnapshotVec<RecordLinks>,
    owners: SnapshotVec<Option<DecodeActionId>>,
    // A structurally valid record can have an invalid conditional header.
    // Preserve raw ingest flags so replay always starts from the same evidence.
    pub(crate) rejected: SnapshotVec<FrameId>,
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
    pub fn display(&self, id: DisplayEventId) -> Option<&DisplayEvent> {
        self.displays.get(id.0 as usize)
    }

    pub fn sample_for_record(&self, record: FrameId) -> Option<&Sample> {
        self.sample(self.records.get(record.0 as usize)?.sample?)
    }

    pub fn restart(&self, record: FrameId) -> Restart {
        self.records
            .get(record.0 as usize)
            .map_or(Restart::Unknown, |r| r.restart)
    }

    /// Some(false) means that syntax establishes no output at this record.
    /// Unknown formats still have navigable container timestamps. A display
    /// with a missing picture remains an occurrence at its own time.
    pub fn has_display(&self, record: FrameId) -> Option<bool> {
        self.records.get(record.0 as usize)?.has_display
    }

    pub fn displays_for_record(&self, record: FrameId) -> impl Iterator<Item = &DisplayEvent> {
        self.actions_for_record(record)
            .filter_map(|a| self.display(a.display?))
    }

    pub(crate) fn no_display(&mut self, record: FrameId) {
        // Multiple pictures can belong to one record. Any display wins.
        self.records[record.0 as usize]
            .has_display
            .get_or_insert(false);
    }

    pub fn action_for_unit(&self, unit: SubUnitId) -> Option<&DecodeAction> {
        self.action((*self.owners.get(unit.0 as usize)?)?)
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

    pub(crate) fn begin(&mut self, record: FrameId, restart: Restart) {
        debug_assert_eq!(record.0 as usize, self.records.len());
        self.records.push(RecordLinks {
            sample: None,
            actions: self.actions.len()..self.actions.len(),
            restart,
            has_display: None,
        });
    }

    pub(crate) fn set_restart(&mut self, id: FrameId, value: Restart) {
        let current = &mut self.records[id.0 as usize].restart;
        if *current == Restart::Damaged {
            return;
        }
        if value == Restart::Damaged {
            self.rejected.push(id);
        }
        *current = value;
    }

    pub(crate) fn add_sample(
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

    pub(crate) fn configure(
        &mut self,
        build: impl FnOnce(ConfigurationId) -> Configuration,
    ) -> ConfigurationId {
        let id = ConfigurationId(self.configurations.len() as u32);
        self.configurations.push(build(id));
        id
    }

    pub(crate) fn push(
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

    pub(crate) fn extend(&mut self, action: DecodeActionId, unit: SubUnitId) {
        self.link(unit, action);
        self.actions[action.0 as usize].units.push(unit);
    }

    pub(crate) fn reconstruct(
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

    pub(crate) fn complete(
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

    pub(crate) fn present(
        &mut self,
        trigger: DecodeActionId,
        target: Result<PictureId, MissingDependency>,
    ) {
        let id = DisplayEventId(self.displays.len() as u32);
        debug_assert!(self.actions[trigger.0 as usize].display.is_none());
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
        &self.index.presentation
    }

    pub fn display_time(&self, id: DisplayEventId) -> Option<FrameTime> {
        let event = self.presentation().display(id)?;
        self.frame_time(self.presentation().action(event.trigger)?.record)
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
            .map(|unit| SourceSpan {
                source: self.source_id,
                range: unit.byte_range.clone(),
            })
    }

    pub fn sample_spans(&self, id: SampleId) -> impl Iterator<Item = SourceSpan> + '_ {
        self.presentation()
            .sample(id)
            .into_iter()
            .filter_map(|s| self.frame(s.record))
            .map(|frame| SourceSpan {
                source: self.source_id,
                range: frame.payload_range.clone(),
            })
    }
}

#[cfg(test)]
mod tests {
    use ivf_formats::{IvfFrame, IvfHeader};
    use tokio_util::bytes::Bytes;
    use wire_codec::{SyntaxValue, WireEncode};

    use super::*;
    use crate::{
        ByteSource, EntityAnchor, InputFormat, SessionBuilder, SessionOrigin, ingest,
        inspect_lineage_node,
    };

    fn ivf(fourcc: [u8; 4], records: &[&[u8]]) -> AnalysisSession {
        ivf_with_times(fourcc, records, |index| index as u64)
    }

    fn ivf_with_times(
        fourcc: [u8; 4],
        records: &[&[u8]],
        ticks: impl Fn(usize) -> u64,
    ) -> AnalysisSession {
        let header = IvfHeader {
            version: 0,
            fourcc,
            width: 256,
            height: 144,
            timebase_denominator: 24_000,
            timebase_numerator: 1_001,
            frame_count: records.len() as u32,
            reserved: 0,
            extension: Bytes::new(),
        };
        let mut raw = header.encode_to_bytes().unwrap().to_vec();
        for (t, &payload) in records.iter().enumerate() {
            raw.extend_from_slice(
                &IvfFrame {
                    timestamp: ticks(t),
                    payload: Bytes::copy_from_slice(payload),
                }
                .encode_to_bytes()
                .unwrap(),
            );
        }
        AnalysisSession::from_bytes("identities.ivf", raw.into(), None).unwrap()
    }

    #[test]
    fn unknown_ivf_samples_keep_the_clock_and_bytes_without_inventing_dependencies() {
        let session = ivf(*b"ZZZZ", &[&[1, 2], &[3, 4, 5]]);
        let graph = session.presentation();
        assert_eq!(session.ivf_header().unwrap().fourcc, *b"ZZZZ");
        assert_eq!(graph.samples().len(), 2);
        assert!(graph.pictures().is_empty() && graph.displays().is_empty());
        assert!(graph.actions().is_empty());
        assert!(
            session
                .diagnostics
                .iter()
                .all(|d| d.code != "MISSING_DECODER_CONFIG")
        );
        let sample = &graph.samples()[1];
        assert_eq!(graph.restart(sample.record), Restart::Unknown);
        assert_eq!(
            session.frame(sample.record).unwrap().kind,
            crate::FrameKind::Unit
        );
        assert_eq!(session.ivf_record(sample.record).unwrap().timestamp, 1);
        assert_eq!(
            session.sample_spans(sample.id).next().unwrap().range,
            58..61
        );
    }

    #[test]
    fn producer_assigns_distinct_trigger_picture_and_display_ids() {
        let mut graph = PresentationIndex::default();
        let track = TrackId(3);
        graph.begin(FrameId(0), Restart::Dependent);
        graph.add_sample(FrameId(0), track, Some(2), Some(1), None);
        let hidden = graph.reconstruct(FrameId(0), track, None, SubUnitId(0), None, false);
        let frozen = graph.clone();
        graph.extend(hidden.producer, SubUnitId(1));
        for n in 1..=2 {
            graph.begin(FrameId(n), Restart::Dependent);
            graph.add_sample(FrameId(n), track, Some(2), Some(1), None);
            let show = graph.push(
                FrameId(n),
                track,
                None,
                ActionKind::ShowExisting { slot: 7 },
                vec![SubUnitId(n + 1)],
            );
            graph.present(show, Ok(hidden.id));
        }
        assert_eq!(graph.samples().len(), 3);
        assert_eq!(graph.actions().len(), 3);
        assert_eq!(graph.pictures().len(), 1);
        assert_eq!(graph.displays().len(), 2);
        assert_ne!(graph.displays()[0].trigger, graph.displays()[1].trigger);
        assert_eq!(graph.displays()[0].target, graph.displays()[1].target);
        assert_eq!(
            graph.action_for_unit(SubUnitId(1)).unwrap().id,
            hidden.producer
        );
        assert!(frozen.displays().is_empty());
        assert_eq!(frozen.actions()[0].units, [SubUnitId(0)]);
    }

    // Short independent header vectors from SVT-AV1. OBU framing is
    // complete but the reconstruction payload is deliberately omitted.
    const SEQUENCE: &[u8] = &[0x0a, 11, 2, 0, 0, 5, 0x5d, 0xff, 0xe3, 0xc6, 0xaf, 0x98, 4];
    const SHOW_SEVEN: &[u8] = &[0x12, 0, 0x1a, 1, 0xf8];

    #[test]
    fn presentation_navigation_skips_hidden_pictures_but_keeps_their_sample_clocks() {
        let vp9 = ivf(
            *b"VP90",
            &[&[0x84, 0, 0x80], &[0x8a], &[0x84, 0, 0x80], &[0x8a]],
        );
        // The VP8 interframe tags differ only in show_frame (bit 4).
        let hidden = [0x21, 0, 0, 0];
        let shown = [0x31, 0, 0, 0];
        let vp8 = ivf(*b"VP80", &[&hidden, &shown, &hidden, &shown]);
        for session in [vp8, vp9] {
            let track = session.tracks[0].id;
            let graph = session.presentation();
            assert_eq!(graph.samples().len(), 4);
            assert_eq!(graph.displays().len(), 2);
            assert_eq!(graph.has_display(FrameId(0)), Some(false));
            assert_eq!(graph.has_display(FrameId(1)), Some(true));
            assert_eq!(session.frame_time(FrameId(2)).unwrap().ticks, 2);
            assert_eq!(
                session.display_time(graph.displays()[1].id).unwrap().ticks,
                3
            );
            assert_eq!(session.presentation_at_or_before(track, 0), None);
            assert_eq!(session.nearest_presentation(track, 0), Some(FrameId(1)));
            assert_eq!(
                session.step_presentation(FrameId(1), 1, |_| true),
                Some(FrameId(3))
            );
            assert_eq!(
                session.step_presentation(FrameId(3), -1, |_| true),
                Some(FrameId(1))
            );
        }
    }

    #[test]
    fn ivf_clocks_do_not_invent_dts_or_count_hidden_pictures_as_presentations() {
        let key = [0x30, 0, 0, 0x9d, 1, 0x2a, 0x00, 1, 0x90, 0, 0];
        let hidden = [0x21, 0, 0, 0];
        let shown = [0x31, 0, 0, 0];
        let keys = ivf(*b"VP80", &[&key, &key]);
        let stats = keys.track_gop_stats(TrackId(0)).unwrap();
        assert_eq!((stats.keyframe_count, stats.interval_count), (2, 0));
        assert_eq!((stats.min_interval_ms, stats.max_interval_ms), (None, None));

        // A hidden sample still has raw ticks. Its distant timestamp cannot
        // create a presentation gap or a rollback on a clock IVF never sent.
        let session = ivf_with_times(*b"VP80", &[&key, &hidden, &shown, &shown], |i| {
            [0, 1_000, 1, 24][i]
        });
        assert_eq!(session.frame_time(FrameId(1)).unwrap().ticks, 1_000);
        assert_eq!(session.presentation().has_display(FrameId(1)), Some(false));
        assert!(session.diagnostics.iter().all(|d| d.code != "DTS_ROLLBACK"));
        let gaps = session
            .diagnostics
            .iter()
            .filter(|d| d.code == "PTS_DISCONTINUITY")
            .map(|d| d.frame_id)
            .collect::<Vec<_>>();
        assert_eq!(gaps, [Some(FrameId(3))]);
    }

    #[test]
    fn non_picture_av1_samples_do_not_create_a_delta_or_a_presentation() {
        let session = ivf(
            *b"AV01",
            &[SEQUENCE, &[0x12, 0], &[0x32, 4, 0x14, 0, 0xa1, 0xe0]],
        );
        let graph = session.presentation();
        assert_eq!(graph.samples().len(), 3);
        assert_eq!(graph.pictures().len(), 1);
        assert_eq!(graph.displays().len(), 1);
        assert_eq!(graph.configurations().len(), 1);
        assert_eq!(session.frames[0].kind, crate::FrameKind::Unit);
        assert_eq!(session.frames[1].kind, crate::FrameKind::Unit);
        assert!(session.diagnostics.is_empty(), "{:?}", session.diagnostics);
        assert_eq!(
            session.nearest_presentation(TrackId(0), 0),
            Some(FrameId(2))
        );
    }

    #[test]
    fn av1_instruction_owns_the_clock_and_an_earlier_hidden_picture_owns_the_image() {
        let key = [SEQUENCE, &[0x32, 4, 0x14, 0, 0xa1, 0xe0]].concat();
        let group = [
            0x12, 0, 0x32, 4, 0x28, 0x20, 0, 0x40, 0x32, 4, 0x28, 0x10, 2, 0, 0x32, 4, 0x28, 8,
            0x84, 0, 0x32, 4, 0x28, 4, 0x88, 0, 0x32, 4, 0x28, 2, 0x90, 0, 0x32, 4, 0x30, 3, 0, 0,
        ];
        let session = ivf(*b"AV01", &[&key, &group, SHOW_SEVEN, SHOW_SEVEN]);
        let index = session.presentation();
        assert_eq!(
            (
                index.samples().len(),
                index.pictures().len(),
                index.displays().len()
            ),
            (4, 7, 4)
        );
        assert_eq!(index.configurations().len(), 1);
        assert_eq!(index.restart(FrameId(0)), Restart::Candidate);
        let group_actions = index.actions_for_record(FrameId(1)).collect::<Vec<_>>();
        assert_eq!(group_actions.len(), 6);
        assert!(group_actions[..5].iter().all(|a| a.display.is_none()));
        let e = index.displays()[2];
        let trigger = index.action(e.trigger).unwrap();
        assert_eq!(trigger.record, FrameId(2));
        assert_eq!(trigger.kind, ActionKind::ShowExisting { slot: 7 });
        let target = index.picture(e.target.unwrap()).unwrap();
        assert_eq!(target.producer, group_actions[4].id);
        assert_ne!(index.displays()[1].target, e.target);
        assert_eq!(index.displays()[3].target, e.target);
        assert_eq!(session.display_time(e.id).unwrap().ticks, 2);
        let origin = |a| session.action_spans(a).next().unwrap().range;
        assert_eq!(
            session.source.slice(origin(e.trigger)).unwrap(),
            &SHOW_SEVEN[2..]
        );
        assert_eq!(
            session.source.slice(origin(target.producer)).unwrap(),
            &[0x32, 4, 0x28, 2, 0x90, 0]
        );
        let stack = session.resolve_lineage(EntityAnchor::Frame(FrameId(2)));
        let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        let slot = view
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "frame_to_show_map_idx")
            .unwrap();
        assert_eq!(slot.value, SyntaxValue::UInt(7));
        assert_eq!(slot.span.byte_range(), 16..17);
        assert!(
            session
                .clean_keyframes(TrackId(0))
                .iter()
                .copied()
                .eq([FrameId(0)])
        );
    }

    #[test]
    fn vp9_index_is_navigable_and_damage_invalidates_only_future_references() {
        // The hidden inter frame refreshes slot 2. Two instructions present it.
        let group = [0x84, 0, 0x80, 0x8a, 0xc1, 3, 1, 0xc1];
        let bad = [0x8a, 0, 0xc1, 1, 1, 0xc1];
        let session = ivf(*b"VP90", &[&group, &[0x8a], &bad, &[0x8a]]);
        let g = session.presentation();
        assert_eq!(g.pictures().len(), 1);
        assert_eq!(g.displays().len(), 3);
        assert_eq!(g.displays()[0].target, Ok(PictureId(0)));
        assert_eq!(g.displays()[1].target, Ok(PictureId(0)));
        assert_eq!(g.displays()[2].target, Err(MissingDependency::EmptySlot(2)));
        assert_eq!(g.restart(FrameId(2)), Restart::Damaged);
        for frame in [FrameId(0), FrameId(2)] {
            let f = session.frame(frame).unwrap();
            assert_eq!(f.sub_units.len(), 3);
            let index = session.sub_unit(f.sub_units[2]).unwrap();
            assert_eq!(
                index.byte_range,
                f.payload_range.end - 4..f.payload_range.end
            );
            assert_eq!(
                session.sub_unit(f.sub_units[1]).unwrap().byte_range.end,
                index.byte_range.start
            );
            let stack = session.resolve_lineage(EntityAnchor::SubUnit(index.id));
            let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
            assert!(view.tree.nodes.iter().any(|n| n.name() == "frame_size"));
        }
    }

    #[test]
    fn raw_obus_extend_the_same_action_without_synthesizing_samples_or_clocks() {
        let raw = [
            SEQUENCE,
            &[0x1a, 4, 0x14, 0, 0xa1, 0xe0],
            &[0x22, 1, 0x91],
            &[0x22, 1, 0x92],
            &[0x12, 0],
            &[0x2a, 1, 0x80],
        ]
        .concat();
        let source = ByteSource::from_bytes("raw.obu", raw.into());
        let mut builder = SessionBuilder::new(InputFormat::Av1Obu, SessionOrigin::Recording);
        let mut draft = ingest::av1::ingest_av1_obu(&source).unwrap();
        let mut frames = draft.frames.split_off(3);
        let before = builder.snapshot(source.clone(), &mut draft);
        for f in frames.drain(..) {
            draft.frames.push(f);
        }
        let after = builder.snapshot_appended(source, &mut draft);
        assert!(!after.extends_revision(before.revision));
        assert!(after.presentation().samples().is_empty());
        assert_eq!(after.presentation().displays().len(), 1);
        let event = after.presentation().displays()[0];
        assert!(after.display_time(event.id).is_none());
        let spans = after
            .action_spans(event.trigger)
            .map(|s| s.range)
            .collect::<Vec<_>>();
        assert_eq!(spans, [13..19, 19..22, 22..25]);
        assert_eq!(before.action_spans(event.trigger).count(), 2);
        assert_eq!(
            after.presentation().actions_for_record(FrameId(4)).count(),
            0
        );
        assert_eq!(
            after.presentation().actions_for_record(FrameId(5)).count(),
            0
        );
    }

    #[test]
    fn missing_or_invalid_headers_are_not_restart_points_or_valid_export_records() {
        let short = [SEQUENCE, &[0x32, 1, 0x10]].concat();
        let key = [0x32, 4, 0x14, 0, 0xa1, 0xe0];
        let session = ivf(*b"AV01", &[&short, &key, &[0x1a, 1, 0xf0], SHOW_SEVEN]);
        assert_eq!(session.presentation().restart(FrameId(0)), Restart::Damaged);
        assert!(session.frames[0].is_corrupted);
        assert!(session.frames[2].is_corrupted);
        assert!(session.frames[3].is_error_propagated);
        assert_eq!(
            session
                .clean_keyframes(TrackId(0))
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [FrameId(1)]
        );
        let issue = session
            .diagnostics
            .iter()
            .find(|d| d.code == "CORRUPTED_FRAME" && d.frame_id == Some(FrameId(0)))
            .unwrap();
        assert!(issue.detail.contains("header"));
        let range = crate::ExportRange {
            start_frame: 0,
            end_frame: 3,
            snap_to_gop_idr: false,
        };
        assert_eq!(session.export_plan(range).unwrap().damaged_records, 3);
        let graph = session.presentation();
        assert_eq!(graph.displays().len(), 2);
        assert_eq!(
            graph.displays()[1].target,
            Err(MissingDependency::EmptySlot(7))
        );
    }

    #[test]
    fn frame_header_waits_for_a_tile_group_before_exposing_a_picture() {
        let raw = [SEQUENCE, &[0x1a, 4, 0x14, 0, 0xa1, 0xe0], &[0x22, 1, 0x91]].concat();
        let source = ByteSource::from_bytes("raw.obu", raw.into());
        let mut builder = SessionBuilder::new(InputFormat::Av1Obu, SessionOrigin::Recording);
        let mut draft = ingest::av1::ingest_av1_obu(&source).unwrap();
        let end = draft.frames.split_off(2);
        let waiting = builder.snapshot(source.clone(), &mut draft);
        assert!(waiting.presentation().pictures().is_empty());
        assert!(waiting.presentation().displays().is_empty());
        assert!(waiting.clean_keyframes(TrackId(0)).is_empty());
        let header = waiting
            .presentation()
            .actions_for_record(FrameId(1))
            .next()
            .unwrap();
        assert_eq!(waiting.action_spans(header.id).count(), 1);
        for f in end {
            draft.frames.push(f);
        }
        let ready = builder.snapshot_appended(source, &mut draft);
        assert!(!ready.extends_revision(waiting.revision));
        assert_eq!(ready.presentation().pictures()[0].producer, header.id);
        assert_eq!(ready.presentation().displays()[0].trigger, header.id);
        assert_eq!(ready.clean_keyframes(TrackId(0)).first(), Some(&FrameId(1)));
        assert_eq!(ready.action_spans(header.id).count(), 2);
        assert!(waiting.presentation().pictures().is_empty());
        assert!(waiting.clean_keyframes(TrackId(0)).is_empty());
        let missing = ivf(
            *b"AV01",
            &[&[SEQUENCE, &[0x1a, 4, 0x14, 0, 0xa1, 0xe0]].concat()],
        );
        assert_eq!(missing.presentation().restart(FrameId(0)), Restart::Damaged);
        assert!(missing.presentation().pictures().is_empty());
    }

    #[test]
    fn an_unfinished_header_is_only_rejected_when_a_boundary_is_known() {
        // End the prefix on a complete export block so its cached damage
        // count and the visible frame have to agree after publication.
        let mut raw = [0x12, 0].repeat(126);
        raw.extend_from_slice(SEQUENCE);
        raw.extend_from_slice(&[0x1a, 4, 0x14, 0, 0xa1, 0xe0]);
        for delimiter in [false, true] {
            let mut bytes = raw.clone();
            if delimiter {
                bytes.extend_from_slice(&[0x12, 0]);
            }
            let source = ByteSource::from_bytes("raw.obu", bytes.into());
            let mut builder = SessionBuilder::new(InputFormat::Av1Obu, SessionOrigin::Recording);
            let mut draft = ingest::av1::ingest_av1_obu(&source).unwrap();
            let end = draft.frames.split_off(128);
            let waiting = builder.snapshot(source.clone(), &mut draft);
            let header = FrameId(127);
            let range = crate::ExportRange {
                start_frame: 0,
                end_frame: 127,
                snap_to_gop_idr: false,
            };
            assert_eq!(waiting.presentation().restart(header), Restart::Unknown);
            assert!(waiting.diagnostics.is_empty());
            assert_eq!(waiting.export_plan(range).unwrap().damaged_records, 0);
            let done = if delimiter {
                for f in end {
                    draft.frames.push(f);
                }
                builder.snapshot_appended(source.clone(), &mut draft)
            } else {
                builder
                    .finish_diagnostics_if_changed(source.clone(), &mut draft)
                    .unwrap()
            };
            assert!(!done.extends_revision(waiting.revision));
            assert_eq!(done.presentation().restart(header), Restart::Damaged);
            assert!(done.frame(header).unwrap().is_corrupted);
            assert!(done.clean_keyframes(TrackId(0)).is_empty());
            assert!(done.presentation().pictures().is_empty());
            assert!(
                done.diagnostics
                    .iter()
                    .any(|d| d.code == "CORRUPTED_FRAME" && d.frame_id == Some(header))
            );
            let plan = done.export_plan(range).unwrap();
            assert_eq!(plan.damaged_records, 1);
            assert_eq!(plan.first_damaged, Some(header));
            assert!(!waiting.frame(header).unwrap().is_corrupted);
            assert_eq!(waiting.export_plan(range).unwrap().damaged_records, 0);
            assert!(
                builder
                    .finish_diagnostics_if_changed(source, &mut draft)
                    .is_none()
            );
        }
    }

    #[test]
    fn an_incomplete_hidden_frame_does_not_extend_the_presentation_timeline() {
        let key = [SEQUENCE, &[0x32, 4, 0x14, 0, 0xa1, 0xe0]].concat();
        let hidden = [0x1a, 4, 0x28, 0x20, 0, 0x40];
        let s = ivf_with_times(*b"AV01", &[&key, &hidden, &key], |i| [0, 1_000, 1][i]);
        assert_eq!(s.presentation().restart(FrameId(1)), Restart::Damaged);
        assert_eq!(s.presentation().has_display(FrameId(1)), Some(false));
        assert_eq!(s.frame_time(FrameId(1)).unwrap().ticks, 1_000);
        assert_eq!(s.summary.duration_ms, 41);
        assert!(
            s.diagnostics
                .iter()
                .any(|d| d.code == "CORRUPTED_FRAME" && d.frame_id == Some(FrameId(1)))
        );
        assert!(
            s.diagnostics
                .iter()
                .all(|d| !matches!(d.code.as_str(), "PTS_DISCONTINUITY" | "DTS_ROLLBACK"))
        );
    }

    #[test]
    fn a_missing_sequence_or_reference_never_creates_a_picture() {
        let session = ivf(*b"AV01", &[&[0x32, 1, 0x10], SEQUENCE, SHOW_SEVEN]);
        let g = session.presentation();
        assert!(g.pictures().is_empty());
        assert_eq!(g.restart(FrameId(0)), Restart::MissingConfiguration);
        assert!(session.clean_keyframes(TrackId(0)).is_empty());
        assert_eq!(g.displays().len(), 1);
        assert_eq!(g.displays()[0].target, Err(MissingDependency::EmptySlot(7)));
    }
}
