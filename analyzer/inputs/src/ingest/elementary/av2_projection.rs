//! A projection changes presentation and decoding, never the physical OBU
//! table. Wire inspection must still parse a skipped picture in the original
//! reference context, even if a selected frame reuses the same slot.
use super::{
    AssemblyIndex, Av2ObuHeader, Av2ObuType, Av2OperatingPointAssembler, Av2ReferenceSnapshot,
    Av2TemporalAssembler, Av2TemporalUnit, FrameSyntax, Range, SnapshotVec, SubUnit, SubUnitId,
    av2_kind,
};
use crate::{AnalyzerError, AnalyzerResult, FrameId};
use codec_av2::assembly::{Av2DecodeStep, Av2OperatingPointSelection};
use yams_diagnostics::ResultExt;

/// Original OPS carrier and first physical OBU needed to replay the choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2PointBinding {
    pub source: SubUnitId,
    pub replay_start: SubUnitId,
}

#[derive(Clone, Debug)]
pub(super) struct Av2PointView {
    pub(super) point: crate::Av2OperatingPoint,
    originals: SnapshotVec<OriginalFrame>,
    bindings: imbl::HashMap<SubUnitId, Av2PointBinding>,
}

#[derive(Debug, Clone)]
struct OriginalFrame {
    coded: Range<usize>,
    header: Av2ObuHeader,
    sequence: SubUnitId,
    multi_frame: Option<SubUnitId>,
    first: bool,
    retained: bool,
    snapshot: Av2ReferenceSnapshot,
}

pub(crate) struct Av2WireContext<'a> {
    pub coded: Range<usize>,
    pub header: Av2ObuHeader,
    pub sequence: SubUnitId,
    pub multi_frame: Option<SubUnitId>,
    pub first: bool,
    pub snapshot: &'a Av2ReferenceSnapshot,
}

impl AssemblyIndex {
    pub fn requested_av2_operating_point(&self) -> Option<crate::Av2OperatingPoint> {
        self.av2_point.as_ref().map(|view| view.point)
    }

    /// The delimiter is the start of a physical temporal unit in the index.
    pub fn av2_point_binding(&self, delimiter: SubUnitId) -> Option<Av2PointBinding> {
        self.av2_point.as_ref()?.bindings.get(&delimiter).copied()
    }

    /// Each MP4 sample owns exactly one TU. A committed operating point with
    /// no retained instructions still has a physical sample and original OBUs.
    /// Other inputs can split one TU or combine several in a record.
    pub fn excluded_av2_sample(
        &self,
        format: analyzer_core::InputFormat,
        frame: &analyzer_core::MediaFrame,
    ) -> bool {
        self.av2_point.is_some()
            && format == crate::formats::MP4
            && frame
                .sub_units
                .first()
                .and_then(|&id| self.av2_point_binding(id))
                .is_some()
            && self.for_record(frame.id).next().is_none()
    }

    /// A missing action alone cannot prove exclusion. Match the exact
    /// original frame start, including show-existing instructions.
    pub(in crate::ingest) fn av2_point_excludes(&self, first: SubUnitId) -> bool {
        let position = first.0 as usize;
        self.av2_point
            .as_deref()
            .and_then(|view| view.original(position))
            .is_some_and(|f| f.coded.start == position && !f.retained)
    }

    pub(crate) fn av2_wire_context(&self, position: usize) -> Option<Av2WireContext<'_>> {
        if let Some(view) = self.av2_point.as_deref() {
            let frame = view.original(position)?;
            return Some(Av2WireContext {
                coded: frame.coded.clone(),
                header: frame.header,
                sequence: frame.sequence,
                multi_frame: frame.multi_frame,
                first: frame.first,
                snapshot: &frame.snapshot,
            });
        }
        let at = self.frames.partition_point(|f| f.coded.end <= position);
        let frame = self
            .frames
            .get(at)
            .filter(|f| f.coded.contains(&position))?;
        let FrameSyntax::Av2 {
            header,
            sequence,
            multi_frame,
            ..
        } = frame.syntax
        else {
            return None;
        };
        let first = at == 0
            || self.frames[at - 1].group != frame.group
            || !matches!(self.frames[at-1].syntax,FrameSyntax::Av2 {header: previous,..}
                 if previous.xlayer_id() == header.xlayer_id());
        Some(Av2WireContext {
            coded: frame.coded.clone(),
            header,
            sequence,
            multi_frame,
            first,
            snapshot: self.av2_snapshot(SubUnitId(frame.coded.start as u32))?,
        })
    }
}

impl Av2PointView {
    pub(super) fn new(point: crate::Av2OperatingPoint) -> Self {
        Self {
            point,
            originals: SnapshotVec::default(),
            bindings: imbl::HashMap::new(),
        }
    }

    fn original(&self, position: usize) -> Option<&OriginalFrame> {
        let at = self.originals.partition_point(|f| f.coded.end <= position);
        self.originals
            .get(at)
            .filter(|f| f.coded.contains(&position))
    }

    fn record(
        &mut self,
        units: &SnapshotVec<SubUnit>,
        cursor: &mut Av2PointCursor,
        assembler: &Av2TemporalAssembler,
        origin: impl Fn(usize) -> Option<SubUnitId>,
        original: &Av2TemporalUnit,
        selection: &mut Av2OperatingPointSelection,
    ) -> Option<SubUnitId> {
        let offset = original.obus().first()?.offset;
        let first = origin(offset)?;
        let start = first.0 as usize;
        let set = selection.source.set;
        let source = origin(set.offset)?;
        if units.get(source.0 as usize)?.kind != av2_kind(Av2ObuType::OperatingPointSet)
            || selection.original_snapshots.len() != original.frames().len()
        {
            return None;
        }
        // AV2-ISOBMFF §3.3.5. A cold decoder can reinstall this exact
        // sample description, never an earlier in-band parameter or
        // another track's declaration. File offsets cannot establish
        // the order of a moov after mdat, so compare physical unit IDs.
        let external = |id: SubUnitId| {
            cursor.declaration.is_some_and(|declaration| {
                units
                    .get(id.0 as usize)
                    .is_some_and(|u| u.frame_id == declaration)
            })
        };
        if original.decode_step() == Av2DecodeStep::Restart
            && (source >= first || set.external && external(source))
            && selection
                .unit
                .as_ref()
                .is_some_and(|tu| tu.decode_step() == Av2DecodeStep::Restart)
            && assembler
                .parameter_offsets()
                .chain(cursor.selector.parameter_offsets())
                .all(|p| origin(p).is_some_and(|id| id >= first || external(id)))
        {
            cursor.restart = Some(first);
        }
        let replay_start = *cursor.restart.get_or_insert(first);
        self.bindings.insert(
            first,
            Av2PointBinding {
                source,
                replay_start,
            },
        );
        let mut previous = None;
        let mut retained = selection.frame_indices.iter().copied().peekable();
        for (index, (frame, snapshot)) in original
            .frames()
            .iter()
            .zip(selection.original_snapshots.drain(..))
            .enumerate()
        {
            let range = frame.obu_range();
            let config = frame.config();
            let header = frame.header();
            self.originals.push(OriginalFrame {
                coded: start.checked_add(range.start)?..start.checked_add(range.end)?,
                header,
                sequence: origin(config.sequence_offset())?,
                multi_frame: match config.multi_frame_offset() {
                    Some(p) => Some(origin(p)?),
                    None => None,
                },
                first: previous != Some(header.xlayer_id()),
                retained: retained.next_if_eq(&index).is_some(),
                snapshot,
            });
            previous = Some(header.xlayer_id());
        }
        retained.next().is_none().then_some(first)
    }
}

/// Keep the replay anchor with one physical stream. A second track or
/// sample description can use the same OPS numbers with different meanings.
pub(in crate::ingest) struct Av2PointCursor {
    pub(in crate::ingest) selector: Av2OperatingPointAssembler,
    declaration: Option<FrameId>,
    restart: Option<SubUnitId>,
}

impl Av2PointCursor {
    pub(in crate::ingest) fn new(
        selector: Av2OperatingPointAssembler,
        declaration: Option<FrameId>,
    ) -> Box<Self> {
        Box::new(Self {
            selector,
            declaration,
            restart: None,
        })
    }

    pub(in crate::ingest) fn select(
        &mut self,
        index: &mut AssemblyIndex,
        units: &SnapshotVec<SubUnit>,
        assembler: &Av2TemporalAssembler,
        tu: &Av2TemporalUnit,
        origin: impl Fn(usize) -> Option<SubUnitId>,
    ) -> AnalyzerResult<(SubUnitId, Av2OperatingPointSelection)> {
        let mut selection = self
            .selector
            .select(assembler, tu)
            .diagnose(AnalyzerError::InvalidRecord)?;
        let first = index
            .av2_point
            .as_deref_mut()
            .and_then(|view| view.record(units, self, assembler, origin, tu, &mut selection))
            .ok_or_else(|| {
                AnalyzerError::InvalidRange(format!(
                    "Invalid AV2 operating point source at byte {}",
                    tu.obus()[0].offset
                ))
            })?;
        Ok((first, selection))
    }
}

/// Relate the selected syntax to original physical ranges without rebasing
/// the session's unit identifiers or assigning excluded bytes to a frame.
pub(in crate::ingest) struct Av2Group<'a> {
    pub(in crate::ingest) full: &'a Av2TemporalUnit,
    pub(in crate::ingest) selected: Option<&'a Av2OperatingPointSelection>,
}

impl<'a> From<&'a Av2TemporalUnit> for Av2Group<'a> {
    fn from(full: &'a Av2TemporalUnit) -> Self {
        Self {
            full,
            selected: None,
        }
    }
}

impl<'a> Av2Group<'a> {
    pub(in crate::ingest) fn unit(&self) -> Option<&'a Av2TemporalUnit> {
        match self.selected {
            Some(sel) => sel.unit.as_ref(),
            None => Some(self.full),
        }
    }

    pub(super) fn coded(&self, index: usize) -> Option<Range<usize>> {
        let source = match self.selected {
            Some(sel) => *sel.frame_indices.get(index)?,
            None => index,
        };
        Some(self.full.frames().get(source)?.obu_range())
    }
}
