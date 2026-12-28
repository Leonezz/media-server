//! Private projection into the pinned rav2d backend's supported framing and syntax.
//! Original OBUs, inspected positions and assembly decisions stay intact.

use super::{DecodeError, global_motion::Adjustments, mfh, mlayer, quantization, switch};
use crate::{
    assembly::{Av2CodedFrame, Av2TemporalAssembler, Av2TemporalUnit},
    errors::Av2CodecError,
    frame::{Av2InterpolationFilter, NUM_REF_FRAMES},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType},
    seq::{Av2ChromaFormat, Av2SequenceHeader, SequenceBoundary},
};
use bytes::{Bytes, BytesMut};
use wire_codec::{BitRead, BitWrite, ByteWriter, MsbBitReader, MsbBitWriter, WireEncode};

/// The backend stores POC in a byte. Keep the low byte of expanded
/// display hints plus a common offset for the current order-hint domain.
#[derive(Clone, Copy, Default)]
pub(super) struct OrderHints {
    offset: u8,
    slots: [Option<u8>; NUM_REF_FRAMES],
}

impl OrderHints {
    pub(super) fn project(&mut self, frame: &Av2CodedFrame) -> Result<u8, DecodeError> {
        let info = frame.info();
        let order = info
            .display_order_hint()
            .ok_or(DecodeError::MissingReference)?;
        let low = u32::try_from(order)
            .map_err(|_| DecodeError::InconsistentPicture)?
            .to_le_bytes()[0];
        if info.restricted_prediction_switch == Some(true) {
            // §7.3.6 restarts the counter and §5.18.2 restricts every old
            // slot in the single supported layer. For the sole source,
            // d(current, RESTRICTED_OH) = -127 (§5.18.3.1). This also
            // produces GDF class 5 (§7.20.1). Translate all subsequent
            // pictures together so their pairwise distances are unchanged.
            let [slot] = info
                .reference_slots()
                .ok_or(DecodeError::MissingReference)?
            else {
                return Err(DecodeError::InconsistentPicture);
            };
            let source = self.slots[usize::from(*slot)].ok_or(DecodeError::MissingReference)?;
            self.offset = source.wrapping_sub(i8::MAX as u8).wrapping_sub(low);
        }
        let projected = low.wrapping_add(self.offset);
        let refresh = switch::refresh_mask(frame).ok_or(DecodeError::MissingReference)?;
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if refresh & (1 << index) != 0 {
                *slot = Some(projected);
            }
        }
        Ok(projected)
    }
}

fn needs_hint_change(frame: &Av2CodedFrame, projected: u8) -> bool {
    needs_hint_width(frame.config().syntax())
        || frame
            .info()
            .order_hint
            .is_some_and(|hint| hint != u16::from(projected))
}

fn needs_hint_width(seq: &Av2SequenceHeader) -> bool {
    seq.sequence_inter_config
        .order_hint_bits_minus_1
        .is_some_and(|bits| u32::from(bits) + 1 != u8::BITS)
}

pub(super) fn copy_to(
    input: &mut MsbBitReader<'_>,
    output: &mut MsbBitWriter,
    end: usize,
) -> Result<(), DecodeError> {
    let mut left = end
        .checked_sub(input.position_bits())
        .ok_or(DecodeError::InconsistentPicture)?;
    while left > 0 {
        let take = left.min(u64::BITS as usize) as u32;
        let value = input.read_bits(take).map_err(Av2CodecError::from)?;
        output
            .write_bits(take, value)
            .map_err(Av2CodecError::from)?;
        left -= take as usize;
    }
    Ok(())
}

/// The rav2d temporal table reader omits the last row and each diagonal.
/// Only the backend copy uses default dependencies and explicit frame lists.
fn backend_sequence(frame: &Av2CodedFrame) -> Result<Option<mlayer::Sequence>, DecodeError> {
    let config = frame.config();
    let seq = config.syntax();
    let embedded = seq.prefix.max_mlayer_id != 0;
    let temporal = !seq.tlayer_dependency_map.is_empty();
    // A switch later in the sequence needs its explicit slot list even
    // at T0. Changing this flag at that point would clear all references.
    let explicit =
        !seq.prefix.single_picture_header_flag && !seq.sequence_inter_config.explicit_ref_frame_map;
    let hint_width = needs_hint_width(seq);
    let tip_q = seq.sequence_inter_config.enable_tip_explicit_qp;
    let quant = quantization::needs_projection(&seq.sequence_transform_quant_entropy_config);
    let single_size = mfh::inherited_size(frame).filter(|_| seq.prefix.single_picture_header_flag);
    let fixed_table = mfh::fixed_table(seq);
    let local_tiles = mfh::local_tiles(frame)?;
    let mono_restoration = seq.sequence_filter_config.lr_tools_disable.filter(|tools| {
        seq.prefix.chroma_format_idc == Av2ChromaFormat::Monochrome && !tools.chroma_nonsep_disabled
    });
    if !embedded
        && !temporal
        && !explicit
        && !hint_width
        && !tip_q
        && !quant
        && single_size.is_none()
        && !fixed_table
        && !local_tiles
        && mono_restoration.is_none()
    {
        return Ok(None);
    }
    let original = config.sequence();
    let mut count = 0..0;
    let mut embedded_start = 0;
    let mut short_refresh_bit = 0;
    let mut size_bit = 0;
    let mut segment_bit = 0;
    let mut table = 0..0;
    let mut tiles = 0..0;
    let mut hint_bit = 0;
    let mut explicit_bit = 0;
    let mut tip_q_bit = 0;
    let mut quant_bits = 0..0;
    let mut restoration_chroma_bit = 0;
    let mut expected = Av2SequenceHeader::parse_with_boundaries(
        &mut MsbBitReader::new(original.payload()),
        |field, b| match field {
            SequenceBoundary::EmbeddedCountStart => count.start = b.position_bits(),
            SequenceBoundary::EmbeddedCountEnd => count.end = b.position_bits(),
            SequenceBoundary::EmbeddedStart => embedded_start = b.position_bits(),
            SequenceBoundary::ShortRefresh => short_refresh_bit = b.position_bits(),
            SequenceBoundary::MaxFrameSize => size_bit = b.position_bits(),
            SequenceBoundary::SegmentConfig => segment_bit = b.position_bits(),
            SequenceBoundary::TemporalStart => table.start = b.position_bits(),
            SequenceBoundary::TemporalEnd => table.end = b.position_bits(),
            SequenceBoundary::OrderHintBits => hint_bit = b.position_bits(),
            SequenceBoundary::ExplicitFlag => explicit_bit = b.position_bits(),
            SequenceBoundary::TipExplicitQp => tip_q_bit = b.position_bits(),
            SequenceBoundary::QuantizationStart => quant_bits.start = b.position_bits(),
            SequenceBoundary::QuantizationEnd => quant_bits.end = b.position_bits(),
            SequenceBoundary::RestorationChroma => restoration_chroma_bit = b.position_bits(),
            SequenceBoundary::TileConfigStart => tiles.start = b.position_bits(),
            SequenceBoundary::TileConfigEnd => tiles.end = b.position_bits(),
        },
    )?;
    let mut input = MsbBitReader::new(original.payload());
    let mut output = MsbBitWriter::with_capacity(original.payload().len());
    if let Some(size) = single_size {
        // A single-picture prefix ends with the cropping window. YAMS
        // applies it against the original maximum after reconstruction.
        copy_to(&mut input, &mut output, size_bit)?;
        let skip = table
            .start
            .checked_sub(size_bit)
            .ok_or(DecodeError::InconsistentPicture)?;
        input
            .skip_bits(u32::try_from(skip).map_err(|_| DecodeError::Limit)?)
            .map_err(Av2CodecError::from)?;
        write_dimensions(seq, size, &mut output)?;
        output.write_bit(false);
        expected.prefix.max_frame_width_minus_1 =
            u16::try_from(size.0 - 1).map_err(|_| DecodeError::Limit)?;
        expected.prefix.max_frame_height_minus_1 =
            u16::try_from(size.1 - 1).map_err(|_| DecodeError::Limit)?;
        expected.prefix.cropping_window = None;
    }
    // rav2d reads the dependency tables in reverse order with a shorter
    // row layout. Both absence flags are zero in either order.
    if seq.mlayer_dependency_map.is_some() {
        copy_to(&mut input, &mut output, embedded_start)?;
        let skip = table
            .start
            .checked_sub(embedded_start)
            .ok_or(DecodeError::InconsistentPicture)?;
        input
            .skip_bits(u32::try_from(skip).map_err(|_| DecodeError::Limit)?)
            .map_err(Av2CodecError::from)?;
        output.write_bit(false);
        expected.mlayer_dependency_map = None;
    }
    if temporal {
        copy_to(&mut input, &mut output, table.start)?;
        input
            .skip_bits(table.len() as u32)
            .map_err(Av2CodecError::from)?;
        output.write_bit(false);
        expected.tlayer_dependency_map.clear();
    }
    if fixed_table {
        // enable_ext_seg and seq_seg_info_present_flag precede the
        // seq_allow_seg_info_change flag in §5.4.4.
        copy_to(&mut input, &mut output, segment_bit + 2)?;
        input.skip_bits(1).map_err(Av2CodecError::from)?;
        output.write_bit(true);
        expected.sequence_segment_config.seq_allow_seg_info_change = true;
    }
    if hint_width {
        copy_to(&mut input, &mut output, hint_bit)?;
        input.skip_bits(4).map_err(Av2CodecError::from)?;
        let minus_one = (u8::BITS - 1) as u8;
        output
            .write_bits(4, u64::from(minus_one))
            .map_err(Av2CodecError::from)?;
        expected.sequence_inter_config.order_hint_bits_minus_1 = Some(minus_one);
    }
    if explicit {
        copy_to(&mut input, &mut output, explicit_bit)?;
        input.skip_bits(1).map_err(Av2CodecError::from)?;
        output.write_bit(true);
        expected.sequence_inter_config.explicit_ref_frame_map = true;
    }
    if tip_q {
        // rav2d skips explicit TIP quantizers. Project the whole sequence
        // from its restart so no declaration can clear live references.
        copy_to(&mut input, &mut output, tip_q_bit)?;
        input.skip_bits(1).map_err(Av2CodecError::from)?;
        output.write_bit(false);
        expected.sequence_inter_config.enable_tip_explicit_qp = false;
    }
    if embedded && seq.sequence_inter_config.enable_short_refresh_frame_flags {
        copy_to(&mut input, &mut output, short_refresh_bit)?;
        input.skip_bits(1).map_err(Av2CodecError::from)?;
        output.write_bit(false);
        expected
            .sequence_inter_config
            .enable_short_refresh_frame_flags = false;
    }
    if quant {
        copy_to(&mut input, &mut output, quant_bits.start)?;
        input
            .skip_bits(u32::try_from(quant_bits.len()).map_err(|_| DecodeError::Limit)?)
            .map_err(Av2CodecError::from)?;
        quantization::write_sequence(
            &mut expected.sequence_transform_quant_entropy_config,
            &mut output,
        )?;
    }
    if let Some(mut tools) = mono_restoration {
        // §5.18.7.11 signals restoration only for NumPlanes. rav2d reads
        // all three planes even for monochrome. §6.4.10 permits explicit
        // chroma disables here, making both absent planes consume no bits.
        copy_to(&mut input, &mut output, restoration_chroma_bit)?;
        input
            .skip_bits(1 + u32::from(tools.lr_tools_uv_present))
            .map_err(Av2CodecError::from)?;
        output.write_bit(true);
        output.write_bit(true);
        tools.lr_tools_uv_present = true;
        tools.chroma_nonsep_disabled = true;
        expected.sequence_filter_config.lr_tools_disable = Some(tools);
    }
    if local_tiles {
        copy_to(&mut input, &mut output, tiles.start)?;
        input
            .skip_bits(u32::try_from(tiles.len()).map_err(|_| DecodeError::Limit)?)
            .map_err(Av2CodecError::from)?;
        output.write_bit(false); // seq_tile_info_present_flag
        expected.sequence_tile_config = None;
    }
    let end = input.total_bits();
    copy_to(&mut input, &mut output, end)?;
    let projected = Av2Obu::try_new(original.header(), output.into_bytes())?;
    if projected.sequence_syntax() != Some(&expected) {
        return Err(DecodeError::InconsistentPicture);
    }
    Ok(Some(mlayer::Sequence {
        obu: projected,
        count,
    }))
}

pub(super) fn write_dimensions(
    seq: &Av2SequenceHeader,
    (width, height): (u32, u32),
    output: &mut MsbBitWriter,
) -> Result<(), DecodeError> {
    for (minus_one, value) in [
        (seq.prefix.frame_width_bits_minus_1, width),
        (seq.prefix.frame_height_bits_minus_1, height),
    ] {
        output
            .write_bits(u32::from(minus_one) + 1, u64::from(value - 1))
            .map_err(Av2CodecError::from)?;
    }
    Ok(())
}

fn needs_reference_map(frame: &Av2CodedFrame) -> bool {
    frame
        .info()
        .parameters
        .as_ref()
        .is_some_and(|p| p.reference_map_bit.is_some() && p.ref_frame_idx.is_none())
}

pub(super) fn write_explicit_slots(
    seq: &Av2SequenceHeader,
    slots: &[u8],
    output: &mut MsbBitWriter,
) -> Result<(), DecodeError> {
    output.write_bit(true);
    output
        .write_bits(3, slots.len() as u64)
        .map_err(Av2CodecError::from)?;
    let bits = u8::BITS - (seq.reference_slots() - 1).leading_zeros();
    for &slot in slots {
        output
            .write_bits(bits, u64::from(slot))
            .map_err(Av2CodecError::from)?;
    }
    Ok(())
}

/// rav2d assigns the layer ID after parsing the frame and would rank the
/// references as T0. Carry the assembler's complete list in its original
/// order, preserving all position-based syntax (primary, MV and GM).
fn write_reference_map(
    frame: &Av2CodedFrame,
    input: &mut MsbBitReader<'_>,
    output: &mut MsbBitWriter,
) -> Result<(), DecodeError> {
    let invalid = DecodeError::InconsistentPicture;
    let seq = frame.config().syntax();
    let info = frame.info();
    let p = info.parameters.as_ref().ok_or(invalid)?;
    let start = p
        .reference_map_bit
        .ok_or(DecodeError::InconsistentPicture)?;
    let slots = info
        .reference_slots()
        .ok_or(DecodeError::MissingReference)?;
    copy_to(input, output, usize::from(start))?;
    if p.frame_explicit_ref_frame_map.is_some() {
        input.skip_bits(1).map_err(Av2CodecError::from)?;
    }
    write_explicit_slots(seq, slots, output)?;
    if info.frame_size_override_flag == Some(true) {
        // The implicit pre-size ranking can differ from the final list.
        // Signal the already resolved dimensions directly for the new list.
        input
            .skip_bits(p.found_ref.len() as u32)
            .map_err(Av2CodecError::from)?;
        output
            .write_bits(slots.len() as u32, 0)
            .map_err(Av2CodecError::from)?;
        if p.found_ref.last() == Some(&true) {
            let size = info
                .coded_size(seq, mfh::selected(frame))
                .ok_or(DecodeError::MissingReference)?;
            write_dimensions(seq, size, output)?;
        }
    }
    Ok(())
}

/// rav2d unconditionally reads is_global and scales the chosen predictor.
/// A coincident reference implies an identity model without a source bit.
/// A coincident predictor instead implies the default base warp. In both
/// cases the coded residuals, following grain controls and tiles stay intact.
fn write_motion_adjustments(
    frame: &Av2CodedFrame,
    adjustments: Adjustments,
    end: usize,
    input: &mut MsbBitReader<'_>,
    output: &mut MsbBitWriter,
) -> Result<(), DecodeError> {
    let info = frame.info();
    let gm = info
        .global_motion
        .as_ref()
        .ok_or(DecodeError::InconsistentPicture)?;
    let position = |index: usize| {
        end.checked_sub(usize::from(info.global_motion_bits[index]))
            .ok_or(DecodeError::InconsistentPicture)
    };
    if adjustments.default_predictor {
        let start = position(0)?;
        copy_to(input, output, start)?;
        let width = position(1)?
            .checked_sub(start)
            .ok_or(DecodeError::InconsistentPicture)?;
        input.skip_bits(width as u32).map_err(Av2CodecError::from)?;
        let count = gm.models.len() as u32;
        output
            .write_ns(count + 1, count)
            .map_err(Av2CodecError::from)?;
    }
    for i in 0..gm.models.len() {
        if adjustments.inferred_identity & (1 << i) != 0 {
            copy_to(input, output, position(i + 1)?)?;
            output.write_bit(false);
        }
    }
    Ok(())
}

/// The reconstruction library accepts a single group. Reframe the validated
/// tile ranges (§§5.19–5.20) without changing coded symbols or the original
/// OBUs. A former last tile now needs a length, possibly wider than the
/// lengths signalled for non-final tiles within the source groups.
fn reframed_tiles(
    unit: &Av2TemporalUnit,
    frame: &Av2CodedFrame,
    hint: u8,
    adjustments: Adjustments,
) -> Result<Av2Obu, DecodeError> {
    let info = frame.info();
    let invalid = || DecodeError::InconsistentPicture;
    let first = frame.obu_range().start;
    let source = |i: usize| {
        unit.obus()
            .get(i)
            .map(|r| r.obu.payload())
            .ok_or_else(invalid)
    };
    let header_bits = info.header_bits().ok_or_else(invalid)?;
    let mut input = MsbBitReader::new(source(first)?);
    let mut output = MsbBitWriter::new();
    let seq = frame.config().syntax();
    let size = info.mfh_size_bit.zip(mfh::inherited_size(frame));
    if let Some((start, width)) = info.open_import_bits {
        // rav2d reads the key's own ID and skips the OLK import syntax.
        // §7.4.4 imports were already resolved by the reference state.
        // Preserve the ID, output flags, order hint and refresh mask.
        copy_to(&mut input, &mut output, usize::from(start))?;
        input
            .skip_bits(u32::from(width))
            .map_err(Av2CodecError::from)?;
    }
    if size.is_some() {
        mfh::write_size_flag(frame, &mut input, &mut output)?;
    }
    if info.switch_header.is_none() && needs_hint_change(frame, hint) {
        let start = info.order_hint_bit.ok_or_else(invalid)?;
        let width = seq
            .sequence_inter_config
            .order_hint_bits_minus_1
            .ok_or_else(invalid)?;
        copy_to(&mut input, &mut output, usize::from(start))?;
        input
            .skip_bits(u32::from(width) + 1)
            .map_err(Av2CodecError::from)?;
        output
            .write_bits(u8::BITS, u64::from(hint))
            .map_err(Av2CodecError::from)?;
    }
    switch::write_prefix(frame, hint, &mut input, &mut output)?;
    mlayer::write_refresh(frame, &mut input, &mut output)?;
    if needs_reference_map(frame) {
        write_reference_map(frame, &mut input, &mut output)?;
    }
    if let Some((position, dimensions)) = size {
        mfh::write_size(frame, position, dimensions, &mut input, &mut output)?;
    }
    let mut header = frame.header();
    if info.switch_header.is_some() {
        header.obu_type = Av2ObuType::RegularTileGroup;
    }
    let end = usize::from(header.obu_type.is_tile_group()) + header_bits as usize;
    if let Some(q) = info.explicit_tip_q {
        // check_frame proved equivalence. Remove only quantization_params()
        // before §5.18.2's filter flags and any tile_info() or grain syntax.
        let start = end
            .checked_sub(usize::from(q.start_from_end))
            .ok_or_else(invalid)?;
        copy_to(&mut input, &mut output, start)?;
        input
            .skip_bits(u32::from(q.width))
            .map_err(Av2CodecError::from)?;
    }
    if quantization::local_tip(frame) {
        // Keep allow_df_sub_pu, request the unfiltered prediction and
        // remove the complete tile_info(), including inherited grids.
        let (distance, width) = info.tip_tile_bits.ok_or_else(invalid)?;
        let bit = end
            .checked_sub(usize::from(distance) + 1)
            .ok_or_else(invalid)?;
        copy_to(&mut input, &mut output, bit)?;
        if !input.read_bit().map_err(Av2CodecError::from)? {
            return Err(invalid());
        }
        input
            .skip_bits(u32::from(width))
            .map_err(Av2CodecError::from)?;
        output.write_bit(false);
    } else {
        mfh::write_tiles(frame, end, &mut input, &mut output)?;
    }
    if info.tile_groups.is_empty() {
        // Standalone TIP and inactive frames terminate with trailing_bits().
        copy_to(&mut input, &mut output, end)?;
        output.write_bit(true);
        return Ok(Av2Obu::try_new(header, output.into_bytes())?);
    }
    let mut indices = std::iter::once(first).chain(frame.continuations().iter().map(|&(i, _)| i));
    let count = usize::from(
        info.tile_info
            .as_ref()
            .ok_or_else(invalid)?
            .grid()
            .tile_count(),
    );
    let mut tiles = Vec::with_capacity(count);
    let mut bytes = 0usize;
    let mut width = 1usize;
    for group in &info.tile_groups {
        let payload = source(indices.next().ok_or_else(invalid)?)?;
        for tile in &group.tiles {
            let data = payload.get(tile.data.clone()).ok_or_else(invalid)?;
            bytes = bytes.checked_add(data.len()).ok_or(DecodeError::Limit)?;
            if tiles.len() + 1 < count {
                let n = data.len().checked_sub(1).ok_or_else(invalid)?;
                let bits = usize::BITS - n.leading_zeros();
                width = width.max(bits.div_ceil(8) as usize);
            }
            tiles.push(data);
        }
    }
    if indices.next().is_some() || tiles.len() != count || count == 0 || width > 4 {
        return Err(invalid());
    }
    // Header bit counts exclude is_first_tile_group.
    if count > 1 {
        let field = info.tile_size_field_bit().ok_or_else(invalid)?;
        copy_to(&mut input, &mut output, 1 + field as usize)?;
        input.skip_bits(2).map_err(Av2CodecError::from)?;
        output
            .write_bits(2, (width - 1) as u64)
            .map_err(Av2CodecError::from)?;
    }
    quantization::write_frame(frame, end, &mut input, &mut output)?;
    mfh::write_tools(frame, end, &mut input, &mut output)?;
    switch::write_tools(frame, end, &mut input, &mut output)?;
    if adjustments != Adjustments::default() {
        write_motion_adjustments(frame, adjustments, end, &mut input, &mut output)?;
    }
    copy_to(&mut input, &mut output, end)?;
    if count > 1 {
        output.write_bit(false); // tile_start_and_end_present_flag
    }
    let mut output = output.into_vec();
    let extra = bytes
        .checked_add((count - 1) * width)
        .filter(|&n| n <= Av2TemporalAssembler::MAX_UNIT_BYTES.saturating_sub(output.len()))
        .ok_or(DecodeError::Limit)?;
    output
        .try_reserve_exact(extra)
        .map_err(|_| DecodeError::Limit)?;
    for (i, data) in tiles.into_iter().enumerate() {
        if i + 1 < count {
            let len = u32::try_from(data.len() - 1).map_err(|_| DecodeError::Limit)?;
            output.extend_from_slice(&len.to_le_bytes()[..width]);
        }
        output.extend_from_slice(data);
    }
    Ok(Av2Obu::try_new(header, output.into())?)
}

/// Make an Annex B unit for the reconstruction engine. The assembler has
/// already resolved the selected parameter definitions, including their
/// original source. The returned buffer has no bearing on source offsets.
pub(super) fn annex_b(
    unit: &Av2TemporalUnit,
    index: usize,
    frame: &Av2CodedFrame,
    hint: u8,
    adjustments: Adjustments,
) -> Result<Vec<u8>, DecodeError> {
    let config = frame.config();
    // Each extracted stream has its own first producer and delimiter.
    // Prefix and suffix OBUs in another stream must not leak across it.
    let start = match index.checked_sub(1) {
        Some(prev) => unit.frames()[prev].obu_range().end,
        None => usize::from(unit.has_explicit_delimiter()),
    };
    let obus = unit
        .obus()
        .get(start..frame.obu_range().end)
        .ok_or(DecodeError::InconsistentPicture)?
        .iter()
        .map(|r| &r.obu)
        .filter(|o| o.header().xlayer_id() == frame.header().xlayer_id());
    let delimiter;
    let first = if !super::starts_stream(unit, index) {
        None
    } else if unit.has_explicit_delimiter() {
        Some(&unit.obus()[0].obu)
    } else {
        delimiter = Av2Obu::try_new(
            Av2ObuHeader::new(Av2ObuType::TemporalDelimiter),
            Bytes::new(),
        )?;
        Some(&delimiter)
    };
    // rav2d has one sequence slot. Feeding a declaration before activation
    // would clear the active references. Bind MFH and FGM at use, even if
    // their definitions precede the restart. rav2d checks FGM layout eagerly,
    // but §6.17.10.1 only constrains the selected model. CI belongs to the
    // display conversion.
    let restart = first.is_some() && frame.header().obu_type == Av2ObuType::ClosedLoopKey;
    let projected = if restart {
        backend_sequence(frame)?
    } else {
        None
    };
    let sequence = restart.then(|| {
        projected
            .as_ref()
            .map_or_else(|| config.sequence(), |s| &s.obu)
    });
    let joined = (frame.info().tile_groups.len() > 1
        || frame.info().open_import_bits.is_some()
        || frame.info().explicit_tip_q.is_some()
        || quantization::deltas(frame)?.is_some()
        || mfh::needs_reframe(frame)?
        || needs_hint_change(frame, hint)
        || frame
            .info()
            .parameters
            .as_ref()
            .is_some_and(|p| p.short_refresh_bits.is_some())
        || needs_reference_map(frame)
        || quantization::local_tip(frame)
        || frame.info().switch_header.is_some()
        || switch::needs_primary(frame)
        || adjustments != Adjustments::default())
    .then(|| reframed_tiles(unit, frame, hint, adjustments))
    .transpose()?;
    let obus = obus.filter_map(|o| {
        if let Some(ref complete) = joined
            && o.header().obu_type.is_frame()
        {
            return o.starts_frame().then_some(complete);
        }
        (!matches!(
            o.header().obu_type,
            Av2ObuType::SequenceHeader
                | Av2ObuType::MultiFrameHeader
                | Av2ObuType::FilmGrain
                | Av2ObuType::ContentInterpretation
        ))
        .then_some(o)
    });
    let binding = mfh::binding(frame)?;
    let records = first
        .into_iter()
        .chain(sequence)
        .chain(binding.as_ref())
        .chain(frame.film_grain_obu())
        .chain(obus);
    let size = records
        .clone()
        .try_fold(0usize, |n, obu| n.checked_add(obu.encoded_len()))
        .filter(|&n| n <= Av2TemporalAssembler::MAX_UNIT_BYTES)
        .ok_or(DecodeError::Limit)?;
    let mut encoded = BytesMut::with_capacity(size);
    let mut writer = ByteWriter::new(&mut encoded);
    for obu in records {
        if obu.header().obu_type == Av2ObuType::SequenceHeader
            && let Some(seq) = &projected
        {
            seq.encode(&mut writer)?;
        } else {
            obu.encode(&mut writer)?;
        }
    }
    Ok(encoded.freeze().into())
}

/// Check that the backend used the same ordered reference list and the
/// same position-dependent decisions before exposing any projected picture.
pub(super) fn check_backend_references(
    raw: &rav2d::Picture,
    frame: &Av2CodedFrame,
    hint: u8,
) -> Result<(), DecodeError> {
    let seq = frame.config().syntax();
    let info = frame.info();
    let tip = info.prediction.filter(|p| p.tip_reference_pair.is_some());
    quantization::verify(frame, raw)?;
    if seq.prefix.max_tlayer_id == 0
        && seq.prefix.max_mlayer_id == 0
        && tip.is_none()
        && info.open_import_bits.is_none()
        && !mfh::needs_reframe(frame)?
        && !needs_hint_change(frame, hint)
        && info.global_motion.is_none()
        && info.switch_header.is_none()
        && info.switch_reference.is_none()
        && !needs_reference_map(frame)
    {
        return Ok(());
    }
    let hdr = raw
        .frame_hdr
        .as_ref()
        .ok_or(DecodeError::InconsistentPicture)?;
    if info.open_import_bits.is_some()
        && info.long_term_id_plus_1.map(i16::from) != Some(i16::from(hdr.ltr_id) + 1)
    {
        return Err(DecodeError::InconsistentPicture);
    }
    if let Some(prediction) = tip {
        // §7.9.1 can choose two past pictures even with a co-located
        // reference. The backend may pick that picture as its second input.
        // Check the ordered pair before exposing any reconstructed samples.
        const TIP_FRAME_AS_REF: u8 = 1; // Table 6.20
        const TIP_FRAME_AS_OUTPUT: u8 = 2;
        let mode = if prediction.tip_frame_mode {
            TIP_FRAME_AS_REF
        } else {
            TIP_FRAME_AS_OUTPUT
        };
        let local = quantization::local_tip(frame);
        if hdr.tip.frame_mode != mode
            || Some(hdr.tip.r#ref.map(|i| i as u8)) != prediction.tip_reference_pair
            || hdr.tip.global_wtd_idx != prediction.tip_global_wtd_index.unwrap_or_default()
            || (hdr.tip.hole_fill != 0) != prediction.allow_tip_hole_fill
            || Some(hdr.quant.yac) != quantization::backend_tip_base(frame)
            || prediction.tip_motion.is_some_and(|motion| {
                let filter = if motion.tip_sharp {
                    Av2InterpolationFilter::Sharp
                } else if motion.tip_regular == Some(true) {
                    Av2InterpolationFilter::EightTap
                } else {
                    Av2InterpolationFilter::Smooth
                };
                let signed = |value: Option<u8>, sign| {
                    let v = value.unwrap_or_default() as i8;
                    if sign == Some(true) { -v } else { v }
                };
                hdr.tip.subpel_filter != u8::from(filter)
                    || hdr.tip.gmv_y != signed(motion.tip_mv_row, motion.tip_mv_row_sign)
                    || hdr.tip.gmv_x != signed(motion.tip_mv_col, motion.tip_mv_col_sign)
            })
            || info.tip_filter.is_some_and(|filter| {
                (hdr.deblock.sub_pu != 0) != filter.allow_df_sub_pu
                    || (hdr.tip.apply_filter != 0) != (filter.apply_deblocking_filter_tip && !local)
                    || if local {
                        hdr.tiling.t.cols != 1 || hdr.tiling.t.rows != 1
                    } else {
                        !quantization::tip_matches(
                            frame,
                            [hdr.quant.uac_delta, hdr.quant.vac_delta],
                        )
                    }
            })
        {
            return Err(DecodeError::InconsistentPicture);
        }
    }
    if info.switch_header.is_some() {
        let tools = info
            .tools
            .as_ref()
            .ok_or(DecodeError::InconsistentPicture)?;
        if hdr.deblock.sub_pu != 0 || hdr.skip_mode_enabled != 0 || hdr.bawp != 0 {
            return Err(DecodeError::InconsistentPicture);
        }
        for (plane, actual) in hdr.ccso.p.iter().enumerate() {
            let enabled = tools
                .ccso
                .as_ref()
                .is_some_and(|c| c.planes[plane].is_some());
            if (actual.enabled != 0) != enabled || actual.reuse != 0 || actual.sb_reuse != 0 {
                return Err(DecodeError::InconsistentPicture);
            }
        }
        if let Some(restoration) = &tools.restoration {
            for (plane, (source, actual)) in restoration
                .planes
                .iter()
                .zip(&hdr.restoration.p)
                .enumerate()
            {
                let ns = &actual.ns;
                if actual.restoration_type != u8::from(source.restoration_type)
                    || (ns.frame_filters_on != 0) != source.frame_filters_on
                    || ns.temporal != 0
                {
                    return Err(DecodeError::InconsistentPicture);
                }
                if source.frame_filters_on {
                    let expected = source
                        .switch_filters(plane != 0)
                        .ok_or(DecodeError::InconsistentPicture)?;
                    let count = source.classes.len();
                    if ns.num_classes_idx != source.num_filter_classes_idx.unwrap_or(0)
                        || usize::from(ns.num_classes) != count
                        || ns.filter[..count] != expected[..count]
                    {
                        return Err(DecodeError::InconsistentPicture);
                    }
                }
            }
        }
    }
    let n = usize::from(hdr.n_ref_frames);
    let refs = hdr
        .refidx
        .get(..n)
        .ok_or(DecodeError::InconsistentPicture)?;
    let expected = info
        .reference_slots()
        .ok_or(DecodeError::MissingReference)?;
    let params = info.parameters.as_ref();
    let signaled = info.switch_header.is_some()
        || switch::needs_primary(frame)
        || params.is_some_and(|p| p.primary_ref_frame.is_some());
    let no_cross = params
        .and_then(|p| p.disable_cross_frame_cdf_init)
        .unwrap_or(false);
    let use_mvs = info.prediction.is_some_and(|p| p.use_ref_frame_mvs);
    // PRIMARY_REF_NONE equals the capacity of the reference list (§6.17).
    let primary = info
        .primary_reference()
        .map_or(hdr.refidx.len(), usize::from);
    if hdr.tlayer_id != frame.header().tlayer_id()
        || hdr.mlayer_id != frame.header().mlayer_id()
        || !refs.iter().map(|&r| r as u8).eq(expected.iter().copied())
        || Some(hdr.refresh_frame_flags) != switch::refresh_mask(frame)
        || usize::from(hdr.primary_ref_frame) != primary
        || (hdr.primary_ref_signaled != 0) != signaled
        || (hdr.no_cross_frame_context != 0) != no_cross
        || (hdr.use_ref_frame_mvs != 0) != use_mvs
        || (info.global_motion.is_none()
            && hdr.gmv.m[..n]
                .iter()
                .any(|m| m.wm_type != Default::default()))
        || info.coded_size(seq, mfh::selected(frame)) != Some((raw.p.w as u32, raw.p.h as u32))
    {
        return Err(DecodeError::InconsistentPicture);
    }
    Ok(())
}
