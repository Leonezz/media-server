//! A fixed local or global operating point, distinct from the original TU.
//! AV2 §§6.4.1, 6.10, 7.3.6 and Annex F.3.

use std::collections::BTreeMap;

use super::{
    Av2AssemblyError as Problem, Av2AssemblyPosition, Av2CodedFrame, Av2DecodeStep,
    Av2GlobalOperatingPoint, Av2LocalOperatingPoint, Av2OperatingPointLayerMap,
    Av2TemporalAssembler, Av2TemporalUnit,
};
use crate::{
    errors::Av2CodecResult,
    frame::{Av2FrameSources, Av2ReferenceSnapshot, Av2ReferenceSources, leading},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType as Kind, GLOBAL_XLAYER_ID},
    ops::Av2OperatingPointSource,
};

/// An explicit selection in one OPS namespace (§6.10.1). The point
/// payload itself is available from [crate::ops::Av2OperatingPoint].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Av2OperatingPoint {
    Local(Av2LocalOperatingPoint),
    Global(Av2GlobalOperatingPoint),
}

impl From<Av2LocalOperatingPoint> for Av2OperatingPoint {
    fn from(choice: Av2LocalOperatingPoint) -> Self {
        Self::Local(choice)
    }
}

impl From<Av2GlobalOperatingPoint> for Av2OperatingPoint {
    fn from(choice: Av2GlobalOperatingPoint) -> Self {
        Self::Global(choice)
    }
}

impl std::fmt::Display for Av2OperatingPoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}:{}",
            self.xlayer_id(),
            self.ops_id(),
            self.op_index()
        )
    }
}

impl Av2OperatingPoint {
    /// A global selection uses the global namespace, never physical X31.
    pub fn try_new(x: u8, id: u8, index: u8) -> Av2CodecResult<Self> {
        if x == GLOBAL_XLAYER_ID {
            Av2GlobalOperatingPoint::try_new(id, index).map(Self::Global)
        } else {
            Av2LocalOperatingPoint::try_new(x, id, index).map(Self::Local)
        }
    }

    /// The OPS namespace, not a selected stream identifier.
    pub const fn xlayer_id(self) -> u8 {
        match self {
            Self::Local(p) => p.xlayer_id(),
            Self::Global(_) => GLOBAL_XLAYER_ID,
        }
    }

    pub const fn ops_id(self) -> u8 {
        match self {
            Self::Local(p) => p.ops_id(),
            Self::Global(p) => p.ops_id(),
        }
    }

    pub const fn op_index(self) -> u8 {
        match self {
            Self::Local(p) => p.op_index(),
            Self::Global(p) => p.op_index(),
        }
    }
}

/// Physical origins of an extracted TU. Indices are zero-based in the
/// original TU passed to [Av2OperatingPointAssembler::select].
#[derive(Debug, Clone)]
pub struct Av2OperatingPointSelection {
    /// The selected declaration, independent of any inherited maps.
    pub source: Av2OperatingPointSource,
    pub layer_map: Av2OperatingPointLayerMap,
    /// Every original instruction's syntax context before reference
    /// refresh, including those not retained by the selected point.
    pub original_snapshots: Vec<Av2ReferenceSnapshot>,
    /// Retained OBUs, including a delimiter or declarations in a TU
    /// without any selected frame. No OBUs migrate between TUs.
    pub obu_indices: Vec<usize>,
    /// Original frame instruction for each reassembled frame, in order.
    pub frame_indices: Vec<usize>,
    /// Only a non-empty selection advances reconstruction and presentation.
    pub unit: Option<Av2TemporalUnit>,
}

/// Reuse the original TU's validated framing and key-layer coverage,
/// without retaining a second copy of the coded pictures.
#[derive(Debug, Clone, Copy)]
pub(super) struct Extraction<'a> {
    pub original: &'a Av2TemporalUnit,
    pub source: Av2OperatingPointSource,
}

type Picture = (Av2AssemblyPosition, usize);

/// One history for each logical decoder, even if an MSDO later
/// reassigns the physical X. Keep producer identities, not the TUs.
#[derive(Debug, Clone, Default)]
struct Stream {
    original: Av2ReferenceSources<Picture>,
    selected: Av2ReferenceSources<Picture>,
    mask: Option<u32>,
    before_leading: Option<u32>,
}

impl Stream {
    // §6.10.1 allows changes. Dropped layers cannot be added back
    // mid-CVS without proof of independent reconstruction. If a stream
    // is absent, defer this test until its first retained instruction.
    fn needs_restart(&mut self, mask: u32, leading: bool, present: bool) -> bool {
        let Some(mut previous) = self.mask.replace(mask) else {
            return false;
        };
        if leading {
            self.before_leading.get_or_insert(previous);
        } else if let Some(regular) = self.before_leading.take() {
            previous = regular;
        }
        if !present {
            self.mask = Some(previous & mask);
        }
        present && mask & !previous != 0
    }
}

/// A separate assembly history for a fixed choice. Full assembly must
/// process every input OBU, including the layers omitted here.
#[derive(Debug, Clone)]
pub struct Av2OperatingPointAssembler {
    choice: Av2OperatingPoint,
    selected: Av2TemporalAssembler,
    previous: Option<Av2AssemblyPosition>,
    streams: BTreeMap<u8, Box<Stream>>,
}

impl Av2OperatingPointAssembler {
    pub fn new(choice: impl Into<Av2OperatingPoint>) -> Self {
        Self {
            choice: choice.into(),
            selected: Av2TemporalAssembler::default(),
            previous: None,
            streams: BTreeMap::new(),
        }
    }

    pub const fn choice(&self) -> Av2OperatingPoint {
        self.choice
    }

    /// Discard both the selected history and its external declarations.
    pub fn reset(&mut self) {
        *self = Self::new(self.choice);
    }

    /// Supply the same external bank and physical offsets as full assembly.
    pub fn install_external_parameters(
        &mut self,
        first_obu_offset: usize,
        obus: &[Av2Obu],
    ) -> Av2CodecResult<()> {
        self.reset();
        self.selected
            .install_external_parameters(first_obu_offset, obus)
    }

    /// The original TU must be the one most recently committed by
    /// `full`. Pass every TU in order, including temporal layers that
    /// produce no selected pictures. A failure invalidates the history.
    pub fn select(
        &mut self,
        full: &Av2TemporalAssembler,
        unit: &Av2TemporalUnit,
    ) -> Av2CodecResult<Av2OperatingPointSelection> {
        let result = self.extract(full, unit);
        if result.is_err() {
            self.selected.discard_history();
            self.previous = None;
            self.streams.clear();
        }
        result
    }

    /// Finish a complete stream, including the selected pending timecodes.
    /// For a partial recording, drop the assembler instead.
    pub fn finish_bitstream(self) -> Av2CodecResult<()> {
        self.selected.finish_bitstream().map(|_| ())
    }

    /// Origins still in use by the selected stream, including those
    /// established by a temporal unit with no selected pictures.
    pub fn parameter_offsets(&self) -> impl Iterator<Item = usize> + '_ {
        self.selected.parameter_offsets()
    }

    fn extract(
        &mut self,
        full: &Av2TemporalAssembler,
        unit: &Av2TemporalUnit,
    ) -> Av2CodecResult<Av2OperatingPointSelection> {
        let start = unit.obus()[0].offset;
        let x = self.choice.xlayer_id();
        let id = self.choice.ops_id();
        let index = self.choice.op_index();
        if full.operating_point_scope(unit).is_none()
            || self
                .previous
                .as_ref()
                .is_some_and(|position| !unit.follows(position))
            || self.previous.is_none() && unit.decode_step() != Av2DecodeStep::Restart
        {
            return Err(Problem::OperatingPointHistory.at(start));
        }
        if unit.waiting_xlayers() != 0 {
            return Err(Problem::OperatingPointLayers.at(start));
        }
        let msdo = match self.choice {
            Av2OperatingPoint::Local(_) => {
                if unit.has_multistream_declaration() {
                    return Err(Problem::OperatingPointLayers.at(start));
                }
                if let Some(other) = unit.obus().iter().find(|r| {
                    let h = r.obu.header();
                    // §§6.16.3, 7.3.7. A targeted global prefix is not
                    // another stream. Require the same resolved scope as
                    // an externally supplied copy of this declaration.
                    h.obu_type != Kind::TemporalDelimiter
                        && h.xlayer_id() != x
                        && !(h.xlayer_id() == GLOBAL_XLAYER_ID
                            && matches!(h.obu_type, Kind::Padding | Kind::Reserved(_)))
                        && !super::metadata::external(&r.obu)
                }) {
                    return Err(Problem::OperatingPointLayers.at(other.offset));
                }
                None
            }
            Av2OperatingPoint::Global(_) => {
                let Some(msdo) = unit.frames()[0]
                    .layer_selection()
                    .and_then(|s| s.msdo())
                    .and_then(|r| r.obu().msdo())
                else {
                    return Err(Problem::OperatingPointLayers.at(start));
                };
                Some(msdo)
            }
        };
        let Some((source, layer_map)) = full.parameters.operating_points.selection(x, id, index)
        else {
            let offset = unit
                .obus()
                .iter()
                .rev()
                .find(|r| {
                    let ns = r.obu.header().xlayer_id();
                    r.obu.operating_point_set().is_some_and(|s| {
                        ns == x && (s.ops_reset_flag || s.ops_id == id)
                            || ns == GLOBAL_XLAYER_ID && s.ops_reset_flag
                    })
                })
                .map_or(start, |r| r.offset);
            return Err(Problem::MissingOperatingPoint { x, id, index }.at(offset));
        };
        let obu_indices: Vec<_> = unit
            .obus()
            .iter()
            .enumerate()
            .filter_map(|(i, r)| retain(layer_map, r.obu.header(), msdo.is_some()).then_some(i))
            .collect();
        let frame_indices: Vec<_> = unit
            .frames()
            .iter()
            .enumerate()
            .filter_map(|(i, frame)| retain(layer_map, frame.header(), msdo.is_some()).then_some(i))
            .collect();
        if unit.ends_previous_multistream() {
            // No output event could deliver the previous CMVS's pending
            // pictures and mandatory reset on an empty selection (§7.3.2).
            if frame_indices.is_empty() && self.selected.last.is_some() {
                return Err(Problem::OperatingPointHistory.at(start));
            }
            self.streams.clear();
        }
        let leading = unit.frames().iter().any(|f| leading(f.header().obu_type));
        let mut restarts = 0u32;
        let mut check = |stream: u8, physical: u8| {
            let first = frame_indices
                .iter()
                .map(|&i| &unit.frames()[i])
                .find(|f| f.stream_id() == stream);
            let state = self.streams.entry(stream).or_default();
            if state.needs_restart(layer_map.mask(physical), leading, first.is_some())
                && let Some(frame) = first
            {
                // Do not try parsing a dependent header with stale slots.
                // A reassignment can require a new key even without a new OPS.
                if frame.header().obu_type != Kind::ClosedLoopKey {
                    let offset = if !source.set.external
                        && unit.obus().iter().any(|o| {
                            o.offset == source.set.offset && o.obu.operating_point_set().is_some()
                        }) {
                        source.set.offset
                    } else {
                        unit.obus()[frame.obu_range().start].offset
                    };
                    return Err(Problem::OperatingPointHistory.at(offset));
                }
                restarts |= 1 << stream;
            }
            Ok(())
        };
        if let Some(msdo) = msdo {
            for (stream, sub) in msdo.sub_streams.iter().enumerate() {
                check(stream as u8, sub.sub_xlayer_id)?;
            }
        } else {
            check(x, x)?;
        }
        let records: Vec<_> = obu_indices
            .iter()
            .map(|&i| unit.obus()[i].clone())
            .collect();
        let bytes = records.iter().map(|r| r.obu.encoded_len()).sum();
        // The complete input has already bounded each OBU and their sum.
        // Preserve offsets across holes. No HLS migrates between TUs.
        let selected = self.selected.assemble(
            records,
            bytes,
            Some(Extraction {
                original: unit,
                source,
            }),
        )?;
        if (msdo.is_some() || layer_map.mask(x) != 0)
            && self
                .selected
                .parameters
                .operating_points
                .selection(x, id, index)
                != Some((source, layer_map))
        {
            return Err(Problem::OperatingPointHistory.at(source.set.offset));
        }
        if selected.extended_layers().any(|group| {
            restarts & (1 << group[0].stream_id()) != 0 && !group[0].starts_reconstruction()
        }) {
            return Err(Problem::OperatingPointHistory.at(source.set.offset));
        }
        let original_snapshots =
            self.check_sources(unit, &selected, &obu_indices, &frame_indices, layer_map)?;
        let selected = self.selected.commit(Ok(selected))?;
        self.previous = Some(unit.position());
        Ok(Av2OperatingPointSelection {
            source,
            layer_map: layer_map.clone(),
            original_snapshots,
            obu_indices,
            frame_indices,
            unit: (!selected.frames().is_empty()).then_some(selected),
        })
    }

    // §6.4.1: a retained frame has the same extended hint and reference
    // pictures in every operating point. Comparing slot numbers alone
    // would miss an overwritten slot in an omitted layer. The producer
    // key only holds a position and index, never the original TU.
    fn check_sources(
        &mut self,
        original: &Av2TemporalUnit,
        selected: &Av2TemporalUnit,
        obus: &[usize],
        frames: &[usize],
        map: &Av2OperatingPointLayerMap,
    ) -> Av2CodecResult<Vec<Av2ReferenceSnapshot>> {
        if selected.frames().len() != frames.len()
            || self.selected.last.is_none()
                && !frames.is_empty()
                && selected.decode_step() != Av2DecodeStep::Restart
        {
            return Err(Problem::OperatingPointHistory.at(original.obus()[0].offset));
        }
        let mut snapshots = Vec::with_capacity(original.frames().len());
        let mut at = 0;
        let mut previous = None;
        let mut previous_selected = None;
        for (i, frame) in original.frames().iter().enumerate() {
            let stream = frame.stream_id();
            let Some(state) = self.streams.get_mut(&stream) else {
                return Err(Problem::OperatingPointLayers
                    .at(original.obus()[frame.obu_range().start].offset));
            };
            let key = (original.position(), i);
            snapshots.push(state.original.snapshot_for(frame));
            let refs = state.original.observe(
                frame,
                previous.replace(stream) != Some(stream),
                key.clone(),
            );
            if frames.get(at) != Some(&i) {
                continue;
            }
            let retained = &selected.frames()[at];
            let other = state.selected.observe(
                retained,
                previous_selected.replace(stream) != Some(stream),
                key,
            );
            let resolved = match &other {
                None => retained.is_discarded(),
                Some(Av2FrameSources::ShowExisting(_)) => true,
                Some(Av2FrameSources::References(slots)) => slots.iter().all(Option::is_some),
            };
            let same_refs = refs == other
                && frame.info().reference_slots() == retained.info().reference_slots();
            if obus[retained.obu_range().start] != frame.obu_range().start
                || stream != retained.stream_id()
                || !resolved
                || !same_picture(frame, retained)
                || !same_refs
                    && (self
                        .selected
                        .parameters
                        .operating_points
                        .has_other_map(frame.header(), map)
                        || !extra_candidates(frame, retained, refs, other))
            {
                return Err(Problem::OperatingPointDependency
                    .at(original.obus()[frame.obu_range().start].offset));
            }
            at += 1;
        }
        Ok(snapshots)
    }
}

fn same_picture(original: &Av2CodedFrame, retained: &Av2CodedFrame) -> bool {
    if original.is_discarded() || retained.is_discarded() {
        return original.is_discarded() == retained.is_discarded();
    }
    let (a, b) = (original.info(), retained.info());
    !b.missing_reference_history()
        && a.display_order_hint() == b.display_order_hint()
        && a.header_bits() == b.header_bits()
        && a.primary_reference() == b.primary_reference()
        && a.prediction == b.prediction
        && a.base_q_idx() == b.base_q_idx()
        && a.delta_q_uv_ac() == b.delta_q_uv_ac()
        && a.output() == b.output()
        && original.config().same_coding_parameters(retained.config())
        && original.config().content_interpretation() == retained.config().content_interpretation()
        && original.display_size() == retained.display_size()
        && original.film_grain() == retained.film_grain()
        && original
            .quantization_matrix_levels()
            .eq(retained.quantization_matrix_levels())
        && original
            .quantization_matrix_levels()
            .all(|level| original.quantization_matrix(level) == retained.quantization_matrix(level))
}

// An omitted upper-layer refresh may leave extra ranked candidates.
// Only a sole effective map can differ from the unselected view. All
// original positions still bind the same producers. In a TIP instruction
// only the derived pair and the primary are used, so an unused candidate
// may also be inserted between the other positions.
fn extra_candidates(
    original: &Av2CodedFrame,
    retained: &Av2CodedFrame,
    a: Option<Av2FrameSources<Picture>>,
    b: Option<Av2FrameSources<Picture>>,
) -> bool {
    let (Some(Av2FrameSources::References(a)), Some(Av2FrameSources::References(b))) = (a, b)
    else {
        return false;
    };
    let info = original.info();
    if a.len() >= b.len()
        || info.parameters != retained.info().parameters
        || info
            .parameters
            .as_ref()
            .is_some_and(|p| p.ref_frame_idx.is_some())
    {
        return false;
    }
    let slots = info.reference_slots().expect("ranked references");
    let selected = retained
        .info()
        .reference_slots()
        .expect("ranked references");
    let Some(pair) = info
        .prediction
        .and_then(|p| p.tip_reference_pair)
        .filter(|_| original.header().obu_type.is_tip_frame())
    else {
        return selected.starts_with(slots) && b.starts_with(&a);
    };
    let mut remaining = selected.iter().zip(&b);
    slots
        .iter()
        .zip(&a)
        .all(|source| remaining.any(|other| source == other))
        && pair
            .into_iter()
            .chain(info.primary_reference())
            .all(|index| {
                let i = usize::from(index);
                slots.get(i) == selected.get(i) && a.get(i) == b.get(i)
            })
}

// F.3.1 Step 2 reserves [GLOBAL][0][0] for multistream structure.
// F.3.2 preserves these four base declarations in a selected X.
fn retain(map: &Av2OperatingPointLayerMap, h: Av2ObuHeader, global: bool) -> bool {
    if h.obu_type == Kind::TemporalDelimiter {
        return true;
    }
    let base = h.mlayer_id() == 0 && h.tlayer_id() == 0;
    if h.xlayer_id() == GLOBAL_XLAYER_ID {
        // Keep admitted global metadata intact even for a local point.
        // Reassembly applies each unit only to its selected targets and
        // tracks updates and cancellations across empty projections.
        return base && (global || matches!(h.obu_type, Kind::MetadataShort | Kind::MetadataGroup));
    }
    map.includes(h)
        || base
            && map.mask(h.xlayer_id()) != 0
            && matches!(
                h.obu_type,
                Kind::SequenceHeader
                    | Kind::LayerConfigurationRecord
                    | Kind::AtlasSegment
                    | Kind::OperatingPointSet
            )
}
