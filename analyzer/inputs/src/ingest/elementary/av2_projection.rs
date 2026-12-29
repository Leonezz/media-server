//! A projection changes presentation and decoding, never the physical OBU
//! table. Wire inspection must still parse a skipped picture in the original
//! reference context, even if a selected frame reuses the same slot.
use super::{
    AssemblyIndex, Av2ObuHeader, Av2ObuType, Av2ReferenceSnapshot, Av2TemporalUnit, FrameSyntax,
    Range, SnapshotVec, SubUnit, SubUnitId, av2_kind, unit_at,
};
use codec_av2::assembly::{Av2DecodeStep, Av2OperatingPointSelection};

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
    restart: Option<SubUnitId>,
}

#[derive(Debug, Clone)]
struct OriginalFrame {
    coded: Range<usize>,
    header: Av2ObuHeader,
    sequence: SubUnitId,
    multi_frame: Option<SubUnitId>,
    first: bool,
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

    pub(crate) fn av2_wire_context(&self, position: usize) -> Option<Av2WireContext<'_>> {
        if let Some(view) = self.av2_point.as_deref() {
            let at = view.originals.partition_point(|f| f.coded.end <= position);
            let frame = view
                .originals
                .get(at)
                .filter(|f| f.coded.contains(&position))?;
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
            restart: None,
        }
    }

    pub(super) fn record(
        &mut self,
        units: &SnapshotVec<SubUnit>,
        mut parameters: impl Iterator<Item = usize>,
        original: &Av2TemporalUnit,
        selection: &mut Av2OperatingPointSelection,
    ) -> Option<SubUnitId> {
        let offset = original.obus().first()?.offset;
        let first = unit_at(units, offset)?;
        let start = first.0 as usize;
        let set = selection.source.set;
        let source = unit_at(units, set.offset)?;
        if set.external
            || units[source.0 as usize].kind != av2_kind(Av2ObuType::OperatingPointSet)
            || selection.original_snapshots.len() != original.frames().len()
        {
            return None;
        }
        // Even a closed key can inherit an OPS or other parameter. Both
        // the original and extracted streams must be restartable here.
        if original.decode_step() == Av2DecodeStep::Restart
            && set.offset >= offset
            && selection
                .unit
                .as_ref()
                .is_some_and(|tu| tu.decode_step() == Av2DecodeStep::Restart)
            && parameters.all(|p| p >= offset)
        {
            self.restart = Some(first);
        }
        let replay_start = *self.restart.get_or_insert(first);
        self.bindings.insert(
            first,
            Av2PointBinding {
                source,
                replay_start,
            },
        );
        let mut previous = None;
        for (frame, snapshot) in original
            .frames()
            .iter()
            .zip(selection.original_snapshots.drain(..))
        {
            let range = frame.obu_range();
            let config = frame.config();
            let header = frame.header();
            self.originals.push(OriginalFrame {
                coded: start.checked_add(range.start)?..start.checked_add(range.end)?,
                header,
                sequence: unit_at(units, config.sequence_offset())?,
                multi_frame: match config.multi_frame_offset() {
                    Some(p) => Some(unit_at(units, p)?),
                    None => None,
                },
                first: previous != Some(header.xlayer_id()),
                snapshot,
            });
            previous = Some(header.xlayer_id());
        }
        Some(first)
    }
}

/// Relate the selected syntax to original physical ranges without rebasing
/// the session's unit identifiers or assigning excluded bytes to a frame.
pub(in crate::ingest) struct Av2Group<'a> {
    pub(super) full: &'a Av2TemporalUnit,
    pub(super) selected: Option<&'a Av2OperatingPointSelection>,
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
    pub(super) fn unit(&self) -> Option<&'a Av2TemporalUnit> {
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
