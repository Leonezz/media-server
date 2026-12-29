//! Select one fixed local operating point without changing the original TU.
//! AV2 §§6.4.1, 6.10, 7.3.6 and Annex F.3.

use super::{
    Av2AssemblyError as Problem, Av2AssemblyPosition, Av2CodedFrame, Av2DecodeStep,
    Av2LocalOperatingPoint, Av2TemporalAssembler, Av2TemporalUnit,
};
use crate::{
    errors::Av2CodecResult,
    frame::{Av2FrameSources, Av2ReferenceSources, leading},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType as Kind, GLOBAL_XLAYER_ID},
    ops::{Av2OperatingPointSource, Av2OpsMlayerInfo, Av2ResolvedLayerMap},
};

/// Physical origins of an extracted TU. Indices are zero-based in the
/// original TU passed to [Av2OperatingPointAssembler::select].
#[derive(Debug, Clone)]
pub struct Av2OperatingPointSelection {
    pub source: Av2OperatingPointSource,
    pub layer_map: Av2ResolvedLayerMap,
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

/// A separate assembly history for one fixed local choice. Full assembly
/// must still process every input OBU, including the layers omitted here.
#[derive(Debug, Clone)]
pub struct Av2OperatingPointAssembler {
    choice: Av2LocalOperatingPoint,
    selected: Av2TemporalAssembler,
    previous: Option<(Av2AssemblyPosition, Av2OpsMlayerInfo)>,
    before_leading: Option<Av2OpsMlayerInfo>,
    original_refs: Av2ReferenceSources<Picture>,
    selected_refs: Av2ReferenceSources<Picture>,
}

impl Av2OperatingPointAssembler {
    pub fn new(choice: Av2LocalOperatingPoint) -> Self {
        Self {
            choice,
            selected: Av2TemporalAssembler::default(),
            previous: None,
            before_leading: None,
            original_refs: Av2ReferenceSources::default(),
            selected_refs: Av2ReferenceSources::default(),
        }
    }

    pub const fn choice(&self) -> Av2LocalOperatingPoint {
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
            self.before_leading = None;
            self.original_refs.reset();
            self.selected_refs.reset();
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
                .is_some_and(|(position, _)| !unit.follows(position))
            || self.previous.is_none() && unit.decode_step() != Av2DecodeStep::Restart
        {
            return Err(Problem::OperatingPointHistory.at(start));
        }
        if unit.has_multistream_declaration() || unit.waiting_xlayers() != 0 {
            return Err(Problem::OperatingPointLayers.at(start));
        }
        if let Some(other) = unit.obus().iter().find(|r| {
            let h = r.obu.header();
            h.obu_type != Kind::TemporalDelimiter
                && h.xlayer_id() != x
                && !(h.xlayer_id() == GLOBAL_XLAYER_ID
                    && matches!(h.obu_type, Kind::Padding | Kind::Reserved(_)))
        }) {
            return Err(Problem::OperatingPointLayers.at(other.offset));
        }
        let Some(&layer_map) = full.parameters.operating_points.layer_map(x, id, index, x) else {
            let offset = unit
                .obus()
                .iter()
                .rev()
                .find(|r| {
                    r.obu
                        .operating_point_set()
                        .is_some_and(|s| s.ops_reset_flag || s.ops_id == id)
                })
                .map_or(start, |r| r.offset);
            return Err(Problem::MissingOperatingPoint { x, id, index }.at(offset));
        };
        // §6.10.1 allows declarations to change. A fixed choice cannot
        // add discarded history mid-CVS. A leading-only replacement has
        // its own lifetime (§7.3.8.1), matching the OPS context.
        let map = layer_map.info;
        if let Some(&(_, mut previous)) = self.previous.as_ref() {
            if leading(unit.frames()[0].header().obu_type) {
                self.before_leading.get_or_insert(previous);
            } else if let Some(regular) = self.before_leading.take() {
                previous = regular;
            }
            if !map.is_subset_of(&previous) && !unit.is_closed_random_access() {
                return Err(Problem::OperatingPointHistory.at(layer_map.origin.set.offset));
            }
        }
        let obu_indices: Vec<_> = unit
            .obus()
            .iter()
            .enumerate()
            .filter_map(|(i, r)| retain(&layer_map, r.obu.header()).then_some(i))
            .collect();
        let frame_indices: Vec<_> = unit
            .frames()
            .iter()
            .enumerate()
            .filter_map(|(i, frame)| retain(&layer_map, frame.header()).then_some(i))
            .collect();
        let records: Vec<_> = obu_indices
            .iter()
            .map(|&i| unit.obus()[i].clone())
            .collect();
        let bytes = records.iter().map(|r| r.obu.encoded_len()).sum();
        // The complete input has already bounded each OBU and their sum.
        // Preserve offsets across holes, including the delimiter and any
        // HLS that belongs to this TU rather than the next selected one.
        let selected = self.selected.assemble(
            records,
            bytes,
            Some(Extraction {
                original: unit,
                source: layer_map.origin,
            }),
        )?;
        if !map.is_empty()
            && self
                .selected
                .parameters
                .operating_points
                .layer_map(x, id, index, x)
                != Some(&layer_map)
        {
            return Err(Problem::OperatingPointHistory.at(layer_map.origin.set.offset));
        }
        self.check_sources(unit, &selected, &obu_indices, &frame_indices, &map)?;
        let selected = self.selected.commit(Ok(selected))?;
        self.previous = Some((unit.position(), map));
        Ok(Av2OperatingPointSelection {
            source: layer_map.origin,
            layer_map,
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
        map: &Av2OpsMlayerInfo,
    ) -> Av2CodecResult<()> {
        if selected.frames().len() != frames.len()
            || self.previous.is_none() && selected.decode_step() != Av2DecodeStep::Restart
        {
            return Err(Problem::OperatingPointHistory.at(original.obus()[0].offset));
        }
        let mut at = 0;
        for (i, frame) in original.frames().iter().enumerate() {
            let key = (original.position(), i);
            let refs = self.original_refs.observe(frame, i == 0, key.clone());
            if frames.get(at) != Some(&i) {
                continue;
            }
            let retained = &selected.frames()[at];
            let other = self.selected_refs.observe(retained, at == 0, key);
            let resolved = match &other {
                None => retained.is_discarded(),
                Some(Av2FrameSources::ShowExisting(_)) => true,
                Some(Av2FrameSources::References(slots)) => slots.iter().all(Option::is_some),
            };
            let same_refs = refs == other
                && frame.info().reference_slots() == retained.info().reference_slots();
            if obus[retained.obu_range().start] != frame.obu_range().start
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
        Ok(())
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

fn retain(map: &Av2ResolvedLayerMap, h: Av2ObuHeader) -> bool {
    h.obu_type == Kind::TemporalDelimiter
        || h.xlayer_id() == map.xlayer_id
            && (map.info.includes(h.mlayer_id(), h.tlayer_id())
                || !map.info.is_empty()
                    && h.mlayer_id() == 0
                    && h.tlayer_id() == 0
                    && matches!(
                        h.obu_type,
                        Kind::SequenceHeader
                            | Kind::LayerConfigurationRecord
                            | Kind::AtlasSegment
                            | Kind::OperatingPointSet
                    ))
}
